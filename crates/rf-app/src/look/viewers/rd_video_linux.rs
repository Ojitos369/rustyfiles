//! Linux stand-in for `rd_video.rs`. rustdecoder's popup window and its GPU decoder are Windows-only,
//! so the route is never on here: `enabled()` is false and `probe()` finds nothing, and video.rs
//! plays through the routes it has always had. The API keeps the Windows names so video.rs
//! compiles unchanged.

use std::path::Path;

/// The window's state and events, with the fields video.rs reads (the Windows types are in rustdecoder).
pub mod window {
    #[derive(Debug, Clone, Default)]
    pub struct WindowState {
        pub playing: bool,
        pub ended: bool,
        pub position: f64,
        pub duration: f64,
        pub video_size: (u32, u32),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WindowEvent {
        Click,
        DoubleClick,
        Wheel(i32),
        MouseMove,
        Leave,
        Closed,
    }
}

/// Always off on Linux.
pub fn enabled() -> bool {
    false
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    pub codec: &'static str,
}

pub fn probe(_path: &Path) -> Option<Probe> {
    None
}

pub struct Settings {
    pub volume: f32,
    pub muted: bool,
    pub looping: bool,
}

/// Never built: [`RdVideo::open`] always fails here, so video.rs falls back.
pub struct RdVideo;

impl RdVideo {
    pub fn open(_path: &Path, _owner: isize, _rect: [i32; 4], _s: &Settings) -> Result<RdVideo, String> {
        Err("rustdecoder is Windows-only".into())
    }
    pub fn state(&self) -> window::WindowState {
        window::WindowState::default()
    }
    pub fn toggle(&self) {}
    pub fn seek_fraction(&self, _f: f64) {}
    pub fn set_volume(&self, _v: f32) {}
    pub fn set_muted(&self, _m: bool) {}
    pub fn set_looping(&self, _l: bool) {}
    pub fn reposition(&self, _rect: [i32; 4]) {}
    pub fn take_events(&self) -> Vec<window::WindowEvent> {
        Vec::new()
    }
}
