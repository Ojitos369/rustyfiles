//! Dragging files out of the window on Linux.

use std::path::{Path, PathBuf};
use crate::fileops::Transfer;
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
pub fn drag_out_deferred(_owner: isize, _ui_thread: u32, _ready: std::thread::JoinHandle<anyhow::Result<Vec<PathBuf>>>) -> anyhow::Result<DropEffect> {
    anyhow::bail!("drag out is Windows only for now")
}
pub fn drag_asked() {}
pub fn our_drag_running() -> bool { false }
pub fn drag_out(_owner: isize, _ui_thread: u32, _paths: &[PathBuf]) -> anyhow::Result<DropEffect> { Ok(DropEffect(0)) }
pub fn drag_out_copy_only(_owner: isize, _ui_thread: u32, _paths: &[PathBuf]) -> anyhow::Result<DropEffect> { Ok(DropEffect(0)) }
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
