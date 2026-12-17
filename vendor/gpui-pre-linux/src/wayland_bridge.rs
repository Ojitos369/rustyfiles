//! rustyfiles' door into this Wayland client's `wl_data_device` (not part of upstream gpui-pre-linux).
//!
//! On Wayland only the client that owns a surface (and the serial of its last press or key) may start a drag or take the
//! clipboard, and the compositor tells only the focused client what the clipboard holds. That client is gpui's, on the
//! UI thread; rustyfiles' platform layer (rf-linux) runs its drags and clipboard reads on threads of its own. So the
//! requests go to the client's event loop through a channel, and what comes back (the drag's events, the clipboard's
//! types) is plain data any thread can use. The bytes of a drag are written by the caller, on its own thread, so a drag
//! whose files are still being extracted never blocks the window.
//!
//! Every call answers `None`/`false` while gpui is not running on Wayland (X11, XWayland, headless): the caller then
//! keeps its X11 or `wl-paste` way.

use std::os::fd::OwnedFd;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

use wayland_client::Connection;
use wayland_client::protocol::wl_data_offer::WlDataOffer;

/// `wl_data_device_manager.dnd_action` bits (the same values as the protocol's).
pub const ACTION_COPY: u32 = 1;
pub const ACTION_MOVE: u32 = 2;

/// What the compositor tells the data source of a drag started with [`start_drag`].
#[derive(Debug)]
pub enum SourceEvent {
    /// A target wants the drag's data in `mime_type`: write it to `fd` and close it.
    Send { mime_type: String, fd: OwnedFd },
    /// The action the target and the compositor settled on (an `ACTION_*` bit, or 0).
    Action(u32),
    /// The button was let go over a target that accepted.
    DropPerformed,
    /// The target is done with the data (the drop succeeded).
    Finished,
    /// The drag ended without a drop (Esc, let go over nothing, refused), or it could not start.
    Cancelled,
}

pub(crate) enum Request {
    StartDrag { mime_types: Vec<String>, actions: u32, events: mpsc::Sender<SourceEvent> },
    /// Empty `offers` clears the clipboard. `done` says whether the selection was set.
    SetSelection { offers: Vec<(String, Vec<u8>)>, done: mpsc::Sender<bool> },
}

struct Current {
    offer: WlDataOffer,
    mime_types: Vec<String>,
    connection: Connection,
}

static REQUESTS: Mutex<Option<calloop::channel::Sender<Request>>> = Mutex::new(None);
/// `None` until the client has a data device; then the clipboard's offer (`offer: None` inside when empty).
static SELECTION: Mutex<Option<Option<Current>>> = Mutex::new(None);
static HOOK: OnceLock<Box<dyn Fn(&[String]) + Send + Sync>> = OnceLock::new();

pub(crate) fn register(sender: calloop::channel::Sender<Request>) {
    *REQUESTS.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
    let mut sel = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    if sel.is_none() {
        *sel = Some(None);
    }
}

pub(crate) fn unregister() {
    *REQUESTS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *SELECTION.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Called on the event loop for every `wl_data_device.selection` (the types are complete by then).
pub(crate) fn selection_changed(offer: Option<(WlDataOffer, Vec<String>)>, connection: &Connection) {
    let types = offer.as_ref().map(|(_, t)| t.clone()).unwrap_or_default();
    *SELECTION.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(offer.map(|(offer, mime_types)| Current { offer, mime_types, connection: connection.clone() }));
    if let Some(hook) = HOOK.get() {
        hook(&types);
    }
}

fn send(request: Request) -> bool {
    REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|tx| tx.send(request).is_ok())
}

/// Whether gpui runs on Wayland with a data device (the calls below can work).
pub fn available() -> bool {
    REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// Called (on the UI thread, inside the event loop: keep it short and never call back into gpui) with the clipboard's
/// types each time another program or we take the clipboard. Only the first hook set counts.
pub fn on_selection_change(hook: impl Fn(&[String]) + Send + Sync + 'static) {
    let _ = HOOK.set(Box::new(hook));
}

/// The clipboard's types; `None` while the bridge is not available, an empty list for an empty clipboard.
pub fn selection_mime_types() -> Option<Vec<String>> {
    let sel = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    sel.as_ref().map(|cur| cur.as_ref().map(|c| c.mime_types.clone()).unwrap_or_default())
}

/// Asks the clipboard's owner for `mime_type`; the answer is read from the returned pipe until it closes. Never call
/// it on the UI thread: when the owner is this program, the answer is written by the UI thread's event loop.
pub fn receive_selection(mime_type: &str) -> Option<OwnedFd> {
    let (offer, connection) = {
        let sel = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
        let cur = sel.as_ref()?.as_ref()?;
        if !cur.mime_types.iter().any(|t| t == mime_type) {
            return None;
        }
        (cur.offer.clone(), cur.connection.clone())
    };
    let (read, write) = std::io::pipe().ok()?;
    let write = OwnedFd::from(write);
    use std::os::fd::AsFd;
    offer.receive(mime_type.to_string(), write.as_fd());
    drop(write);
    connection.flush().ok()?;
    Some(OwnedFd::from(read))
}

/// Puts `offers` (type, bytes) on the clipboard, or clears it when empty. Waits at most `limit` for the event loop;
/// false when the bridge is not available or the compositor took no serial (no press or key yet).
pub fn set_selection(offers: Vec<(String, Vec<u8>)>, limit: Duration) -> bool {
    let (done, answer) = mpsc::channel();
    send(Request::SetSelection { offers, done }) && answer.recv_timeout(limit).unwrap_or(false)
}

/// Starts a drag from the window under the pointer, while the left button that began it is still down, offering
/// `mime_types` with the `ACTION_*` bits in `actions`. The events arrive on the returned receiver until `Finished` or
/// `Cancelled`; `None` when the bridge is not available.
pub fn start_drag(mime_types: Vec<String>, actions: u32) -> Option<mpsc::Receiver<SourceEvent>> {
    let (events, rx) = mpsc::channel();
    send(Request::StartDrag { mime_types, actions, events }).then_some(rx)
}
