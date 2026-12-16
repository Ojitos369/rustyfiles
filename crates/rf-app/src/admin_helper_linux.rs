//! Linux stand-in for admin_helper.rs. The administrator helper is a Windows service (`rf_elevate`): off Windows
//! there is none, so every switch stays off and every call answers "no helper". The callers then do what they do
//! on Windows when the helper is not set up (ask the system themselves, or refuse with the reason).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::{App, SharedString};

pub const OFFERED: bool = false;
pub static ON: AtomicBool = AtomicBool::new(false);
pub static WOULD_HELP: AtomicBool = AtomicBool::new(false);
pub static OUTDATED: AtomicBool = AtomicBool::new(false);

pub fn check_version() {}

pub fn refresh_state() {}

pub fn note() -> Option<SharedString> {
    None
}

pub fn busy() -> bool {
    false
}

pub fn fast_tree(_root: &Path, _cancel: &AtomicBool, _progress: &rf_win::diskusage::Progress) -> Option<rf_win::diskusage::DiskTree> {
    None
}

pub fn save_shortcut(_path: &Path, _d: &rf_win::shortcut::Details) -> Result<(), String> {
    Err("the administrator helper is Windows only".into())
}

/// How a delete of Public Desktop items through the helper ended (Linux: never through the helper).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedDelete {
    Done,
    /// The user said no in the helper's own question.
    Declined,
    /// The helper refused the items or left some.
    Failed,
    /// No helper to ask: the caller asks the system instead.
    Unavailable,
}

pub fn delete_shared(_paths: &[PathBuf]) -> SharedDelete {
    SharedDelete::Unavailable
}

/// Whether the demo hook is on (`RUSTYFILES_EJECT_FAKE=1`), as on Windows.
pub(crate) fn eject_fake() -> bool {
    std::env::var_os("RUSTYFILES_EJECT_FAKE").is_some()
}

pub fn usb_stop(_letter: char) -> Result<String, String> {
    Err("stopping a USB device needs the Windows administrator helper".into())
}

pub fn usb_resume(_device_id: &str) -> Result<(), String> {
    Err("resuming a USB device needs the Windows administrator helper".into())
}

pub fn toggle(_on: bool, _cx: &mut App) {}
