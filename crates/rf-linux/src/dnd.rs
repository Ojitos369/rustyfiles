//! Dragging files out of the window on Linux.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent, ConnectionExt,
    CreateWindowAux, EventMask, KeyButMask, PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
    SelectionRequestEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::fileops::Transfer;

const XDND_VERSION: u32 = 5;
const DROPEFFECT_NONE: u32 = 0;
const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;
const DROPEFFECT_LINK: u32 = 4;
const DROPEFFECT_ALL: u32 = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
const DROPEFFECT_COPY_ONLY: u32 = DROPEFFECT_COPY | DROPEFFECT_LINK;

const POLL_INTERVAL: Duration = Duration::from_millis(8);
const EVENT_STEP: Duration = Duration::from_millis(4);
const DROP_STATUS_TIMEOUT: Duration = Duration::from_millis(500);
const FINISHED_TIMEOUT: Duration = Duration::from_secs(3);
const TIMESTAMP_TIMEOUT: Duration = Duration::from_millis(250);
const RECENT_DROP_WINDOW_MS: u64 = 1_000;
const MAX_TREE_DEPTH: usize = 64;
const XK_ESCAPE: u32 = 0xff1b;

/// Number of outgoing drags currently running (read cheaply on every UI frame).
static ACTIVE_DRAGS: AtomicUsize = AtomicUsize::new(0);
/// Allowed drop effects of the outgoing drag currently running (`DROPEFFECT_ALL` or `DROPEFFECT_COPY_ONLY`).
static ACTIVE_ALLOWED: AtomicU32 = AtomicU32::new(DROPEFFECT_ALL);
/// Latest modifier keys (`bit 0 = ctrl, bit 1 = shift, bit 2 = alt`) sampled while our drag is running.
static ACTIVE_KEYS: AtomicU8 = AtomicU8::new(0);
/// Packed `(tick_ms << 6) | ((allowed & 7) << 3) | (keys & 7)` saved when our drag releases onto an
/// accepted target, so the UI thread still reads the drop's modifiers and copy-only mask after
/// `XdndFinished` lets the drag thread exit. `0` means no recent drop from our own drag.
static RECENT_DROP_STATE: AtomicU64 = AtomicU64::new(0);

fn monotonic_tick_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    (EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64).saturating_add(1)
}

fn pack_key_bits(ctrl: bool, shift: bool, alt: bool) -> u8 {
    u8::from(ctrl) | (u8::from(shift) << 1) | (u8::from(alt) << 2)
}

fn unpack_key_bits(bits: u8) -> (bool, bool, bool) {
    ((bits & 1) != 0, (bits & 2) != 0, (bits & 4) != 0)
}

fn pack_drop_state(tick_ms: u64, keys: (bool, bool, bool), allowed: u32) -> u64 {
    let key_bits = u64::from(pack_key_bits(keys.0, keys.1, keys.2) & 0x7);
    let allowed_bits = u64::from(allowed & 0x7);
    (tick_ms << 6) | (allowed_bits << 3) | key_bits
}

fn unpack_drop_state(raw: u64, now_ms: u64) -> Option<((bool, bool, bool), u32)> {
    if raw == 0 {
        return None;
    }
    let tick_ms = raw >> 6;
    if tick_ms == 0 || now_ms.saturating_sub(tick_ms) > RECENT_DROP_WINDOW_MS {
        return None;
    }
    let keys = unpack_key_bits((raw & 0x7) as u8);
    let allowed = ((raw >> 3) & 0x7) as u32;
    Some((keys, allowed))
}

struct DragGuard;

impl DragGuard {
    fn enter(allowed: u32, initial_keys: (bool, bool, bool)) -> Self {
        RECENT_DROP_STATE.store(0, Ordering::SeqCst);
        ACTIVE_ALLOWED.store(allowed, Ordering::SeqCst);
        ACTIVE_KEYS.store(pack_key_bits(initial_keys.0, initial_keys.1, initial_keys.2), Ordering::SeqCst);
        ACTIVE_DRAGS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for DragGuard {
    fn drop(&mut self) {
        ACTIVE_DRAGS.fetch_sub(1, Ordering::SeqCst);
    }
}

x11rb::atom_manager! {
    pub(crate) XdndAtoms: XdndAtomsCookie {
        XdndAware,
        XdndProxy,
        XdndSelection,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        XdndFinished,
        XdndTypeList,
        XdndActionList,
        XdndActionCopy,
        XdndActionMove,
        XdndActionLink,
        _NET_WM_PID,
        TARGETS,
        TIMESTAMP,
        UTF8_STRING,
        TEXT_URI_LIST: b"text/uri-list",
        TEXT_PLAIN: b"text/plain",
        TEXT_PLAIN_UTF8: b"text/plain;charset=utf-8",
    }
}

pub fn default_transfer(sources: &[PathBuf], dest_dir: &Path, ctrl: bool, shift: bool) -> Transfer {
    if ctrl && !shift {
        return Transfer::Copy;
    }
    if shift && !ctrl {
        return Transfer::Move;
    }
    use std::os::unix::fs::MetadataExt;
    // (shown names of files that are not UTF-8 are turned back into the real ones first)
    let same_dev = sources.first().and_then(|s| std::fs::metadata(crate::listing::resolve(s)).ok()).zip(std::fs::metadata(crate::listing::resolve(dest_dir)).ok())
        .is_some_and(|(a, b)| a.dev() == b.dev());
    if same_dev { Transfer::Move } else { Transfer::Copy }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DropEffect(pub u32);

pub fn drag_out_deferred(_owner: isize, _ui_thread: u32, ready: std::thread::JoinHandle<anyhow::Result<Vec<PathBuf>>>) -> anyhow::Result<DropEffect> {
    run_xdnd_drag(DragPayload::Deferred(Some(ready)), true)
}

pub fn drag_asked() {}

pub fn our_drag_running() -> bool {
    ACTIVE_DRAGS.load(Ordering::SeqCst) > 0
}

/// Allowed `DropEffect` mask for the drag currently hovering or just dropped (`COPY | LINK` for
/// copy-only drags such as archive extractions, `COPY | MOVE | LINK` otherwise). Cheap atomic read.
pub(crate) fn allowed_effects() -> u32 {
    if ACTIVE_DRAGS.load(Ordering::Relaxed) > 0 {
        return ACTIVE_ALLOWED.load(Ordering::Relaxed);
    }
    let raw = RECENT_DROP_STATE.load(Ordering::Relaxed);
    if raw != 0 {
        if let Some((_, allowed)) = unpack_drop_state(raw, monotonic_tick_ms()) {
            return allowed;
        }
    }
    DROPEFFECT_ALL
}

/// Returns `(ctrl, shift, alt)` held at the drop. Uses the last pointer sample saved by our own
/// outgoing drag when one is running or just dropped; for drags arriving from another program,
/// queries X11 over a thread-local cached connection (returning all `false` without X11).
pub fn drop_keys() -> (bool, bool, bool) {
    let raw = RECENT_DROP_STATE.load(Ordering::SeqCst);
    if raw != 0 {
        if let Some((keys, _)) = unpack_drop_state(raw, monotonic_tick_ms()) {
            return keys;
        }
    }
    if ACTIVE_DRAGS.load(Ordering::SeqCst) > 0 {
        return unpack_key_bits(ACTIVE_KEYS.load(Ordering::SeqCst));
    }
    if is_wayland_session() {
        return (false, false, false);
    }
    query_x11_drop_keys()
}

fn query_x11_drop_keys() -> (bool, bool, bool) {
    thread_local! {
        static X11_POINTER: RefCell<Option<(RustConnection, Window)>> = const { RefCell::new(None) };
    }
    X11_POINTER.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            let Ok((conn, screen_num)) = RustConnection::connect(None) else {
                return (false, false, false);
            };
            let Some(root) = conn.setup().roots.get(screen_num).map(|s| s.root) else {
                return (false, false, false);
            };
            *guard = Some((conn, root));
        }
        let Some((conn, root)) = guard.as_ref() else {
            return (false, false, false);
        };
        match conn.query_pointer(*root).ok().and_then(|c| c.reply().ok()) {
            Some(ptr) => keys_from_mask(ptr.mask),
            None => {
                // Connection dropped or timed out: clear cache so the next call can reconnect.
                *guard = None;
                (false, false, false)
            }
        }
    })
}

fn keys_from_mask(mask: KeyButMask) -> (bool, bool, bool) {
    (
        mask.contains(KeyButMask::CONTROL),
        mask.contains(KeyButMask::SHIFT),
        mask.contains(KeyButMask::MOD1),
    )
}

pub fn drag_out(_owner: isize, _ui_thread: u32, paths: &[PathBuf]) -> anyhow::Result<DropEffect> {
    if paths.is_empty() {
        return Ok(DropEffect(DROPEFFECT_NONE));
    }
    // the real bytes go into the URIs, not the shown `\xNN` names
    run_xdnd_drag(DragPayload::Ready(crate::listing::real_paths(paths)), false)
}

pub fn drag_out_copy_only(_owner: isize, _ui_thread: u32, paths: &[PathBuf]) -> anyhow::Result<DropEffect> {
    if paths.is_empty() {
        return Ok(DropEffect(DROPEFFECT_NONE));
    }
    run_xdnd_drag(DragPayload::Ready(crate::listing::real_paths(paths)), true)
}

pub fn is_invalid_drop(sources: &[PathBuf], dest: &Path) -> bool {
    if sources.is_empty() {
        return true;
    }
    sources.iter().any(|s| dest == s || dest.starts_with(s) || s.parent() == Some(dest))
}
pub fn is_invalid_drop_as(sources: &[PathBuf], dest: &Path, kind: Transfer) -> bool {
    if sources.is_empty() {
        return true;
    }
    if sources.iter().any(|s| dest == s || dest.starts_with(s)) {
        return true;
    }
    kind == Transfer::Move && sources.iter().all(|s| s.parent() == Some(dest))
}
pub fn set_plain_drag(_mode: u8) {}
pub fn sweep_drag_images() {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragAction {
    Copy,
    Move,
    Link,
}

/// Chooses the XDND action requested from the target for the current modifier keys.
/// Copy-only drags (e.g. archive extracts or FTP downloads) never ask for Move.
fn choose_action(shift: bool, ctrl: bool, alt: bool, copy_only: bool) -> DragAction {
    if alt || (ctrl && shift) {
        DragAction::Link
    } else if shift && !copy_only {
        DragAction::Move
    } else {
        DragAction::Copy
    }
}

fn action_atom(action: DragAction, atoms: &XdndAtoms) -> Atom {
    match action {
        DragAction::Copy => atoms.XdndActionCopy,
        DragAction::Move => atoms.XdndActionMove,
        DragAction::Link => atoms.XdndActionLink,
    }
}

fn action_to_drop_effect(action: Atom, copy: Atom, move_: Atom, link: Atom) -> DropEffect {
    if action == copy {
        DropEffect(DROPEFFECT_COPY)
    } else if action == move_ {
        DropEffect(DROPEFFECT_MOVE)
    } else if action == link {
        DropEffect(DROPEFFECT_LINK)
    } else {
        DropEffect(DROPEFFECT_NONE)
    }
}

/// Maps XdndFinished (or the last accepted XdndStatus for targets below version 5) to DropEffect bits.
fn finished_drop_effect(
    version: u32,
    finished_flags: u32,
    finished_action: Atom,
    last_status_action: Atom,
    copy: Atom,
    move_: Atom,
    link: Atom,
) -> DropEffect {
    let action = if version >= 5 {
        if (finished_flags & 1) == 0 {
            return DropEffect(DROPEFFECT_NONE);
        }
        if finished_action != 0 { finished_action } else { last_status_action }
    } else {
        last_status_action
    };
    action_to_drop_effect(action, copy, move_, link)
}

fn pack_xy(x: i16, y: i16) -> u32 {
    ((x as u16 as u32) << 16) | (y as u16 as u32)
}

fn rect_contains(xy: u32, wh: u32, x: i16, y: i16) -> bool {
    let rx = ((xy >> 16) as u16) as i16 as i32;
    let ry = (xy as u16) as i16 as i32;
    let rw = ((wh >> 16) as u16) as i32;
    let rh = (wh as u16) as i32;
    if rw == 0 || rh == 0 {
        return false;
    }
    let px = x as i32;
    let py = y as i32;
    px >= rx && px < rx + rw && py >= ry && py < ry + rh
}

fn enter_flags(version: u32, type_count: usize) -> u32 {
    let more = u32::from(type_count > 3);
    (version.min(XDND_VERSION) << 24) | more
}

fn plain_paths(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for (i, p) in paths.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&p.to_string_lossy());
    }
    out
}

fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

