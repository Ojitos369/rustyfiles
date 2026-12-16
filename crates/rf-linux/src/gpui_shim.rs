//! Stand-in for `gpui_windows` (the Windows GPU/CPU hybrid renderer and its drag hints) on Linux.
//! rf-app reaches it through `extern crate rf_linux as gpui_windows;`, so these paths keep their names.
//! Linux has no hybrid renderer; `dnd_hint::allowed()` forwards the active or just-dropped XDND source mask.

use std::sync::atomic::AtomicBool;

pub static KEEP_ACTIVE_LOOK: AtomicBool = AtomicBool::new(false);
pub static SMOOTH_SCROLL: AtomicBool = AtomicBool::new(false);

/// Accepted and dropped: the Windows frame colour is set by the window manager here.
/// `None` means the caller has no preference (the same shape as the Windows call).
pub fn set_frame_dark(_dark: Option<bool>) {}

pub mod dnd_hint {
    use std::sync::atomic::{AtomicU32, Ordering};

    pub const NONE: u32 = 0;
    pub const COPY: u32 = 1;
    pub const MOVE: u32 = 2;
    pub const LINK: u32 = 4;

    static HINT: AtomicU32 = AtomicU32::new(COPY);

    pub fn set(bits: u32) {
        HINT.store(bits, Ordering::Relaxed);
    }

    pub fn allowed() -> u32 {
        crate::dnd::allowed_effects()
    }

    /// No right button is tracked on Linux, so a drag never asks for the menu.
    pub fn right_button() -> bool {
        false
    }

    pub fn set_virtual_reader<F>(_read: F) {}

    pub fn set_drop_keeper<F>(_keep: F) {}
}

pub mod hybrid {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum RendererMode {
        #[default]
        Auto,
        Gpu,
        Cpu,
    }

    static MODE: std::sync::Mutex<RendererMode> = std::sync::Mutex::new(RendererMode::Auto);
    static SWITCHES: AtomicU64 = AtomicU64::new(0);
    static FAST_START: AtomicBool = AtomicBool::new(false);

    pub fn mode() -> RendererMode {
        *MODE.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_mode(m: RendererMode) {
        *MODE.lock().unwrap_or_else(|e| e.into_inner()) = m;
        SWITCHES.fetch_add(1, Ordering::Relaxed);
    }

    pub fn switch_count() -> u64 {
        SWITCHES.load(Ordering::Relaxed)
    }

    pub fn set_fast_start(on: bool) {
        FAST_START.store(on, Ordering::Relaxed);
    }

    /// No GPU device timing exists on Linux (the video helper treats None as "not measured").
    pub fn gpu_device_ms() -> Option<u32> {
        None
    }

    /// What the settings page shows while the renderer runs; nothing is measured on Linux.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct Load {
        pub gpu_percent: Option<f32>,
        pub cpu_percent: Option<f32>,
        pub last_frame_ms: f32,
    }

    pub fn load_snapshot() -> Load {
        Load::default()
    }

    pub fn current_backend_label() -> &'static str {
        "CPU"
    }
}
