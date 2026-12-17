#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#[cfg(target_os = "linux")]
extern crate rf_linux as rf_win;

//! DirectLook: Hızlı Bakış, rustyfiles'tan ayrı süreç.

fn main() {
    rf_app::look::app::main();
}