/// A drag out of the window on Wayland, through `gpui_linux::wayland_bridge`: gpui's client offers the types and
/// tells us what the compositor says; the data is written here, on the drag's own thread, so the window never waits.
///
/// ponytail: no drag icon (the protocol allows none; the compositor shows its own pointer), and the files of a deferred
/// payload (an archive's members) are extracted before the drag starts, so a button let go meanwhile starts none.
mod wl_drag {
    use super::*;
    use gpui_linux::wayland_bridge::{self as bridge, SourceEvent};
    use std::io::Write;

    pub(super) const MIME_TYPES: [&str; 4] = ["text/uri-list", "text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

    /// The bytes of one type of the drag.
    pub(super) fn data(mime_type: &str, paths: &[PathBuf]) -> Option<Vec<u8>> {
        match mime_type {
            "text/uri-list" => Some(crate::uris::uri_list(paths).into_bytes()),
            "text/plain;charset=utf-8" | "UTF8_STRING" | "text/plain" => Some(plain_paths(paths).into_bytes()),
            _ => None,
        }
    }

    /// What the compositor said so far, and how the drag ended.
    #[derive(Default)]
    pub(super) struct Outcome {
        action: u32,
        dropped: bool,
    }

    impl Outcome {
        /// Takes one event; `Some(effect)` once the drag is over.
        pub(super) fn step(&mut self, event: &SourceEvent) -> Option<DropEffect> {
            match event {
                SourceEvent::Send { .. } => None,
                SourceEvent::Action(a) => {
                    self.action = *a;
                    None
                }
                SourceEvent::DropPerformed => {
                    self.dropped = true;
                    None
                }
                SourceEvent::Finished => Some(self.effect()),
                SourceEvent::Cancelled => Some(DropEffect(DROPEFFECT_NONE)),
            }
        }

        /// The effect of a drop whose target never said Finished (an old one): what was settled on, else a copy.
        pub(super) fn effect(&self) -> DropEffect {
            if !self.dropped && self.action == 0 {
                return DropEffect(DROPEFFECT_NONE);
            }
            DropEffect(if self.action & bridge::ACTION_MOVE != 0 { DROPEFFECT_MOVE } else { DROPEFFECT_COPY })
        }

        pub(super) fn dropped(&self) -> bool {
            self.dropped
        }
    }

    /// `None` when the bridge is not there (gpui is not on Wayland).
    pub(super) fn run(payload: &mut DragPayload, copy_only: bool) -> Option<anyhow::Result<DropEffect>> {
        if !bridge::available() {
            return None;
        }
        let paths = match payload.resolve().0 {
            Ok(paths) => paths.to_vec(),
            Err(msg) => return Some(Err(anyhow::anyhow!("{msg}"))),
        };
        if paths.is_empty() {
            return Some(Ok(DropEffect(DROPEFFECT_NONE)));
        }
        let allowed = if copy_only { DROPEFFECT_COPY_ONLY } else { DROPEFFECT_ALL };
        let actions = bridge::ACTION_COPY | if copy_only { 0 } else { bridge::ACTION_MOVE };
        let _guard = DragGuard::enter(allowed, (false, false, false));
        let rx = bridge::start_drag(MIME_TYPES.iter().map(|m| m.to_string()).collect(), actions)?;
        let mut outcome = Outcome::default();
        loop {
            // After the drop a target has FINISHED_TIMEOUT to say it is done; before it, the drag lasts what the person wants.
            let event = if outcome.dropped() {
                match rx.recv_timeout(FINISHED_TIMEOUT) {
                    Ok(e) => e,
                    Err(_) => return Some(Ok(outcome.effect())),
                }
            } else {
                match rx.recv() {
                    Ok(e) => e,
                    // (gpui's connection went away)
                    Err(_) => return Some(Ok(DropEffect(DROPEFFECT_NONE))),
                }
            };
            if let SourceEvent::DropPerformed = event {
                RECENT_DROP_STATE.store(pack_drop_state(monotonic_tick_ms(), (false, false, false), allowed), Ordering::SeqCst);
            }
            if let SourceEvent::Send { mime_type, fd } = event {
                // A writer of its own: a target that reads slowly (or never) must not stop the drag's events.
                if let Some(bytes) = data(&mime_type, &paths) {
                    std::thread::spawn(move || {
                        let _ = std::fs::File::from(fd).write_all(&bytes);
                    });
                }
                continue;
            }
            if let Some(effect) = outcome.step(&event) {
                return Some(Ok(effect));
            }
        }
    }
}

enum DragPayload {
    Ready(Vec<PathBuf>),
    Deferred(Option<std::thread::JoinHandle<anyhow::Result<Vec<PathBuf>>>>),
    Failed(String),
}

impl DragPayload {
    /// True once `resolve()` can run without blocking the drag polling loop.
    fn is_ready_to_resolve(&self) -> bool {
        match self {
            DragPayload::Ready(_) | DragPayload::Failed(_) | DragPayload::Deferred(None) => true,
            DragPayload::Deferred(Some(handle)) => handle.is_finished(),
        }
    }

    /// Resolves deferred paths on demand. Returns `(result, blocked_on_join)` so callers can
    /// extend post-drop timeouts after waiting for slow archive extraction.
    fn resolve(&mut self) -> (Result<&[PathBuf], &str>, bool) {
        let mut waited = false;
        if let DragPayload::Deferred(slot) = self {
            let next = match slot.take() {
                Some(handle) => {
                    waited = !handle.is_finished();
                    match handle.join() {
                        Ok(Ok(paths)) => DragPayload::Ready(paths),
                        Ok(Err(e)) => {
                            log::warn!("drag: deferred payload failed: {e:#}");
                            DragPayload::Failed(format!("{e:#}"))
                        }
                        Err(_) => {
                            log::warn!("drag: deferred payload thread panicked");
                            DragPayload::Failed("drag extraction thread panicked".to_string())
                        }
                    }
                }
                None => DragPayload::Failed("drag extraction handle already taken".to_string()),
            };
            *self = next;
        }
        match self {
            DragPayload::Ready(paths) => (Ok(paths.as_slice()), waited),
            DragPayload::Failed(msg) => (Err(msg.as_str()), waited),
            DragPayload::Deferred(_) => unreachable!(),
        }
    }

    fn failed_error(&self) -> Option<&str> {
        match self {
            DragPayload::Failed(msg) => Some(msg.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Target {
    /// The window under the pointer that receives the drop (`event.window` in ClientMessages).
    window: Window,
    /// Where XSendEvent is delivered (the `XdndProxy` window if one is active, else `window`).
    send_to: Window,
    /// Negotiated protocol version `min(5, target_version)`.
    version: u32,
}

struct TargetState {
    target: Target,
    awaiting_status: bool,
    pending_position: Option<(i16, i16, Atom)>,
    last_sent: Option<(i16, i16, Atom)>,
    accepted: bool,
    want_position: bool,
    status_rect: (u32, u32),
    accepted_action: Atom,
}

impl TargetState {
    fn new(target: Target) -> Self {
        Self {
            target,
            awaiting_status: false,
            pending_position: None,
            last_sent: None,
            accepted: false,
            want_position: true,
            status_rect: (0, 0),
            accepted_action: 0,
        }
    }

    fn matches_sender(&self, sender: Window) -> bool {
        sender == self.target.window || sender == self.target.send_to
    }

    fn should_send_position(&self, x: i16, y: i16, action: Atom) -> bool {
        let Some((lx, ly, la)) = self.last_sent else {
            return true;
        };
        if action != la {
            return true;
        }
        if (x, y) == (lx, ly) {
            return false;
        }
        self.want_position || !rect_contains(self.status_rect.0, self.status_rect.1, x, y)
    }

    /// Marks a new `XdndPosition` as in-flight and clears any earlier acceptance so a drop never
    /// relies on a stale `XdndStatus` when the latest position goes unanswered.
    fn note_position_sent(&mut self, x: i16, y: i16, action: Atom) {
        self.awaiting_status = true;
        self.accepted = false;
        self.accepted_action = 0;
        self.last_sent = Some((x, y, action));
        self.pending_position = None;
    }
}

struct SourceWindow<'a> {
    conn: &'a RustConnection,
    id: Window,
}

impl Drop for SourceWindow<'_> {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.id);
        // Sync before closing the X11 connection so the server finishes dispatching any final
        // XdndLeave/SelectionNotify before teardown.
        let _ = self.conn.sync();
    }
}

fn run_xdnd_drag(mut payload: DragPayload, copy_only: bool) -> anyhow::Result<DropEffect> {
    // On Wayland only gpui's own connection may start a drag (it owns the window and the press's serial).
    // Without it (gpui on XWayland, or a compositor without a data device) no drag starts, as before.
    if is_wayland_session() {
        if let Some(result) = wl_drag::run(&mut payload, copy_only) {
            return result;
        }
        return Ok(DropEffect(DROPEFFECT_NONE));
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return Ok(DropEffect(DROPEFFECT_NONE));
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return Ok(DropEffect(DROPEFFECT_NONE));
    };
    let root = screen.root;

    // Do not start a drag if button 1 was already released before the drag thread ran.
    let Some(initial_ptr) = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()) else {
        return Ok(DropEffect(DROPEFFECT_NONE));
    };
    if !initial_ptr.mask.contains(KeyButMask::BUTTON1) {
        return Ok(DropEffect(DROPEFFECT_NONE));
    }

    let allowed_mask = if copy_only { DROPEFFECT_COPY_ONLY } else { DROPEFFECT_ALL };
    let mut last_keys = keys_from_mask(initial_ptr.mask);
    let _guard = DragGuard::enter(allowed_mask, last_keys);

    let Ok(atoms_cookie) = XdndAtoms::new(&conn) else {
        return Ok(DropEffect(DROPEFFECT_NONE));
    };
    let Ok(atoms) = atoms_cookie.reply() else {
        return Ok(DropEffect(DROPEFFECT_NONE));
    };

    let Ok(source_id) = conn.generate_id() else {
        return Ok(DropEffect(DROPEFFECT_NONE));
    };
    // Unmapped InputOnly window: owns XdndSelection and receives XdndStatus/XdndFinished/SelectionRequest
    // without taking focus or interfering with GPUI's implicit pointer grab.
    let create_aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
    if conn
        .create_window(0, source_id, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &create_aux)
        .ok()
        .and_then(|c| c.check().ok())
        .is_none()
    {
        return Ok(DropEffect(DROPEFFECT_NONE));
    }
    let source = SourceWindow { conn: &conn, id: source_id };

    let selection_time = fetch_server_timestamp(&conn, source.id, atoms.XdndSelection);

    // Order matters: GPUI picks the first supported atom from XdndEnter/XdndTypeList and parses it as
    // file:// URIs, so text/uri-list must come before UTF8_STRING and text/plain.
    let offered_types = [atoms.TEXT_URI_LIST, atoms.UTF8_STRING, atoms.TEXT_PLAIN];
    let _ = conn.change_property32(PropMode::REPLACE, source.id, atoms.XdndTypeList, AtomEnum::ATOM, &offered_types);

    let allowed_actions: &[Atom] = if copy_only {
        &[atoms.XdndActionCopy, atoms.XdndActionLink]
    } else {
        &[atoms.XdndActionCopy, atoms.XdndActionMove, atoms.XdndActionLink]
    };
    let _ = conn.change_property32(PropMode::REPLACE, source.id, atoms.XdndActionList, AtomEnum::ATOM, allowed_actions);

    let _ = conn.set_selection_owner(source.id, atoms.XdndSelection, selection_time);
    let _ = conn.flush();
    let owned = conn
        .get_selection_owner(atoms.XdndSelection)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.owner == source.id);
    if !owned {
        log::warn!("drag: could not acquire XdndSelection ownership");
        return Ok(DropEffect(DROPEFFECT_NONE));
    }

    let escape_keycodes = find_escape_keycodes(&conn);
    let mut current: Option<TargetState> = None;
    let mut deferred_requests: Vec<SelectionRequestEvent> = Vec::new();
    let mut cancelled = false;
    let mut button_released = false;
    let mut last_sample: (i16, i16, Atom) = (initial_ptr.root_x, initial_ptr.root_y, atoms.XdndActionCopy);

