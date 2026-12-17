#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;
/// rustyfiles' access to the Wayland clipboard and drags (see `VENDORED.md`).
#[cfg(feature = "wayland")]
pub mod wayland_bridge;

pub use linux::{current_platform, linux_platform};
