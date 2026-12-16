//! Dragging files out of the window on Linux.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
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

const POLL_INTERVAL: Duration = Duration::from_millis(8);
const EVENT_STEP: Duration = Duration::from_millis(4);
const DROP_STATUS_TIMEOUT: Duration = Duration::from_millis(250);
const FINISHED_TIMEOUT: Duration = Duration::from_secs(3);
const TIMESTAMP_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_TREE_DEPTH: usize = 64;
const XK_ESCAPE: u32 = 0xff1b;

/// Number of outgoing drags currently running (read cheaply on every UI frame).
static ACTIVE_DRAGS: AtomicUsize = AtomicUsize::new(0);

struct DragGuard;

impl DragGuard {
    fn enter() -> Self {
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
    let same_dev = sources.first().and_then(|s| std::fs::metadata(s).ok()).zip(std::fs::metadata(dest_dir).ok())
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

pub fn drag_out(_owner: isize, _ui_thread: u32, paths: &[PathBuf]) -> anyhow::Result<DropEffect> {
    if paths.is_empty() {
        return Ok(DropEffect(DROPEFFECT_NONE));
    }
    run_xdnd_drag(DragPayload::Ready(paths.to_vec()), false)
}

pub fn drag_out_copy_only(_owner: isize, _ui_thread: u32, paths: &[PathBuf]) -> anyhow::Result<DropEffect> {
    if paths.is_empty() {
        return Ok(DropEffect(DROPEFFECT_NONE));
    }
    run_xdnd_drag(DragPayload::Ready(paths.to_vec()), true)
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

enum DragPayload {
    Ready(Vec<PathBuf>),
    Deferred(Option<std::thread::JoinHandle<anyhow::Result<Vec<PathBuf>>>>),
    Failed(String),
}

impl DragPayload {
    /// Resolves deferred paths on demand. Returns `(result, blocked_on_join)` so callers can
    /// extend post-drop timeouts after waiting for slow archive extraction.
    fn resolve(&mut self) -> (Result<&[PathBuf], &str>, bool) {
        let mut waited = false;
        if let DragPayload::Deferred(slot) = self {
            waited = true;
            let next = match slot.take() {
                Some(handle) => match handle.join() {
                    Ok(Ok(paths)) => DragPayload::Ready(paths),
                    Ok(Err(e)) => {
                        log::warn!("drag: deferred payload failed: {e:#}");
                        DragPayload::Failed(format!("{e:#}"))
                    }
                    Err(_) => {
                        log::warn!("drag: deferred payload thread panicked");
                        DragPayload::Failed("drag extraction thread panicked".to_string())
                    }
                },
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
}

struct SourceWindow<'a> {
    conn: &'a RustConnection,
    id: Window,
}

impl Drop for SourceWindow<'_> {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.id);
        let _ = self.conn.flush();
    }
}

fn run_xdnd_drag(mut payload: DragPayload, copy_only: bool) -> anyhow::Result<DropEffect> {
    // ponytail: native Wayland wl_data_device drag-and-drop is not implemented yet; on Wayland or without X11 this stays a no-op.
    if is_wayland_session() {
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

    let _guard = DragGuard::enter();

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
    let mut cancelled = false;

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

        // Drain incoming XdndStatus and SelectionRequest events (GPUI converts XdndSelection on XdndPosition).
        let _ = drain_events(&conn, source.id, &atoms, selection_time, &mut current, &mut payload, None);

        if escape_down {
            cancelled = true;
            break;
        }
        if !ptr.mask.contains(KeyButMask::BUTTON1) {
            break;
        }

        let action = action_atom(
            choose_action(
                ptr.mask.contains(KeyButMask::SHIFT),
                ptr.mask.contains(KeyButMask::CONTROL),
                ptr.mask.contains(KeyButMask::MOD1),
                copy_only,
            ),
            &atoms,
        );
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
                st.awaiting_status = true;
                st.last_sent = Some((ptr.root_x, ptr.root_y, action));
                current = Some(st);
            }
        } else if let Some(st) = current.as_mut() {
            if st.should_send_position(ptr.root_x, ptr.root_y, action) {
                if !st.awaiting_status {
                    send_position(&conn, source.id, st.target, ptr.root_x, ptr.root_y, selection_time, action, &atoms);
                    st.awaiting_status = true;
                    st.last_sent = Some((ptr.root_x, ptr.root_y, action));
                    st.pending_position = None;
                } else {
                    st.pending_position = Some((ptr.root_x, ptr.root_y, action));
                }
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }

    if cancelled {
        if let Some(st) = current.take() {
            send_leave(&conn, source.id, st.target, &atoms);
        }
        return Ok(DropEffect(DROPEFFECT_NONE));
    }

    let Some(mut st) = current.take() else {
        return Ok(DropEffect(DROPEFFECT_NONE));
    };

    // Wait briefly for an in-flight XdndStatus before deciding whether to drop, so fast drags over
    // a target do not prematurely fall back to XdndLeave.
    let status_deadline = Instant::now() + DROP_STATUS_TIMEOUT;
    loop {
        let mut holder = Some(st);
        let _ = drain_events(&conn, source.id, &atoms, selection_time, &mut holder, &mut payload, None);
        st = holder.unwrap();

        if !st.awaiting_status {
            if let Some((px, py, pact)) = st.pending_position.take() {
                if st.should_send_position(px, py, pact) {
                    send_position(&conn, source.id, st.target, px, py, selection_time, pact, &atoms);
                    st.awaiting_status = true;
                    st.last_sent = Some((px, py, pact));
                }
            }
        }
        if !st.awaiting_status || Instant::now() >= status_deadline {
            break;
        }
        std::thread::sleep(EVENT_STEP);
    }

    if !st.accepted {
        send_leave(&conn, source.id, st.target, &atoms);
        if let Some(msg) = payload.failed_error() {
            anyhow::bail!("{msg}");
        }
        return Ok(DropEffect(DROPEFFECT_NONE));
    }

    // Drain once more so any SelectionRequest sent before XdndStatus is answered and flushed before XdndDrop.
    let mut holder = Some(st);
    let _ = drain_events(&conn, source.id, &atoms, selection_time, &mut holder, &mut payload, None);
    st = holder.unwrap();

    send_drop(&conn, source.id, st.target, selection_time, &atoms);

    let mut finished_effect: Option<DropEffect> = None;
    let mut finish_deadline = Instant::now() + FINISHED_TIMEOUT;
    let mut holder = Some(st);
    while finished_effect.is_none() && Instant::now() < finish_deadline {
        let waited_on_deferred = drain_events(
            &conn,
            source.id,
            &atoms,
            selection_time,
            &mut holder,
            &mut payload,
            Some(&mut finished_effect),
        );
        if waited_on_deferred {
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

/// Processes all queued X events on our drag connection. Returns `true` if any SelectionRequest
/// blocked on a deferred payload handle.
fn drain_events(
    conn: &RustConnection,
    source: Window,
    atoms: &XdndAtoms,
    selection_time: u32,
    current: &mut Option<TargetState>,
    payload: &mut DragPayload,
    mut finished_out: Option<&mut Option<DropEffect>>,
) -> bool {
    let mut waited_on_deferred = false;
    loop {
        let ev = match conn.poll_for_event() {
            Ok(Some(e)) => e,
            Ok(None) | Err(_) => break,
        };
        match ev {
            Event::SelectionRequest(req) => {
                if handle_selection_request(conn, &req, atoms, selection_time, payload) {
                    waited_on_deferred = true;
                }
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
                                st.awaiting_status = true;
                                st.last_sent = Some((px, py, pact));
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
    waited_on_deferred
}

fn handle_selection_request(
    conn: &RustConnection,
    req: &SelectionRequestEvent,
    atoms: &XdndAtoms,
    selection_time: u32,
    payload: &mut DragPayload,
) -> bool {
    let none = Atom::from(AtomEnum::NONE);
    if req.selection != atoms.XdndSelection {
        send_selection_notify(conn, req, none);
        return false;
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
        send_selection_notify(conn, req, if ok { dest_prop } else { none });
        return false;
    }
    if req.target == atoms.TIMESTAMP {
        let ok = conn
            .change_property32(PropMode::REPLACE, req.requestor, dest_prop, AtomEnum::INTEGER, &[selection_time])
            .ok()
            .and_then(|c| c.check().ok())
            .is_some();
        send_selection_notify(conn, req, if ok { dest_prop } else { none });
        return false;
    }

    let is_uri_list = req.target == atoms.TEXT_URI_LIST;
    let is_plain = req.target == atoms.UTF8_STRING
        || req.target == atoms.TEXT_PLAIN
        || req.target == atoms.TEXT_PLAIN_UTF8
        || req.target == Atom::from(AtomEnum::STRING);
    if !is_uri_list && !is_plain {
        send_selection_notify(conn, req, none);
        return false;
    }

    let (resolved, waited) = payload.resolve();
    let Ok(paths) = resolved else {
        send_selection_notify(conn, req, none);
        return waited;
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
    waited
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
}