    loop {
        // Pipeline pointer + keymap queries so each 8 ms tick costs a single roundtrip.
        let Ok(ptr_cookie) = conn.query_pointer(root) else {
            break;
        };
        let keymap_cookie = (!escape_keycodes.is_empty()).then(|| conn.query_keymap().ok()).flatten();
        let Ok(ptr) = ptr_cookie.reply() else {
            break;
        };
        let escape_down = keymap_cookie
            .and_then(|c| c.reply().ok())
            .is_some_and(|km| is_escape_pressed(&km.keys, &escape_keycodes));

        // Drain incoming XdndStatus and SelectionRequest events without blocking on unfinished archive
        // extraction (`allow_block = false`), so pointer tracking and Escape stay responsive.
        let _ = drain_events(
            &conn,
            source.id,
            &atoms,
            selection_time,
            &mut current,
            &mut payload,
            &mut deferred_requests,
            false,
            None,
        );

        if escape_down {
            cancelled = true;
            break;
        }
        // Still process the release sample's window, coordinates, and modifiers before leaving the
        // loop so a fast move across windows between two 8 ms ticks lands on the final window.
        button_released = !ptr.mask.contains(KeyButMask::BUTTON1);
        last_keys = keys_from_mask(ptr.mask);
        ACTIVE_KEYS.store(pack_key_bits(last_keys.0, last_keys.1, last_keys.2), Ordering::SeqCst);

        let (ctrl, shift, alt) = last_keys;
        let action = action_atom(choose_action(shift, ctrl, alt, copy_only), &atoms);
        last_sample = (ptr.root_x, ptr.root_y, action);
        let found = find_xdnd_target(&conn, root, ptr.child, ptr.root_x, ptr.root_y, source.id, &atoms);

        let target_changed = current.as_ref().map(|s| s.target) != found;
        if target_changed {
            if let Some(old) = current.take() {
                send_leave(&conn, source.id, old.target, &atoms);
            }
            if let Some(target) = found {
                send_enter(&conn, source.id, target, &offered_types, &atoms);
                let mut st = TargetState::new(target);
                send_position(&conn, source.id, target, ptr.root_x, ptr.root_y, selection_time, action, &atoms);
                st.note_position_sent(ptr.root_x, ptr.root_y, action);
                current = Some(st);
            }
        } else if let Some(st) = current.as_mut() {
            if st.should_send_position(ptr.root_x, ptr.root_y, action) {
                if !st.awaiting_status {
                    send_position(&conn, source.id, st.target, ptr.root_x, ptr.root_y, selection_time, action, &atoms);
                    st.note_position_sent(ptr.root_x, ptr.root_y, action);
                } else {
                    st.pending_position = Some((ptr.root_x, ptr.root_y, action));
                }
            }
        }

        if button_released {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    if cancelled || !button_released {
        reject_deferred_requests(&conn, &mut deferred_requests);
        if let Some(st) = current.take() {
            send_leave(&conn, source.id, st.target, &atoms);
        }
        return Ok(DropEffect(DROPEFFECT_NONE));
    }

    let Some(mut st) = current.take() else {
        reject_deferred_requests(&conn, &mut deferred_requests);
        return Ok(DropEffect(DROPEFFECT_NONE));
    };

    // Wait for any in-flight XdndStatus before deciding whether to drop; if no answer arrives in
    // time, treat the target as not accepting rather than dropping on an earlier stale acceptance.
    let mut status_deadline = Instant::now() + DROP_STATUS_TIMEOUT;
    loop {
        let block_for_status =
            st.awaiting_status && deferred_requests.iter().any(|r| st.matches_sender(r.requestor));
        let mut holder = Some(st);
        let out = drain_events(
            &conn,
            source.id,
            &atoms,
            selection_time,
            &mut holder,
            &mut payload,
            &mut deferred_requests,
            block_for_status,
            None,
        );
        st = holder.unwrap();
        if out.waited_on_deferred {
            status_deadline = Instant::now() + DROP_STATUS_TIMEOUT;
        }

        if !st.awaiting_status {
            if let Some((px, py, pact)) = st.pending_position.take() {
                if st.should_send_position(px, py, pact) {
                    send_position(&conn, source.id, st.target, px, py, selection_time, pact, &atoms);
                    st.note_position_sent(px, py, pact);
                }
            }
        }
        if !st.awaiting_status || Instant::now() >= status_deadline {
            break;
        }
        std::thread::sleep(EVENT_STEP);
    }

    if st.awaiting_status || !st.accepted {
        reject_deferred_requests(&conn, &mut deferred_requests);
        send_leave(&conn, source.id, st.target, &atoms);
        if let Some(msg) = payload.failed_error() {
            anyhow::bail!("{msg}");
        }
        return Ok(DropEffect(DROPEFFECT_NONE));
    }

    // Drain once more (now allowing deferred extraction to finish) so any SelectionRequest sent
    // during XdndPosition is answered and flushed before XdndDrop.
    let mut holder = Some(st);
    let _ = drain_events(
        &conn,
        source.id,
        &atoms,
        selection_time,
        &mut holder,
        &mut payload,
        &mut deferred_requests,
        true,
        None,
    );
    st = holder.unwrap();

    // WHY: the GPUI window where the press started holds X11's implicit button grab and receives the
    // physical ButtonRelease first, which runs `cx.active_drag = None` across the whole app before our
    // XdndDrop arrives. Re-entering XDND on own-process windows after button release resets GPUI's
    // `xdnd_state` via XdndLeave, triggers a fresh `ConvertSelection` on XdndPosition, and makes GPUI
    // emit `FileDropEvent::Entered` to restore `cx.active_drag` right before XdndDrop submits it.
    if is_own_process_target(&conn, root, st.target, &atoms) {
        let target = st.target;
        let (fx, fy, faction) = last_sample;
        send_leave(&conn, source.id, target, &atoms);
        send_enter(&conn, source.id, target, &offered_types, &atoms);
        st = TargetState::new(target);
        send_position(&conn, source.id, target, fx, fy, selection_time, faction, &atoms);
        st.note_position_sent(fx, fy, faction);

        let mut reenter_served_selection = false;
        let mut reenter_deadline = Instant::now() + DROP_STATUS_TIMEOUT;
        loop {
            let mut holder = Some(st);
            let out = drain_events(
                &conn,
                source.id,
                &atoms,
                selection_time,
                &mut holder,
                &mut payload,
                &mut deferred_requests,
                true,
                None,
            );
            st = holder.unwrap();
            if out.waited_on_deferred {
                reenter_deadline = Instant::now() + DROP_STATUS_TIMEOUT;
            }
            if out.served_data_selection {
                reenter_served_selection = true;
            }
            if (!st.awaiting_status && reenter_served_selection) || Instant::now() >= reenter_deadline {
                break;
            }
            std::thread::sleep(EVENT_STEP);
        }

        if st.awaiting_status || !st.accepted || !reenter_served_selection {
            reject_deferred_requests(&conn, &mut deferred_requests);
            send_leave(&conn, source.id, st.target, &atoms);
            if let Some(msg) = payload.failed_error() {
                anyhow::bail!("{msg}");
            }
            return Ok(DropEffect(DROPEFFECT_NONE));
        }
    }

    RECENT_DROP_STATE.store(pack_drop_state(monotonic_tick_ms(), last_keys, allowed_mask), Ordering::SeqCst);
    send_drop(&conn, source.id, st.target, selection_time, &atoms);

    let mut finished_effect: Option<DropEffect> = None;
    let mut finish_deadline = Instant::now() + FINISHED_TIMEOUT;
    let mut holder = Some(st);
    while finished_effect.is_none() && Instant::now() < finish_deadline {
        let out = drain_events(
            &conn,
            source.id,
            &atoms,
            selection_time,
            &mut holder,
            &mut payload,
            &mut deferred_requests,
            true,
            Some(&mut finished_effect),
        );
        if out.waited_on_deferred {
            // Do not let a slow archive extraction consume the target's 3-second window to finish.
            finish_deadline = Instant::now() + FINISHED_TIMEOUT;
        }
        if finished_effect.is_some() {
            break;
        }
        std::thread::sleep(EVENT_STEP);
    }

    if let Some(msg) = payload.failed_error() {
        anyhow::bail!("{msg}");
    }
    Ok(finished_effect.unwrap_or(DropEffect(DROPEFFECT_NONE)))
}

/// Fetches a valid X server timestamp via a zero-length PropertyNotify on our hidden source window.
fn fetch_server_timestamp(conn: &RustConnection, source: Window, prop: Atom) -> u32 {
    if conn
        .change_property32(PropMode::APPEND, source, prop, AtomEnum::ATOM, &[])
        .is_err()
        || conn.flush().is_err()
    {
        return x11rb::CURRENT_TIME;
    }
    let deadline = Instant::now() + TIMESTAMP_TIMEOUT;
    while Instant::now() < deadline {
        match conn.poll_for_event() {
            Ok(Some(Event::PropertyNotify(ev))) if ev.window == source && ev.atom == prop => {
                return ev.time;
            }
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            Err(_) => break,
        }
    }
    x11rb::CURRENT_TIME
}

fn find_escape_keycodes(conn: &RustConnection) -> Vec<u8> {
    let min = conn.setup().min_keycode;
    let max = conn.setup().max_keycode;
    let count = max.saturating_sub(min).saturating_add(1);
    let Some(reply) = conn.get_keyboard_mapping(min, count).ok().and_then(|c| c.reply().ok()) else {
        return Vec::new();
    };
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, chunk) in reply.keysyms.chunks(per).enumerate() {
        if chunk.contains(&XK_ESCAPE) {
            if let Ok(kc) = u8::try_from(usize::from(min) + idx) {
                out.push(kc);
            }
        }
    }
    out
}

fn is_escape_pressed(keymap: &[u8; 32], escape_keycodes: &[u8]) -> bool {
    escape_keycodes.iter().any(|&kc| (keymap[(kc / 8) as usize] & (1 << (kc % 8))) != 0)
}

/// Walks down the window tree at `(root_x, root_y)` from `first_child` until a window declares
/// `XdndAware` (directly or through a validated `XdndProxy`). Works both under a reparenting WM
/// (where top-level apps sit inside frame windows) and under bare Xvfb (direct children of root).
fn find_xdnd_target(
    conn: &RustConnection,
    root: Window,
    first_child: Window,
    root_x: i16,
    root_y: i16,
    source_window: Window,
    atoms: &XdndAtoms,
) -> Option<Target> {
    if first_child == 0 {
        return probe_xdnd_target(conn, root, source_window, atoms);
    }
    let mut cur = first_child;
    for _ in 0..MAX_TREE_DEPTH {
        if cur == 0 || cur == source_window {
            break;
        }
        if let Some(target) = probe_xdnd_target(conn, cur, source_window, atoms) {
            return Some(target);
        }
        let Some(reply) = conn.translate_coordinates(root, cur, root_x, root_y).ok().and_then(|c| c.reply().ok()) else {
            break;
        };
        if reply.child == 0 || reply.child == cur {
            break;
        }
        cur = reply.child;
    }
    None
}

fn probe_xdnd_target(conn: &RustConnection, win: Window, source_window: Window, atoms: &XdndAtoms) -> Option<Target> {
    let proxy_cookie = conn.get_property(false, win, atoms.XdndProxy, AtomEnum::ANY, 0, 1).ok()?;
    let aware_cookie = conn.get_property(false, win, atoms.XdndAware, AtomEnum::ANY, 0, 1).ok()?;

    if let Ok(proxy_reply) = proxy_cookie.reply() {
        if let Some(proxy) = first_u32_prop(&proxy_reply) {
            if proxy != 0 && proxy != source_window {
                // XDND spec requires verifying the proxy's own XdndProxy points to itself to guard against stale windows.
                let self_cookie = conn.get_property(false, proxy, atoms.XdndProxy, AtomEnum::ANY, 0, 1).ok();
                let proxy_aware_cookie = conn.get_property(false, proxy, atoms.XdndAware, AtomEnum::ANY, 0, 1).ok();
                let valid_proxy = self_cookie
                    .and_then(|c| c.reply().ok())
                    .and_then(|r| first_u32_prop(&r))
                    == Some(proxy);
                if valid_proxy {
                    if let Some(ver) = proxy_aware_cookie
                        .and_then(|c| c.reply().ok())
                        .and_then(|r| first_u32_prop(&r))
                        .filter(|&v| v > 0)
                    {
                        return Some(Target { window: win, send_to: proxy, version: ver.min(XDND_VERSION) });
                    }
                }
            }
        }
    }

    if let Ok(aware_reply) = aware_cookie.reply() {
        if let Some(ver) = first_u32_prop(&aware_reply).filter(|&v| v > 0) {
            return Some(Target { window: win, send_to: win, version: ver.min(XDND_VERSION) });
        }
    }
    None
}

fn first_u32_prop(reply: &x11rb::protocol::xproto::GetPropertyReply) -> Option<u32> {
    if reply.format != 32 {
        return None;
    }
    reply.value32()?.next()
}

/// Climbs up from `start` toward `root` looking for `_NET_WM_PID` on the client or its top-level ancestor.
fn window_pid(conn: &RustConnection, root: Window, start: Window, atoms: &XdndAtoms) -> Option<u32> {
    let mut cur = start;
    for _ in 0..MAX_TREE_DEPTH {
        if cur == 0 || cur == root {
            break;
        }
        if let Some(pid) = conn
            .get_property(false, cur, atoms._NET_WM_PID, AtomEnum::ANY, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| first_u32_prop(&r))
            .filter(|&p| p != 0)
        {
            return Some(pid);
        }
        let Some(tree) = conn.query_tree(cur).ok().and_then(|c| c.reply().ok()) else {
            break;
        };
        if tree.parent == 0 || tree.parent == root || tree.parent == cur {
            break;
        }
        cur = tree.parent;
    }
    None
}

fn is_own_process_target(conn: &RustConnection, root: Window, target: Target, atoms: &XdndAtoms) -> bool {
    let our_pid = std::process::id();
    if let Some(pid) = window_pid(conn, root, target.window, atoms) {
        return pid == our_pid;
    }
    if target.send_to != target.window {
        if let Some(pid) = window_pid(conn, root, target.send_to, atoms) {
            return pid == our_pid;
        }
    }
    false
}

fn send_client_message(conn: &RustConnection, send_to: Window, event_window: Window, type_: Atom, data: [u32; 5]) {
    let event = ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: event_window,
        type_,
        data: ClientMessageData::from(data),
    };
    let _ = conn.send_event(false, send_to, EventMask::NO_EVENT, event);
    let _ = conn.flush();
}

