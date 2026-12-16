//! The clipboard's files (copy, cut, paste) on Linux.

use std::path::PathBuf;
use crate::fileops::Transfer;

pub enum Content {
    Png(Vec<u8>),
    Rgba { w: u32, h: u32, rgba: Vec<u8> },
    Text(String),
}

pub fn clear(_owner: isize) -> anyhow::Result<()> { Ok(()) }
pub fn sequence() -> u32 { 0 }
pub fn set_files(_owner: isize, _paths: &[PathBuf], _kind: Transfer) -> anyhow::Result<()> { Ok(()) }
pub fn has_files() -> bool { false }
pub fn can_paste() -> bool { false }
pub fn get_files(_owner: isize) -> anyhow::Result<Option<(Vec<PathBuf>, Transfer)>> { Ok(None) }
pub fn get_content(_owner: isize) -> anyhow::Result<Option<Content>> { Ok(None) }
pub fn set_image(_owner: isize, _w: u32, _h: u32, _rgba: &[u8], _png: &[u8]) -> anyhow::Result<()> { Ok(()) }
