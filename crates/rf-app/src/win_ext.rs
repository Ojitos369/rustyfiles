//! The Windows-only std extension traits (process creation flags, file open modes, file attributes).
//! On Windows they are the std ones; elsewhere they are no-ops with the same names, so the call sites
//! read the same on both systems (Linux port: the Windows attributes do not exist there).

#[cfg(windows)]
pub use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
#[cfg(windows)]
pub use std::os::windows::process::CommandExt;

#[cfg(not(windows))]
pub trait CommandExt {
    /// Windows creation flags (CREATE_NO_WINDOW and the like): nothing to set on Linux.
    fn creation_flags(&mut self, _flags: u32) -> &mut Self;
}

#[cfg(not(windows))]
impl CommandExt for std::process::Command {
    fn creation_flags(&mut self, _flags: u32) -> &mut Self {
        self
    }
}

#[cfg(not(windows))]
pub trait OpenOptionsExt {
    fn share_mode(&mut self, _val: u32) -> &mut Self;
    fn access_mode(&mut self, _val: u32) -> &mut Self;
    fn custom_flags(&mut self, _flags: u32) -> &mut Self;
}

#[cfg(not(windows))]
impl OpenOptionsExt for std::fs::OpenOptions {
    fn share_mode(&mut self, _val: u32) -> &mut Self {
        self
    }
    fn access_mode(&mut self, _val: u32) -> &mut Self {
        self
    }
    fn custom_flags(&mut self, _flags: u32) -> &mut Self {
        self
    }
}

/// The Windows attributes and times read as 0 (no such thing on Linux); the size is the real one.
#[cfg(not(windows))]
pub trait MetadataExt {
    fn file_attributes(&self) -> u32;
    fn creation_time(&self) -> u64;
    fn last_write_time(&self) -> u64;
    fn file_size(&self) -> u64;
}

#[cfg(not(windows))]
impl MetadataExt for std::fs::Metadata {
    fn file_attributes(&self) -> u32 {
        0
    }
    fn creation_time(&self) -> u64 {
        0
    }
    fn last_write_time(&self) -> u64 {
        0
    }
    fn file_size(&self) -> u64 {
        self.len()
    }
}

// ---- input and thread queries the drag, menu and key code makes (Windows: the real calls; elsewhere: nothing held) ----

/// The calling thread's id, for the drag loop that runs on it (0 off Windows).
#[cfg(windows)]
pub fn ui_thread_id() -> u32 {
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

#[cfg(not(windows))]
pub fn ui_thread_id() -> u32 {
    0
}

/// Lets go of GPUI's mouse capture so the Windows drag loop can take over (no-op off Windows).
#[cfg(windows)]
pub fn release_mouse_capture() {
    unsafe {
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
    }
}

#[cfg(not(windows))]
pub fn release_mouse_capture() {}

/// The cursor's position on screen, when the system can say.
#[cfg(windows)]
pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = windows::Win32::Foundation::POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) }.ok()?;
    Some((pt.x, pt.y))
}

#[cfg(not(windows))]
pub fn cursor_pos() -> Option<(i32, i32)> {
    None
}

/// Whether a virtual key (`VK_*` value) is down, as the message queue sees it (GetKeyState).
#[cfg(windows)]
pub fn key_down(vk: u16) -> bool {
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(i32::from(vk)) < 0 }
}

#[cfg(not(windows))]
pub fn key_down(_vk: u16) -> bool {
    false
}

/// Whether a virtual key is down right now, whatever window has the focus (GetAsyncKeyState).
#[cfg(windows)]
pub fn async_key_down(vk: u16) -> bool {
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(vk)) < 0 }
}

#[cfg(not(windows))]
pub fn async_key_down(_vk: u16) -> bool {
    false
}

// ---- window and box types the shell calls take (the Windows ones on Windows; plain numbers and the rf-linux box elsewhere) ----

#[cfg(windows)]
pub use windows::Win32::Foundation::RECT;
#[cfg(not(windows))]
pub use rf_win::preview_host::RECT;

/// A window handle as the system calls take it.
#[cfg(windows)]
pub type Hwnd = windows::Win32::Foundation::HWND;
#[cfg(not(windows))]
pub type Hwnd = isize;

/// The window handle `h` (a number, as the app keeps windows) in the form the system calls take.
#[cfg(windows)]
pub fn hwnd(h: isize) -> Hwnd {
    windows::Win32::Foundation::HWND(h as *mut _)
}

#[cfg(not(windows))]
pub fn hwnd(h: isize) -> Hwnd {
    h
}