fn send_enter(conn: &RustConnection, source: Window, target: Target, types: &[Atom], atoms: &XdndAtoms) {
    let flags = enter_flags(target.version, types.len());
    let t0 = types.first().copied().unwrap_or(0);
    let t1 = types.get(1).copied().unwrap_or(0);
    let t2 = types.get(2).copied().unwrap_or(0);
    send_client_message(conn, target.send_to, target.window, atoms.XdndEnter, [source, flags, t0, t1, t2]);
}

fn send_position(
    conn: &RustConnection,
    source: Window,
    target: Target,
    root_x: i16,
    root_y: i16,
    timestamp: u32,
    action: Atom,
    atoms: &XdndAtoms,
) {
    let ts = if target.version >= 1 { timestamp } else { 0 };
    let act = if target.version >= 2 { action } else { 0 };
    send_client_message(
        conn,
        target.send_to,
        target.window,
        atoms.XdndPosition,
        [source, 0, pack_xy(root_x, root_y), ts, act],
    );
}

fn send_leave(conn: &RustConnection, source: Window, target: Target, atoms: &XdndAtoms) {
    send_client_message(conn, target.send_to, target.window, atoms.XdndLeave, [source, 0, 0, 0, 0]);
}

fn send_drop(conn: &RustConnection, source: Window, target: Target, timestamp: u32, atoms: &XdndAtoms) {
    let ts = if target.version >= 1 { timestamp } else { 0 };
    send_client_message(conn, target.send_to, target.window, atoms.XdndDrop, [source, 0, ts, 0, 0]);
}

#[derive(Default, Clone, Copy)]
struct DrainOutcome {
    waited_on_deferred: bool,
    served_data_selection: bool,
}

#[derive(Default, Clone, Copy)]
struct SelectionOutcome {
    waited_on_deferred: bool,
    served_data: bool,
}

/// Processes all queued X events on our drag connection and answers any previously queued
/// deferred `SelectionRequest`s once extraction has finished (or immediately when `allow_block` is true).
fn drain_events(
    conn: &RustConnection,
    source: Window,
    atoms: &XdndAtoms,
    selection_time: u32,
    current: &mut Option<TargetState>,
    payload: &mut DragPayload,
    deferred_requests: &mut Vec<SelectionRequestEvent>,
    allow_block: bool,
    mut finished_out: Option<&mut Option<DropEffect>>,
) -> DrainOutcome {
    let mut outcome = DrainOutcome::default();
    loop {
        let ev = match conn.poll_for_event() {
            Ok(Some(e)) => e,
            Ok(None) | Err(_) => break,
        };
        match ev {
            Event::SelectionRequest(req) => {
                let sel = handle_selection_request(
                    conn,
                    req,
                    atoms,
                    selection_time,
                    payload,
                    deferred_requests,
                    allow_block,
                );
                outcome.waited_on_deferred |= sel.waited_on_deferred;
                outcome.served_data_selection |= sel.served_data;
            }
            Event::ClientMessage(cm) if cm.format == 32 => {
                let d = cm.data.as_data32();
                if cm.type_ == atoms.XdndStatus {
                    if let Some(st) = current.as_mut().filter(|s| s.matches_sender(d[0])) {
                        st.awaiting_status = false;
                        st.accepted = (d[1] & 1) != 0;
                        st.want_position = (d[1] & 2) != 0;
                        st.status_rect = (d[2], d[3]);
                        st.accepted_action = if st.accepted {
                            if d[4] != 0 {
                                d[4]
                            } else {
                                st.last_sent.map_or(atoms.XdndActionCopy, |(_, _, a)| a)
                            }
                        } else {
                            0
                        };
                        if let Some((px, py, pact)) = st.pending_position.take() {
                            if st.should_send_position(px, py, pact) {
                                send_position(conn, source, st.target, px, py, selection_time, pact, atoms);
                                st.note_position_sent(px, py, pact);
                            }
                        }
                    }
                } else if cm.type_ == atoms.XdndFinished {
                    if let Some(slot) = finished_out.as_deref_mut() {
                        if let Some(st) = current.as_ref().filter(|s| s.matches_sender(d[0])) {
                            *slot = Some(finished_drop_effect(
                                st.target.version,
                                d[1],
                                d[2],
                                st.accepted_action,
                                atoms.XdndActionCopy,
                                atoms.XdndActionMove,
                                atoms.XdndActionLink,
                            ));
                        }
                    }
                }
            }
            // Ignore X errors from vanished target windows and unrelated events.
            _ => {}
        }
    }

    if !deferred_requests.is_empty() && (allow_block || payload.is_ready_to_resolve()) {
        for req in std::mem::take(deferred_requests) {
            let sel = answer_data_selection_request(conn, &req, atoms, payload);
            outcome.waited_on_deferred |= sel.waited_on_deferred;
            outcome.served_data_selection |= sel.served_data;
        }
    }

    outcome
}

fn reject_deferred_requests(conn: &RustConnection, deferred_requests: &mut Vec<SelectionRequestEvent>) {
    let none = Atom::from(AtomEnum::NONE);
    for req in deferred_requests.drain(..) {
        send_selection_notify(conn, &req, none);
    }
}

/// Rejects selection requests stamped before our current drag acquired `XdndSelection` so a late
/// request from an earlier drag never reads the next drag's files. `CurrentTime` (0) is always accepted.
fn selection_time_accepts(selection_time: u32, req_time: u32) -> bool {
    req_time == x11rb::CURRENT_TIME
        || selection_time == x11rb::CURRENT_TIME
        || (req_time.wrapping_sub(selection_time) as i32) >= 0
}

fn handle_selection_request(
    conn: &RustConnection,
    req: SelectionRequestEvent,
    atoms: &XdndAtoms,
    selection_time: u32,
    payload: &mut DragPayload,
    deferred_requests: &mut Vec<SelectionRequestEvent>,
    allow_block: bool,
) -> SelectionOutcome {
    let none = Atom::from(AtomEnum::NONE);
    if req.selection != atoms.XdndSelection || !selection_time_accepts(selection_time, req.time) {
        send_selection_notify(conn, &req, none);
        return SelectionOutcome::default();
    }
    let dest_prop = if req.property == none { req.target } else { req.property };

    // Metadata queries never block on deferred extraction.
    if req.target == atoms.TARGETS {
        let supported = [atoms.TARGETS, atoms.TIMESTAMP, atoms.TEXT_URI_LIST, atoms.UTF8_STRING, atoms.TEXT_PLAIN];
        let ok = conn
            .change_property32(PropMode::REPLACE, req.requestor, dest_prop, AtomEnum::ATOM, &supported)
            .ok()
            .and_then(|c| c.check().ok())
            .is_some();
        send_selection_notify(conn, &req, if ok { dest_prop } else { none });
        return SelectionOutcome::default();
    }
    if req.target == atoms.TIMESTAMP {
        let ok = conn
            .change_property32(PropMode::REPLACE, req.requestor, dest_prop, AtomEnum::INTEGER, &[selection_time])
            .ok()
            .and_then(|c| c.check().ok())
            .is_some();
        send_selection_notify(conn, &req, if ok { dest_prop } else { none });
        return SelectionOutcome::default();
    }

    let is_uri_list = req.target == atoms.TEXT_URI_LIST;
    let is_plain = req.target == atoms.UTF8_STRING
        || req.target == atoms.TEXT_PLAIN
        || req.target == atoms.TEXT_PLAIN_UTF8
        || req.target == Atom::from(AtomEnum::STRING);
    if !is_uri_list && !is_plain {
        send_selection_notify(conn, &req, none);
        return SelectionOutcome::default();
    }

    // While the user is still dragging (`!allow_block`), do not block the polling thread on an
    // unfinished archive extraction: queue the request and answer it once `is_finished()` is true.
    if !allow_block && !payload.is_ready_to_resolve() {
        deferred_requests.push(req);
        return SelectionOutcome::default();
    }

    answer_data_selection_request(conn, &req, atoms, payload)
}

fn answer_data_selection_request(
    conn: &RustConnection,
    req: &SelectionRequestEvent,
    atoms: &XdndAtoms,
    payload: &mut DragPayload,
) -> SelectionOutcome {
    let none = Atom::from(AtomEnum::NONE);
    let dest_prop = if req.property == none { req.target } else { req.property };
    let is_uri_list = req.target == atoms.TEXT_URI_LIST;

    let (resolved, waited) = payload.resolve();
    let Ok(paths) = resolved else {
        send_selection_notify(conn, req, none);
        return SelectionOutcome { waited_on_deferred: waited, served_data: false };
    };
    let bytes = if is_uri_list {
        crate::uris::uri_list(paths).into_bytes()
    } else {
        plain_paths(paths).into_bytes()
    };
    let ok = conn
        .change_property8(PropMode::REPLACE, req.requestor, dest_prop, req.target, &bytes)
        .ok()
        .and_then(|c| c.check().ok())
        .is_some();
    send_selection_notify(conn, req, if ok { dest_prop } else { none });
    SelectionOutcome { waited_on_deferred: waited, served_data: ok }
}

fn send_selection_notify(conn: &RustConnection, req: &SelectionRequestEvent, property: Atom) {
    let notify = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: req.time,
        requestor: req.requestor,
        selection: req.selection,
        target: req.target,
        property,
    };
    let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
    let _ = conn.flush();
}

#[cfg(test)]
mod wayland_tests {
    use super::wl_drag::{data, MIME_TYPES, Outcome};
    use super::*;
    use gpui_linux::wayland_bridge::{self as bridge, SourceEvent};

    fn run(events: Vec<SourceEvent>) -> Option<DropEffect> {
        let mut o = Outcome::default();
        events.iter().find_map(|e| o.step(e))
    }

