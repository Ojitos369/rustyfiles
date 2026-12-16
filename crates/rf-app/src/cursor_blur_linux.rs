//! Linux stand-in for cursor_blur.rs (the Windows cursor blur helper). Off Windows there is no blur to draw.

use std::sync::atomic::AtomicBool;

pub static MAIN_OWNER: AtomicBool = AtomicBool::new(false);

pub fn is_arg(_arg: Option<&str>) -> bool {
    false
}

pub fn run() -> i32 {
    1
}

pub fn sync(_s: &crate::settings::Settings) {}