    #[test]
    fn the_drag_offers_a_uri_list_first_and_the_paths_as_text() {
        let paths = vec![PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/ñ#%.png")];
        assert_eq!(MIME_TYPES[0], "text/uri-list");
        assert_eq!(data("text/uri-list", &paths).unwrap(), crate::uris::uri_list(&paths).into_bytes());
        for m in &MIME_TYPES[1..] {
            assert_eq!(data(m, &paths).unwrap(), b"/tmp/a b.txt\n/tmp/\xc3\xb1#%.png".to_vec(), "{m}");
        }
        assert!(data("image/png", &paths).is_none());
    }

    #[test]
    fn the_effect_follows_what_the_compositor_settled_on() {
        use SourceEvent::*;
        let mv = bridge::ACTION_MOVE;
        let cp = bridge::ACTION_COPY;
        assert_eq!(run(vec![Action(cp), Action(mv), DropPerformed, Finished]), Some(DropEffect(DROPEFFECT_MOVE)));
        assert_eq!(run(vec![Action(mv), Action(cp), DropPerformed, Finished]), Some(DropEffect(DROPEFFECT_COPY)));
        assert_eq!(run(vec![Action(cp), Cancelled]), Some(DropEffect(DROPEFFECT_NONE)));
        assert_eq!(run(vec![Cancelled]), Some(DropEffect(DROPEFFECT_NONE)));
        // still running: no answer yet
        assert_eq!(run(vec![Action(cp), DropPerformed]), None);
        // a target that never says Finished: the drop counts as what was settled on, else a copy
        let mut o = Outcome::default();
        o.step(&DropPerformed);
        assert!(o.dropped());
        assert_eq!(o.effect(), DropEffect(DROPEFFECT_COPY));
        assert_eq!(Outcome::default().effect(), DropEffect(DROPEFFECT_NONE));
    }

    #[test]
    fn without_gpui_on_wayland_the_drag_is_left_to_the_old_way() {
        // (no gpui client runs in tests, so the bridge is not there)
        assert!(!bridge::available());
        let mut payload = DragPayload::Ready(vec![PathBuf::from("/tmp")]);
        assert!(wl_drag::run(&mut payload, false).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_follows_modifiers_and_respects_copy_only() {
        // Plain drag defaults to copy.
        assert_eq!(choose_action(false, false, false, false), DragAction::Copy);
        assert_eq!(choose_action(false, false, false, true), DragAction::Copy);
        // Shift requests move unless copy_only forbids it.
        assert_eq!(choose_action(true, false, false, false), DragAction::Move);
        assert_eq!(choose_action(true, false, false, true), DragAction::Copy);
        // Ctrl forces copy.
        assert_eq!(choose_action(false, true, false, false), DragAction::Copy);
        assert_eq!(choose_action(false, true, false, true), DragAction::Copy);
        // Ctrl+Shift or Alt requests link (allowed even when copy_only).
        assert_eq!(choose_action(true, true, false, false), DragAction::Link);
        assert_eq!(choose_action(true, true, false, true), DragAction::Link);
        assert_eq!(choose_action(false, false, true, false), DragAction::Link);
        assert_eq!(choose_action(false, false, true, true), DragAction::Link);
    }

    #[test]
    fn drop_effect_maps_actions_for_v5_and_older_targets() {
        let (copy, move_, link) = (10, 20, 30);
        assert_eq!(action_to_drop_effect(copy, copy, move_, link), DropEffect(1));
        assert_eq!(action_to_drop_effect(move_, copy, move_, link), DropEffect(2));
        assert_eq!(action_to_drop_effect(link, copy, move_, link), DropEffect(4));
        assert_eq!(action_to_drop_effect(99, copy, move_, link), DropEffect(0));
        assert_eq!(action_to_drop_effect(0, copy, move_, link), DropEffect(0));

        // XDND v5: bit 0 of flags gates acceptance, action comes from data[2] (with status fallback).
        assert_eq!(finished_drop_effect(5, 1, copy, move_, copy, move_, link), DropEffect(1));
        assert_eq!(finished_drop_effect(5, 1, move_, copy, copy, move_, link), DropEffect(2));
        assert_eq!(finished_drop_effect(5, 1, link, copy, copy, move_, link), DropEffect(4));
        assert_eq!(finished_drop_effect(5, 0, copy, copy, copy, move_, link), DropEffect(0));
        assert_eq!(finished_drop_effect(5, 1, 0, move_, copy, move_, link), DropEffect(2));

        // XDND < 5: ignores v5 flags/action and uses the last accepted XdndStatus action.
        assert_eq!(finished_drop_effect(4, 0, 0, move_, copy, move_, link), DropEffect(2));
        assert_eq!(finished_drop_effect(3, 0, 0, link, copy, move_, link), DropEffect(4));
        assert_eq!(finished_drop_effect(3, 0, 0, 0, copy, move_, link), DropEffect(0));
    }

    #[test]
    fn xdnd_geometry_flags_and_plain_paths_encode_cleanly() {
        assert_eq!(pack_xy(100, 200), (100u32 << 16) | 200u32);
        assert_eq!(pack_xy(-5, 12), ((u16::MAX - 4) as u32) << 16 | 12u32);

        let xy = pack_xy(10, 20);
        let wh = (50u32 << 16) | 30u32;
        assert!(rect_contains(xy, wh, 10, 20));
        assert!(rect_contains(xy, wh, 59, 49));
        assert!(!rect_contains(xy, wh, 60, 20));
        assert!(!rect_contains(xy, wh, 10, 50));
        assert!(!rect_contains(xy, 0, 10, 20));

        assert_eq!(enter_flags(5, 3), 5u32 << 24);
        assert_eq!(enter_flags(5, 4), (5u32 << 24) | 1);
        assert_eq!(enter_flags(7, 2), 5u32 << 24);
        assert_eq!(enter_flags(3, 1), 3u32 << 24);

        let list = [PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b c.txt")];
        assert_eq!(plain_paths(&list), "/tmp/a.txt\n/tmp/b c.txt");
        assert_eq!(plain_paths(&[]), "");
    }

    #[test]
    fn our_drag_running_is_false_when_idle_and_empty_paths_return_zero() {
        assert!(!our_drag_running());
        assert_eq!(drag_out(0, 0, &[]).unwrap(), DropEffect(0));
        assert_eq!(drag_out_copy_only(0, 0, &[]).unwrap(), DropEffect(0));
        assert!(!our_drag_running());
    }

    #[test]
    fn selection_time_rejects_older_timestamps_and_accepts_current_time() {
        assert!(selection_time_accepts(1000, x11rb::CURRENT_TIME));
        assert!(selection_time_accepts(x11rb::CURRENT_TIME, 500));
        assert!(selection_time_accepts(1000, 1000));
        assert!(selection_time_accepts(1000, 1001));
        assert!(!selection_time_accepts(1000, 999));
        // 32-bit server millisecond wraparound (~49.7 days).
        assert!(!selection_time_accepts(10, u32::MAX - 5));
        assert!(selection_time_accepts(u32::MAX - 5, 10));
    }

    #[test]
    fn drop_state_packing_and_dnd_hint_allowed_keep_hover_hint_separate() {
        let raw = pack_drop_state(500, (true, false, true), DROPEFFECT_COPY_ONLY);
        assert_eq!(unpack_drop_state(raw, 500), Some(((true, false, true), DROPEFFECT_COPY_ONLY)));
        assert_eq!(unpack_drop_state(raw, 500 + RECENT_DROP_WINDOW_MS), Some(((true, false, true), DROPEFFECT_COPY_ONLY)));
        assert_eq!(unpack_drop_state(raw, 500 + RECENT_DROP_WINDOW_MS + 1), None);
        assert_eq!(unpack_drop_state(0, 500), None);

        RECENT_DROP_STATE.store(0, Ordering::SeqCst);
        crate::dnd_hint::set(crate::dnd_hint::COPY);
        assert_eq!(crate::dnd_hint::allowed(), DROPEFFECT_ALL, "hover hint must not clobber allowed effects");
        crate::dnd_hint::set(crate::dnd_hint::NONE);
        assert_eq!(crate::dnd_hint::allowed(), DROPEFFECT_ALL);
    }

    // X11 integration tests below drive a headless Xvfb server using XTEST and must never run against
    // the user's real display. Run with:
    //   xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1
    mod x11_tests {
        use super::*;
        use std::sync::{OnceLock, mpsc};
        use x11rb::protocol::xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
            MOTION_NOTIFY_EVENT,
        };
        use x11rb::protocol::xtest;

        /// Keeps one X11 connection open for the duration of the test binary so Xvfb does not
        /// trigger a server reset whenever the client count hits zero between tests.
        fn connect_xvfb() -> (RustConnection, usize) {
            static KEEPALIVE: OnceLock<RustConnection> = OnceLock::new();
            KEEPALIVE.get_or_init(|| RustConnection::connect(None).expect("Xvfb keepalive").0);
            RustConnection::connect(None).expect("Xvfb connection")
        }

        struct ButtonGuard<'a> {
            conn: &'a RustConnection,
            held: bool,
        }

        impl Drop for ButtonGuard<'_> {
            fn drop(&mut self) {
                if self.held {
                    let _ = xtest::fake_input(self.conn, BUTTON_RELEASE_EVENT, 1, 0, 0, 0, 0, 0);
                    let _ = self.conn.flush();
                }
            }
        }

        fn xtest_move(conn: &RustConnection, root: Window, x: i16, y: i16) {
            xtest::fake_input(conn, MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0).unwrap();
            conn.flush().unwrap();
            let _ = conn.query_pointer(root).unwrap().reply();
        }

        fn xtest_press(conn: &RustConnection, root: Window) -> ButtonGuard<'_> {
            xtest::fake_input(conn, BUTTON_PRESS_EVENT, 1, 0, 0, 0, 0, 0).unwrap();
            conn.flush().unwrap();
            let _ = conn.query_pointer(root).unwrap().reply();
            ButtonGuard { conn, held: true }
        }

        fn xtest_release(guard: &mut ButtonGuard<'_>, root: Window) {
            if guard.held {
                xtest::fake_input(guard.conn, BUTTON_RELEASE_EVENT, 1, 0, 0, 0, 0, 0).unwrap();
                guard.conn.flush().unwrap();
                let _ = guard.conn.query_pointer(root).unwrap().reply();
                guard.held = false;
            }
        }

        fn create_mapped_window(
            conn: &RustConnection,
            parent: Window,
            x: i16,
            y: i16,
            w: u16,
            h: u16,
        ) -> Window {
            let win = conn.generate_id().unwrap();
            let aux = CreateWindowAux::new().override_redirect(1);
            conn.create_window(0, win, parent, x, y, w, h, 0, WindowClass::INPUT_OUTPUT, 0, &aux)
                .unwrap()
                .check()
                .unwrap();
            conn.map_window(win).unwrap().check().unwrap();
            conn.flush().unwrap();
            win
        }

        fn wait_until_drag_running(timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if our_drag_running() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            false
        }

        fn poll_event_timeout(conn: &RustConnection, timeout: Duration) -> Option<Event> {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if let Ok(Some(ev)) = conn.poll_for_event() {
                    return Some(ev);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            None
        }

        fn send_status(
            conn: &RustConnection,
            target: Window,
            source: Window,
            accepted: bool,
            action: Atom,
            atoms: &XdndAtoms,
        ) {
            let flags = u32::from(accepted);
            send_client_message(conn, source, source, atoms.XdndStatus, [target, flags, 0, 0, action]);
        }

        fn send_finished(
            conn: &RustConnection,
            target: Window,
            source: Window,
            accepted: bool,
            action: Atom,
            atoms: &XdndAtoms,
        ) {
            let flags = u32::from(accepted);
            send_client_message(conn, source, source, atoms.XdndFinished, [target, flags, action, 0, 0]);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_drag_out_delivers_uri_list_and_returns_copy_effect() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();
            let xdnd_data = conn.intern_atom(false, b"XDND_DATA").unwrap().reply().unwrap().atom;

            let target = create_mapped_window(&conn, root, 200, 200, 200, 200);
            conn.change_property32(PropMode::REPLACE, target, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            // Press button 1 outside the target window.
            xtest_move(&conn, root, 40, 40);
            let mut btn = xtest_press(&conn, root);

            let files = vec![PathBuf::from("/tmp/rf-dnd one.txt"), PathBuf::from("/tmp/rf-dnd-two.png")];
            let expected_uris = crate::uris::uri_list(&files);
            let files_for_drag = files.clone();

            assert!(!our_drag_running());
            let handle = std::thread::spawn(move || drag_out(0, 0, &files_for_drag));
            assert!(wait_until_drag_running(Duration::from_secs(2)), "our_drag_running must be true during drag");

            // Move pointer into the XdndAware target.
            xtest_move(&conn, root, 280, 280);

            let mut got_enter = false;
            let mut got_position = false;
            let mut got_drop = false;
            let mut source_win: Window = 0;
            let mut drop_ts: u32 = 0;

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !got_drop {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        got_enter = true;
                        source_win = d[0];
                        assert_eq!(d[1] >> 24, 5, "negotiated version must be 5");
                        assert_eq!(d[2], atoms.TEXT_URI_LIST, "text/uri-list must be first for GPUI");
                    } else if cm.type_ == atoms.XdndPosition {
                        got_position = true;
                        assert_eq!(d[0], source_win);
                        send_status(&conn, target, source_win, true, atoms.XdndActionCopy, &atoms);
                        // Release button 1 once the target has acknowledged the position.
                        xtest_release(&mut btn, root);
                    } else if cm.type_ == atoms.XdndDrop {
                        got_drop = true;
                        drop_ts = d[2];
                    }
                }
            }
            assert!(got_enter, "target must receive XdndEnter");
            assert!(got_position, "target must receive XdndPosition");
            assert!(got_drop, "target must receive XdndDrop");

            // Request text/uri-list from XdndSelection and verify the exact payload.
            conn.convert_selection(target, atoms.XdndSelection, atoms.TEXT_URI_LIST, xdnd_data, drop_ts)
                .unwrap()
                .check()
                .unwrap();
            let mut got_selection = false;
            let sel_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < sel_deadline {
                if let Some(Event::SelectionNotify(sn)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    assert_eq!(sn.property, xdnd_data, "selection conversion must succeed");
                    let reply = conn
                        .get_property(true, target, xdnd_data, AtomEnum::ANY, 0, 65536)
                        .unwrap()
                        .reply()
                        .unwrap();
                    let text = String::from_utf8(reply.value).unwrap();
                    assert_eq!(text, expected_uris);
                    got_selection = true;
                    break;
                }
            }
            assert!(got_selection, "target must receive SelectionNotify");

            send_finished(&conn, target, source_win, true, atoms.XdndActionCopy, &atoms);

            let result = handle.join().unwrap().unwrap();
            assert_eq!(result, DropEffect(DROPEFFECT_COPY));
            assert!(!our_drag_running(), "our_drag_running must be false after drag ends");
            let _ = conn.destroy_window(target);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_drop_outside_any_target_returns_zero() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;

            xtest_move(&conn, root, 25, 25);
            let mut btn = xtest_press(&conn, root);

            let files = vec![PathBuf::from("/tmp/outside.txt")];
            let handle = std::thread::spawn(move || drag_out(0, 0, &files));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 60, 60);
            std::thread::sleep(Duration::from_millis(30));
            xtest_release(&mut btn, root);

            let result = handle.join().unwrap().unwrap();
            assert_eq!(result, DropEffect(DROPEFFECT_NONE));
            assert!(!our_drag_running());
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_returns_zero_when_button_is_not_held() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            xtest_move(&conn, root, 20, 20);
            let files = vec![PathBuf::from("/tmp/not-held.txt")];
            assert_eq!(drag_out(0, 0, &files).unwrap(), DropEffect(DROPEFFECT_NONE));
            assert!(!our_drag_running());
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_descends_wm_frame_and_serves_gpui_style_selection_during_position() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();
            let xdnd_data = conn.intern_atom(false, b"XDND_DATA").unwrap().reply().unwrap().atom;

            // Outer WM frame has no XdndAware; inner client window declares XdndAware=5.
            let frame = create_mapped_window(&conn, root, 120, 120, 240, 240);
            let inner = create_mapped_window(&conn, frame, 20, 20, 200, 200);
            conn.change_property32(PropMode::REPLACE, inner, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            xtest_move(&conn, root, 30, 30);
            let mut btn = xtest_press(&conn, root);

            let files = vec![PathBuf::from("/tmp/framed/doc.pdf")];
            let expected_uris = crate::uris::uri_list(&files);
            let handle = std::thread::spawn(move || drag_out(0, 0, &files));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            // Move inside the nested client window (frame 120 + inner 20 + 60 = 200).
            xtest_move(&conn, root, 200, 200);

            let mut source_win: Window = 0;
            let mut got_selection = false;
            let mut got_drop = false;

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !got_drop {
                if let Some(ev) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    match ev {
                        Event::ClientMessage(cm) if cm.window == inner => {
                            let d = cm.data.as_data32();
                            if cm.type_ == atoms.XdndEnter {
                                source_win = d[0];
                            } else if cm.type_ == atoms.XdndPosition && !got_selection {
                                // GPUI calls convert_selection on XdndPosition before XdndDrop.
                                conn.convert_selection(inner, atoms.XdndSelection, atoms.TEXT_URI_LIST, xdnd_data, d[3])
                                    .unwrap()
                                    .check()
                                    .unwrap();
                                send_status(&conn, inner, source_win, true, atoms.XdndActionCopy, &atoms);
                            } else if cm.type_ == atoms.XdndDrop {
                                got_drop = true;
                                send_finished(&conn, inner, source_win, true, atoms.XdndActionCopy, &atoms);
                            }
                        }
                        Event::SelectionNotify(sn) if sn.requestor == inner => {
                            assert_eq!(sn.property, xdnd_data);
                            let reply = conn
                                .get_property(true, inner, xdnd_data, AtomEnum::ANY, 0, 65536)
                                .unwrap()
                                .reply()
                                .unwrap();
                            assert_eq!(String::from_utf8(reply.value).unwrap(), expected_uris);
                            got_selection = true;
                            xtest_release(&mut btn, root);
                        }
                        _ => {}
                    }
                }
            }
            assert!(got_selection, "GPUI-style target must receive selection during drag");
            assert!(got_drop, "nested client window must receive XdndDrop");
            assert_eq!(handle.join().unwrap().unwrap(), DropEffect(DROPEFFECT_COPY));
            let _ = conn.destroy_window(inner);
            let _ = conn.destroy_window(frame);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_escape_cancels_drag_and_sends_leave() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();
            let esc = *find_escape_keycodes(&conn).first().expect("Xvfb keymap must define Escape");

            let target = create_mapped_window(&conn, root, 180, 180, 200, 200);
            conn.change_property32(PropMode::REPLACE, target, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            xtest_move(&conn, root, 30, 30);
            let mut btn = xtest_press(&conn, root);

            let files = vec![PathBuf::from("/tmp/cancel-me.txt")];
            let handle = std::thread::spawn(move || drag_out(0, 0, &files));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 250, 250);

            let mut source_win: Window = 0;
            let mut got_leave = false;
            let mut got_drop = false;
            let mut pressed_esc = false;

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !got_leave {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        source_win = d[0];
                    } else if cm.type_ == atoms.XdndPosition && !pressed_esc {
                        send_status(&conn, target, source_win, true, atoms.XdndActionCopy, &atoms);
                        // Press Escape while button 1 is still down.
                        xtest::fake_input(&conn, KEY_PRESS_EVENT, esc, 0, 0, 0, 0, 0).unwrap();
                        conn.flush().unwrap();
                        pressed_esc = true;
                    } else if cm.type_ == atoms.XdndLeave {
                        got_leave = true;
                    } else if cm.type_ == atoms.XdndDrop {
                        got_drop = true;
                    }
                }
            }
            if pressed_esc {
                let _ = xtest::fake_input(&conn, KEY_RELEASE_EVENT, esc, 0, 0, 0, 0, 0);
                let _ = conn.flush();
            }
            xtest_release(&mut btn, root);

            assert!(got_leave, "Escape must send XdndLeave to current target");
            assert!(!got_drop, "cancelled drag must not send XdndDrop");
            assert_eq!(handle.join().unwrap().unwrap(), DropEffect(DROPEFFECT_NONE));
            let _ = conn.destroy_window(target);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_deferred_drag_waits_for_payload_on_drop_and_propagates_errors() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();
            let xdnd_data = conn.intern_atom(false, b"XDND_DATA").unwrap().reply().unwrap().atom;

            let target = create_mapped_window(&conn, root, 200, 200, 200, 200);
            conn.change_property32(PropMode::REPLACE, target, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            // 1. Success path: extraction finishes only after XdndDrop arrives.
            let (tx, rx) = mpsc::channel::<anyhow::Result<Vec<PathBuf>>>();
            let worker = std::thread::spawn(move || rx.recv().unwrap());

            xtest_move(&conn, root, 40, 40);
            let mut btn = xtest_press(&conn, root);
            let drag = std::thread::spawn(move || drag_out_deferred(0, 0, worker));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 260, 260);
            let mut source_win: Window = 0;
            let mut drop_ts = 0;
            let mut dropped = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !dropped {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        source_win = d[0];
                    } else if cm.type_ == atoms.XdndPosition {
                        send_status(&conn, target, source_win, true, atoms.XdndActionCopy, &atoms);
                        xtest_release(&mut btn, root);
                    } else if cm.type_ == atoms.XdndDrop {
                        drop_ts = d[2];
                        dropped = true;
                    }
                }
            }
            assert!(dropped, "deferred drag must start and drop before extraction finishes");

            let extracted = vec![PathBuf::from("/tmp/from-zip/item.txt")];
            let expected = crate::uris::uri_list(&extracted);
            conn.convert_selection(target, atoms.XdndSelection, atoms.TEXT_URI_LIST, xdnd_data, drop_ts)
                .unwrap()
                .check()
                .unwrap();
            tx.send(Ok(extracted)).unwrap();

            let mut got_data = false;
            let sel_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < sel_deadline {
                if let Some(Event::SelectionNotify(sn)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    assert_eq!(sn.property, xdnd_data);
                    let reply = conn.get_property(true, target, xdnd_data, AtomEnum::ANY, 0, 65536).unwrap().reply().unwrap();
                    assert_eq!(String::from_utf8(reply.value).unwrap(), expected);
                    got_data = true;
                    break;
                }
            }
            assert!(got_data);
            send_finished(&conn, target, source_win, true, atoms.XdndActionCopy, &atoms);
            assert_eq!(drag.join().unwrap().unwrap(), DropEffect(DROPEFFECT_COPY));

            // 2. Failure path: extraction error replies with property NONE and returns Err.
            let worker_err = std::thread::spawn(|| -> anyhow::Result<Vec<PathBuf>> {
                anyhow::bail!("archive read failed")
            });
            xtest_move(&conn, root, 40, 40);
            let mut btn2 = xtest_press(&conn, root);
            let drag2 = std::thread::spawn(move || drag_out_deferred(0, 0, worker_err));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 260, 260);
            let mut source_win2: Window = 0;
            let mut drop_ts2 = 0;
            let mut dropped2 = false;
            let deadline2 = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline2 && !dropped2 {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        source_win2 = d[0];
                    } else if cm.type_ == atoms.XdndPosition {
                        send_status(&conn, target, source_win2, true, atoms.XdndActionCopy, &atoms);
                        xtest_release(&mut btn2, root);
                    } else if cm.type_ == atoms.XdndDrop {
                        drop_ts2 = d[2];
                        dropped2 = true;
                    }
                }
            }
            assert!(dropped2);
            conn.convert_selection(target, atoms.XdndSelection, atoms.TEXT_URI_LIST, xdnd_data, drop_ts2)
                .unwrap()
                .check()
                .unwrap();
            let mut got_none = false;
            let sel_deadline2 = Instant::now() + Duration::from_secs(2);
            while Instant::now() < sel_deadline2 {
                if let Some(Event::SelectionNotify(sn)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    assert_eq!(sn.property, Atom::from(AtomEnum::NONE), "failed extraction must reply with NONE");
                    got_none = true;
                    break;
                }
            }
            assert!(got_none);
            send_finished(&conn, target, source_win2, false, 0, &atoms);
            let err = drag2.join().unwrap().unwrap_err();
            assert!(err.to_string().contains("archive read failed"), "unexpected error: {err:#}");
            let _ = conn.destroy_window(target);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_rejects_selection_requests_older_than_acquisition_and_accepts_current_time() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();
            let xdnd_data = conn.intern_atom(false, b"XDND_DATA").unwrap().reply().unwrap().atom;

            let target = create_mapped_window(&conn, root, 200, 200, 200, 200);
            conn.change_property32(PropMode::REPLACE, target, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            xtest_move(&conn, root, 30, 30);
            let mut btn = xtest_press(&conn, root);

            let files = vec![PathBuf::from("/tmp/time-check.txt")];
            let expected = crate::uris::uri_list(&files);
            let handle = std::thread::spawn(move || drag_out(0, 0, &files));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 250, 250);

            let mut source_win: Window = 0;
            let mut pos_ts: u32 = 0;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && pos_ts == 0 {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        source_win = d[0];
                    } else if cm.type_ == atoms.XdndPosition {
                        pos_ts = d[3];
                        send_status(&conn, target, source_win, true, atoms.XdndActionCopy, &atoms);
                    }
                }
            }
            assert_ne!(pos_ts, 0, "XdndPosition must carry non-zero server timestamp");

            // 1. Stale timestamp from an earlier drag (pos_ts - 1) must be refused with property = NONE.
            let mut stale_ts = pos_ts.wrapping_sub(1);
            if stale_ts == x11rb::CURRENT_TIME {
                stale_ts = u32::MAX;
            }
            conn.convert_selection(target, atoms.XdndSelection, atoms.TEXT_URI_LIST, xdnd_data, stale_ts)
                .unwrap()
                .check()
                .unwrap();
            let stale_notify = loop {
                match poll_event_timeout(&conn, Duration::from_secs(2)) {
                    Some(Event::SelectionNotify(sn)) => break sn,
                    Some(_) => {}
                    None => panic!("timed out waiting for stale SelectionNotify"),
                }
            };
            assert_eq!(stale_notify.property, Atom::from(AtomEnum::NONE), "older timestamp must be rejected");

            // 2. CurrentTime (0) must be accepted.
            conn.convert_selection(target, atoms.XdndSelection, atoms.TEXT_URI_LIST, xdnd_data, x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
            let cur_notify = loop {
                match poll_event_timeout(&conn, Duration::from_secs(2)) {
                    Some(Event::SelectionNotify(sn)) => break sn,
                    Some(_) => {}
                    None => panic!("timed out waiting for CurrentTime SelectionNotify"),
                }
            };
            assert_eq!(cur_notify.property, xdnd_data, "CurrentTime must be accepted");
            let reply = conn.get_property(true, target, xdnd_data, AtomEnum::ANY, 0, 65536).unwrap().reply().unwrap();
            assert_eq!(String::from_utf8(reply.value).unwrap(), expected);

            xtest_release(&mut btn, root);
            let drop_deadline = Instant::now() + Duration::from_secs(2);
            let mut got_drop = false;
            while Instant::now() < drop_deadline && !got_drop {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    if cm.type_ == atoms.XdndDrop {
                        got_drop = true;
                        send_finished(&conn, target, source_win, true, atoms.XdndActionCopy, &atoms);
                    }
                }
            }
            assert!(got_drop);
            assert_eq!(handle.join().unwrap().unwrap(), DropEffect(DROPEFFECT_COPY));
            let _ = conn.destroy_window(target);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_unanswered_latest_position_sends_leave_instead_of_dropping_on_stale_accept() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();

            let target = create_mapped_window(&conn, root, 200, 200, 200, 200);
            conn.change_property32(PropMode::REPLACE, target, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            // 1. Target accepts the first XdndPosition (requesting continuous updates via flag bit 1),
            //    then goes silent on the second XdndPosition: releasing must time out and send XdndLeave.
            xtest_move(&conn, root, 30, 30);
            let mut btn = xtest_press(&conn, root);
            let files = vec![PathBuf::from("/tmp/stale-accept.txt")];
            let files_clone = files.clone();
            let handle = std::thread::spawn(move || drag_out(0, 0, &files_clone));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 240, 240);

            let mut source_win: Window = 0;
            let mut positions = 0usize;
            let mut got_leave = false;
            let mut got_drop = false;

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !got_leave {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        source_win = d[0];
                    } else if cm.type_ == atoms.XdndPosition {
                        positions += 1;
                        if positions == 1 {
                            // flags = 3: bit 0 (accepted) | bit 1 (want continuous XdndPosition).
                            send_client_message(&conn, source_win, source_win, atoms.XdndStatus, [target, 3, 0, 0, atoms.XdndActionCopy]);
                            xtest_move(&conn, root, 310, 310);
                        } else if positions == 2 {
                            // Do not answer the second XdndPosition; release button immediately.
                            xtest_release(&mut btn, root);
                        }
                    } else if cm.type_ == atoms.XdndLeave {
                        got_leave = true;
                    } else if cm.type_ == atoms.XdndDrop {
                        got_drop = true;
                    }
                }
            }
            assert!(positions >= 2, "must send second XdndPosition after movement");
            assert!(got_leave, "unanswered XdndPosition must fall back to XdndLeave");
            assert!(!got_drop, "must never send XdndDrop using an earlier stale acceptance");
            assert_eq!(handle.join().unwrap().unwrap(), DropEffect(DROPEFFECT_NONE));

            // 2. When a delayed XdndStatus arrives after button release (within timeout), its decision wins.
            xtest_move(&conn, root, 30, 30);
            let mut btn2 = xtest_press(&conn, root);
            let handle2 = std::thread::spawn(move || drag_out(0, 0, &files));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 250, 250);
            let mut source_win2: Window = 0;
            let mut pos2 = 0usize;
            let mut got_drop2 = false;
            let deadline2 = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline2 && !got_drop2 {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        source_win2 = d[0];
                    } else if cm.type_ == atoms.XdndPosition {
                        pos2 += 1;
                        if pos2 == 1 {
                            xtest_release(&mut btn2, root);
                            std::thread::sleep(Duration::from_millis(40));
                            send_status(&conn, target, source_win2, true, atoms.XdndActionMove, &atoms);
                        }
                    } else if cm.type_ == atoms.XdndDrop {
                        got_drop2 = true;
                        send_finished(&conn, target, source_win2, true, atoms.XdndActionMove, &atoms);
                    }
                }
            }
            assert!(got_drop2, "delayed XdndStatus within timeout must still deliver XdndDrop");
            assert_eq!(handle2.join().unwrap().unwrap(), DropEffect(DROPEFFECT_MOVE));
            let _ = conn.destroy_window(target);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_button_release_processes_final_sample_across_windows_and_outside_targets() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();

            let win_a = create_mapped_window(&conn, root, 100, 100, 150, 150);
            let win_b = create_mapped_window(&conn, root, 320, 100, 150, 150);
            for w in [win_a, win_b] {
                conn.change_property32(PropMode::REPLACE, w, atoms.XdndAware, AtomEnum::ATOM, &[5])
                    .unwrap()
                    .check()
                    .unwrap();
            }

            // 1. Move into win_a, then jump to win_b and release in a single XTEST flush so the drag
            //    loop first sees win_b on the sample where BUTTON1 is already up.
            xtest_move(&conn, root, 30, 30);
            let mut btn = xtest_press(&conn, root);
            let files = vec![PathBuf::from("/tmp/final-sample.txt")];
            let files_clone = files.clone();
            let handle = std::thread::spawn(move || drag_out(0, 0, &files_clone));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 160, 160);

            let mut source_win: Window = 0;
            let mut a_got_leave = false;
            let mut a_got_drop = false;
            let mut b_got_enter = false;
            let mut b_got_pos_xy = 0u32;
            let mut b_got_drop = false;

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !b_got_drop {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.window == win_a {
                        if cm.type_ == atoms.XdndEnter {
                            source_win = d[0];
                        } else if cm.type_ == atoms.XdndPosition {
                            send_status(&conn, win_a, source_win, true, atoms.XdndActionCopy, &atoms);
                            // Flush pointer jump into win_b and button release together.
                            xtest::fake_input(&conn, MOTION_NOTIFY_EVENT, 0, 0, root, 390, 175, 0).unwrap();
                            xtest::fake_input(&conn, BUTTON_RELEASE_EVENT, 1, 0, 0, 0, 0, 0).unwrap();
                            conn.flush().unwrap();
                            btn.held = false;
                        } else if cm.type_ == atoms.XdndLeave {
                            a_got_leave = true;
                        } else if cm.type_ == atoms.XdndDrop {
                            a_got_drop = true;
                        }
                    } else if cm.window == win_b {
                        if cm.type_ == atoms.XdndEnter {
                            b_got_enter = true;
                            source_win = d[0];
                        } else if cm.type_ == atoms.XdndPosition {
                            b_got_pos_xy = d[2];
                            send_status(&conn, win_b, source_win, true, atoms.XdndActionCopy, &atoms);
                        } else if cm.type_ == atoms.XdndDrop {
                            b_got_drop = true;
                            send_finished(&conn, win_b, source_win, true, atoms.XdndActionCopy, &atoms);
                        }
                    }
                }
            }
            assert!(a_got_leave, "previous target must receive XdndLeave when release lands elsewhere");
            assert!(!a_got_drop, "previous target must not receive XdndDrop");
            assert!(b_got_enter, "new target under release point must receive XdndEnter");
            assert_eq!(b_got_pos_xy, pack_xy(390, 175), "new target must receive final coordinates");
            assert!(b_got_drop, "new target under release point must receive XdndDrop");
            assert_eq!(handle.join().unwrap().unwrap(), DropEffect(DROPEFFECT_COPY));

            // 2. Jumping out of win_a onto empty root and releasing together must send XdndLeave to win_a.
            xtest_move(&conn, root, 30, 30);
            let mut btn2 = xtest_press(&conn, root);
            let handle2 = std::thread::spawn(move || drag_out(0, 0, &files));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 160, 160);
            let mut source_win2: Window = 0;
            let mut a2_got_leave = false;
            let mut a2_got_drop = false;
            let deadline2 = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline2 && !a2_got_leave {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.window == win_a {
                        if cm.type_ == atoms.XdndEnter {
                            source_win2 = d[0];
                        } else if cm.type_ == atoms.XdndPosition {
                            send_status(&conn, win_a, source_win2, true, atoms.XdndActionCopy, &atoms);
                            xtest::fake_input(&conn, MOTION_NOTIFY_EVENT, 0, 0, root, 25, 25, 0).unwrap();
                            xtest::fake_input(&conn, BUTTON_RELEASE_EVENT, 1, 0, 0, 0, 0, 0).unwrap();
                            conn.flush().unwrap();
                            btn2.held = false;
                        } else if cm.type_ == atoms.XdndLeave {
                            a2_got_leave = true;
                        } else if cm.type_ == atoms.XdndDrop {
                            a2_got_drop = true;
                        }
                    }
                }
            }
            assert!(a2_got_leave, "leaving target on release sample must send XdndLeave");
            assert!(!a2_got_drop, "leaving target on release sample must not send XdndDrop");
            assert_eq!(handle2.join().unwrap().unwrap(), DropEffect(DROPEFFECT_NONE));

            let _ = conn.destroy_window(win_a);
            let _ = conn.destroy_window(win_b);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_drop_on_own_process_gpui_window_reenters_after_release_to_restore_active_drag() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();
            let xdnd_data = conn.intern_atom(false, b"XDND_DATA").unwrap().reply().unwrap().atom;

            // Nest `inner` inside `top_client` (which carries `_NET_WM_PID = std::process::id()`) inside
            // a WM `frame` so tree climbing is exercised alongside the GPUI state machine.
            let frame = create_mapped_window(&conn, root, 120, 120, 260, 260);
            let top_client = create_mapped_window(&conn, frame, 10, 10, 240, 240);
            let inner = create_mapped_window(&conn, top_client, 10, 10, 220, 220);
            conn.change_property32(PropMode::REPLACE, top_client, atoms._NET_WM_PID, AtomEnum::CARDINAL, &[std::process::id()])
                .unwrap()
                .check()
                .unwrap();
            conn.change_property32(PropMode::REPLACE, inner, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            xtest_move(&conn, root, 25, 25);
            let mut btn = xtest_press(&conn, root);

            let files = vec![PathBuf::from("/tmp/own-gpui/file.rs")];
            let expected_uris = crate::uris::uri_list(&files);
            let handle = std::thread::spawn(move || drag_out(0, 0, &files));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 220, 220);

            // Mirror GPUI's X11 client (`gpui-pre-linux/src/linux/x11/client.rs`):
            // - XdndLeave clears `retrieved` and `active_drag`
            // - XdndPosition converts `XdndSelection` only when `!retrieved`, then replies XdndStatus
            // - SelectionNotify reads `XDND_DATA`, sets `active_drag = true`, and marks `retrieved = true`
            // - Physical ButtonRelease clears `active_drag = false`
            // - XdndDrop only delivers `on_drop` if `active_drag` is true when it arrives
            let mut source_win: Window = 0;
            let mut drag_type: Atom = 0;
            let mut retrieved = false;
            let mut active_drag = false;
            let mut released_button = false;
            let mut sequence: Vec<&'static str> = Vec::new();

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !sequence.contains(&"Drop") {
                if let Some(ev) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    match ev {
                        Event::ClientMessage(cm) if cm.window == inner => {
                            let d = cm.data.as_data32();
                            if cm.type_ == atoms.XdndEnter {
                                source_win = d[0];
                                drag_type = d[2];
                                sequence.push("Enter");
                            } else if cm.type_ == atoms.XdndLeave {
                                retrieved = false;
                                active_drag = false;
                                sequence.push("Leave");
                            } else if cm.type_ == atoms.XdndPosition {
                                if !retrieved {
                                    conn.convert_selection(inner, atoms.XdndSelection, drag_type, xdnd_data, d[3])
                                        .unwrap()
                                        .check()
                                        .unwrap();
                                    sequence.push("Position+Convert");
                                } else {
                                    sequence.push("Position");
                                }
                                send_status(&conn, inner, source_win, true, atoms.XdndActionCopy, &atoms);
                            } else if cm.type_ == atoms.XdndDrop {
                                assert!(active_drag, "active_drag must be restored before XdndDrop arrives");
                                send_finished(&conn, inner, source_win, true, atoms.XdndActionCopy, &atoms);
                                retrieved = false;
                                sequence.push("Drop");
                            }
                        }
                        Event::SelectionNotify(sn) if sn.requestor == inner => {
                            assert_eq!(sn.property, xdnd_data);
                            let reply = conn
                                .get_property(false, inner, xdnd_data, AtomEnum::ANY, 0, 1024)
                                .unwrap()
                                .reply()
                                .unwrap();
                            assert_eq!(String::from_utf8(reply.value).unwrap(), expected_uris);
                            retrieved = true;
                            active_drag = true;
                            sequence.push("SelectionNotify");
                            if !released_button {
                                released_button = true;
                                xtest_release(&mut btn, root);
                                // Physical ButtonRelease on the source window clears GPUI's global `cx.active_drag`.
                                active_drag = false;
                                sequence.push("PhysicalMouseUp");
                            }
                        }
                        _ => {}
                    }
                }
            }

            assert_eq!(
                sequence,
                vec![
                    "Enter",
                    "Position+Convert",
                    "SelectionNotify",
                    "PhysicalMouseUp",
                    "Leave",
                    "Enter",
                    "Position+Convert",
                    "SelectionNotify",
                    "Drop",
                ]
            );
            assert_eq!(handle.join().unwrap().unwrap(), DropEffect(DROPEFFECT_COPY));

            let _ = conn.destroy_window(inner);
            let _ = conn.destroy_window(top_client);
            let _ = conn.destroy_window(frame);
        }

        struct KeyGuard<'a> {
            conn: &'a RustConnection,
            keycode: u8,
            held: bool,
        }

        impl<'a> KeyGuard<'a> {
            fn press(conn: &'a RustConnection, root: Window, keycode: u8) -> Self {
                xtest::fake_input(conn, KEY_PRESS_EVENT, keycode, 0, 0, 0, 0, 0).unwrap();
                conn.flush().unwrap();
                let _ = conn.query_pointer(root).unwrap().reply();
                Self { conn, keycode, held: true }
            }

            fn release(&mut self, root: Window) {
                if self.held {
                    xtest::fake_input(self.conn, KEY_RELEASE_EVENT, self.keycode, 0, 0, 0, 0, 0).unwrap();
                    self.conn.flush().unwrap();
                    let _ = self.conn.query_pointer(root).unwrap().reply();
                    self.held = false;
                }
            }
        }

        impl Drop for KeyGuard<'_> {
            fn drop(&mut self) {
                if self.held {
                    let _ = xtest::fake_input(self.conn, KEY_RELEASE_EVENT, self.keycode, 0, 0, 0, 0, 0);
                    let _ = self.conn.flush();
                }
            }
        }

        fn find_keycode_for_keysym(conn: &RustConnection, keysym: u32) -> Option<u8> {
            let min = conn.setup().min_keycode;
            let max = conn.setup().max_keycode;
            let count = max.saturating_sub(min).saturating_add(1);
            let reply = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
            let per = reply.keysyms_per_keycode as usize;
            if per == 0 {
                return None;
            }
            reply.keysyms.chunks(per).enumerate().find_map(|(idx, chunk)| {
                chunk.contains(&keysym).then(|| u8::try_from(usize::from(min) + idx).ok()).flatten()
            })
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_drop_keys_and_allowed_effects_cover_own_drags_copy_only_and_external_fallback() {
            const XK_SHIFT_L: u32 = 0xffe1;
            const XK_CONTROL_L: u32 = 0xffe3;
            const XK_ALT_L: u32 = 0xffe9;

            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();

            let shift_kc = find_keycode_for_keysym(&conn, XK_SHIFT_L).expect("Shift_L in Xvfb keymap");
            let ctrl_kc = find_keycode_for_keysym(&conn, XK_CONTROL_L).expect("Control_L in Xvfb keymap");
            let alt_kc = find_keycode_for_keysym(&conn, XK_ALT_L).expect("Alt_L in Xvfb keymap");

            // 1. No recent outgoing drag of ours: drop_keys() queries X11 directly for external drags.
            RECENT_DROP_STATE.store(0, Ordering::SeqCst);
            assert_eq!(drop_keys(), (false, false, false));
            let mut ctrl_guard = KeyGuard::press(&conn, root, ctrl_kc);
            let mut alt_guard = KeyGuard::press(&conn, root, alt_kc);
            assert_eq!(drop_keys(), (true, false, true));
            alt_guard.release(root);
            ctrl_guard.release(root);
            assert_eq!(drop_keys(), (false, false, false));

            // 2. Normal drag with Shift held at release keeps Shift in drop_keys() even after Shift is
            //    physically released before the UI thread processes the drop, and allows MOVE.
            let target = create_mapped_window(&conn, root, 200, 200, 200, 200);
            conn.change_property32(PropMode::REPLACE, target, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            xtest_move(&conn, root, 30, 30);
            let mut shift_guard = KeyGuard::press(&conn, root, shift_kc);
            let mut btn = xtest_press(&conn, root);
            let files = vec![PathBuf::from("/tmp/keys-shift.txt")];
            let files_clone = files.clone();
            let handle = std::thread::spawn(move || drag_out(0, 0, &files_clone));
            assert!(wait_until_drag_running(Duration::from_secs(2)));
            assert_eq!(crate::dnd_hint::allowed(), DROPEFFECT_ALL);

            xtest_move(&conn, root, 260, 260);
            let mut source_win: Window = 0;
            let mut got_drop = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !got_drop {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        source_win = d[0];
                    } else if cm.type_ == atoms.XdndPosition {
                        assert_eq!(d[4], atoms.XdndActionMove, "Shift must request XdndActionMove");
                        send_status(&conn, target, source_win, true, atoms.XdndActionMove, &atoms);
                        xtest_release(&mut btn, root);
                    } else if cm.type_ == atoms.XdndDrop {
                        got_drop = true;
                        send_finished(&conn, target, source_win, true, atoms.XdndActionMove, &atoms);
                    }
                }
            }
            assert!(got_drop);
            assert_eq!(handle.join().unwrap().unwrap(), DropEffect(DROPEFFECT_MOVE));
            shift_guard.release(root);
            assert_eq!(drop_keys(), (false, true, false), "saved release modifiers must outlive physical key release");
            assert_eq!(crate::dnd_hint::allowed(), DROPEFFECT_ALL);

            // 3. Copy-only drag forbids MOVE in dnd_hint::allowed() both during the drag and right after drop.
            xtest_move(&conn, root, 30, 30);
            let mut ctrl_guard2 = KeyGuard::press(&conn, root, ctrl_kc);
            let mut btn2 = xtest_press(&conn, root);
            let handle2 = std::thread::spawn(move || drag_out_copy_only(0, 0, &files));
            assert!(wait_until_drag_running(Duration::from_secs(2)));
            crate::dnd_hint::set(crate::dnd_hint::MOVE);
            assert_eq!(crate::dnd_hint::allowed(), DROPEFFECT_COPY_ONLY, "copy-only drag must omit MOVE while running");

            xtest_move(&conn, root, 260, 260);
            let mut source_win2: Window = 0;
            let mut got_drop2 = false;
            let deadline2 = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline2 && !got_drop2 {
                if let Some(Event::ClientMessage(cm)) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    let d = cm.data.as_data32();
                    if cm.type_ == atoms.XdndEnter {
                        source_win2 = d[0];
                    } else if cm.type_ == atoms.XdndPosition {
                        send_status(&conn, target, source_win2, true, atoms.XdndActionCopy, &atoms);
                        xtest_release(&mut btn2, root);
                    } else if cm.type_ == atoms.XdndDrop {
                        got_drop2 = true;
                        send_finished(&conn, target, source_win2, true, atoms.XdndActionCopy, &atoms);
                    }
                }
            }
            assert!(got_drop2);
            assert_eq!(handle2.join().unwrap().unwrap(), DropEffect(DROPEFFECT_COPY));
            ctrl_guard2.release(root);
            assert_eq!(drop_keys(), (true, false, false));
            assert_eq!(crate::dnd_hint::allowed(), DROPEFFECT_COPY_ONLY, "copy-only restriction must reach post-drop handler");

            RECENT_DROP_STATE.store(0, Ordering::SeqCst);
            let _ = conn.destroy_window(target);
        }

        #[test]
        #[ignore = "requires Xvfb display (xvfb-run -a cargo test -p rf-linux dnd -- --ignored --test-threads=1)"]
        fn xdnd_deferred_drag_queues_mid_drag_selection_without_freezing_and_rejects_on_cancel() {
            let (conn, screen_num) = connect_xvfb();
            let root = conn.setup().roots[screen_num].root;
            let atoms = XdndAtoms::new(&conn).unwrap().reply().unwrap();
            let xdnd_data = conn.intern_atom(false, b"XDND_DATA").unwrap().reply().unwrap().atom;
            let esc = *find_escape_keycodes(&conn).first().expect("Escape in Xvfb keymap");

            let target = create_mapped_window(&conn, root, 200, 200, 200, 200);
            conn.change_property32(PropMode::REPLACE, target, atoms.XdndAware, AtomEnum::ATOM, &[5])
                .unwrap()
                .check()
                .unwrap();

            // 1. GPUI-style target converts XdndSelection on XdndPosition while extraction is blocked:
            //    polling must keep sending subsequent XdndPosition updates and react to Escape at once,
            //    rejecting the queued SelectionRequest with property = NONE.
            let (tx1, rx1) = mpsc::channel::<anyhow::Result<Vec<PathBuf>>>();
            let worker1 = std::thread::spawn(move || rx1.recv().unwrap());

            xtest_move(&conn, root, 30, 30);
            let mut btn1 = xtest_press(&conn, root);
            let drag1 = std::thread::spawn(move || drag_out_deferred(0, 0, worker1));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 240, 240);

            let mut source_win: Window = 0;
            let mut pos_count = 0usize;
            let mut esc_guard: Option<KeyGuard<'_>> = None;
            let mut got_leave = false;
            let mut got_rejected_notify = false;
            let mut got_drop = false;

            let deadline1 = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline1 && !(got_leave && got_rejected_notify) {
                if let Some(ev) = poll_event_timeout(&conn, Duration::from_millis(50)) {
                    match ev {
                        Event::ClientMessage(cm) if cm.window == target => {
                            let d = cm.data.as_data32();
                            if cm.type_ == atoms.XdndEnter {
                                source_win = d[0];
                            } else if cm.type_ == atoms.XdndPosition {
                                pos_count += 1;
                                if pos_count == 1 {
                                    conn.convert_selection(target, atoms.XdndSelection, atoms.TEXT_URI_LIST, xdnd_data, d[3])
                                        .unwrap()
                                        .check()
                                        .unwrap();
                                    // flags = 3: accepted + want continuous XdndPosition updates.
                                    send_client_message(&conn, source_win, source_win, atoms.XdndStatus, [target, 3, 0, 0, atoms.XdndActionCopy]);
                                    // Move inside the target while extraction is still blocked: a frozen
                                    // polling loop would never deliver `pos_count == 2`.
                                    xtest_move(&conn, root, 320, 320);
                                } else if pos_count == 2 {
                                    send_client_message(&conn, source_win, source_win, atoms.XdndStatus, [target, 3, 0, 0, atoms.XdndActionCopy]);
                                    esc_guard = Some(KeyGuard::press(&conn, root, esc));
                                }
                            } else if cm.type_ == atoms.XdndLeave {
                                got_leave = true;
                            } else if cm.type_ == atoms.XdndDrop {
                                got_drop = true;
                            }
                        }
                        Event::SelectionNotify(sn) if sn.requestor == target => {
                            assert_eq!(sn.property, Atom::from(AtomEnum::NONE), "cancelled drag must reject queued request");
                            got_rejected_notify = true;
                        }
                        _ => {}
                    }
                }
            }
            if let Some(mut g) = esc_guard {
                g.release(root);
            }
            xtest_release(&mut btn1, root);

            assert!(pos_count >= 2, "polling must stay responsive while deferred extraction is pending");
            assert!(got_leave, "Escape must cancel immediately without waiting for extraction");
            assert!(got_rejected_notify, "queued SelectionRequest must be rejected on cancel");
            assert!(!got_drop);
            assert_eq!(drag1.join().unwrap().unwrap(), DropEffect(DROPEFFECT_NONE));
            let _ = tx1.send(Ok(vec![PathBuf::from("/tmp/unused.txt")]));

            // 2. When deferred extraction finishes while button 1 is still held, the queued request is
            //    answered mid-drag before button release.
            let (tx2, rx2) = mpsc::channel::<anyhow::Result<Vec<PathBuf>>>();
            let worker2 = std::thread::spawn(move || rx2.recv().unwrap());

            xtest_move(&conn, root, 30, 30);
            let mut btn2 = xtest_press(&conn, root);
            let drag2 = std::thread::spawn(move || drag_out_deferred(0, 0, worker2));
            assert!(wait_until_drag_running(Duration::from_secs(2)));

            xtest_move(&conn, root, 260, 260);
            let extracted = vec![PathBuf::from("/tmp/mid-drag/ready.txt")];
            let expected = crate::uris::uri_list(&extracted);

            let mut source_win2: Window = 0;
            let mut requested = false;
            let mut got_mid_drag_data = false;
            let mut got_drop2 = false;

            let deadline2 = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline2 && !got_drop2 {
                if let Some(ev) = poll_event_timeout(&conn, Duration::from_millis(40)) {
                    match ev {
                        Event::ClientMessage(cm) if cm.window == target => {
                            let d = cm.data.as_data32();
                            if cm.type_ == atoms.XdndEnter {
                                source_win2 = d[0];
                            } else if cm.type_ == atoms.XdndPosition && !requested {
                                requested = true;
                                conn.convert_selection(target, atoms.XdndSelection, atoms.TEXT_URI_LIST, xdnd_data, d[3])
                                    .unwrap()
                                    .check()
                                    .unwrap();
                                send_status(&conn, target, source_win2, true, atoms.XdndActionCopy, &atoms);
                                // Let one poll tick queue the request while worker2 is still blocked, then finish extraction.
                                std::thread::sleep(Duration::from_millis(25));
                                tx2.send(Ok(extracted.clone())).unwrap();
                            } else if cm.type_ == atoms.XdndDrop {
                                assert!(got_mid_drag_data, "queued request must be answered before button release/drop");
                                got_drop2 = true;
                                send_finished(&conn, target, source_win2, true, atoms.XdndActionCopy, &atoms);
                            }
                        }
                        Event::SelectionNotify(sn) if sn.requestor == target => {
                            assert_eq!(sn.property, xdnd_data);
                            let reply = conn.get_property(true, target, xdnd_data, AtomEnum::ANY, 0, 65536).unwrap().reply().unwrap();
                            assert_eq!(String::from_utf8(reply.value).unwrap(), expected);
                            assert!(btn2.held, "SelectionNotify must arrive while button 1 is still held");
                            got_mid_drag_data = true;
                            xtest_release(&mut btn2, root);
                        }
                        _ => {}
                    }
                }
            }
            assert!(got_mid_drag_data);
            assert!(got_drop2);
            assert_eq!(drag2.join().unwrap().unwrap(), DropEffect(DROPEFFECT_COPY));

            RECENT_DROP_STATE.store(0, Ordering::SeqCst);
            let _ = conn.destroy_window(target);
        }
    }
}
