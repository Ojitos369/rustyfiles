//! Linux stand-in for the dock (dock/mod.rs): the Windows taskbar replacement (island windows, taskbar band,
//! shell hooks) has no counterpart here. What the rest of the app reads stays real: the parts' names and rules
//! (`parts`, pure text and logic), and the value the settings file keeps for the dock's size. Everything that would
//! draw or start a dock does nothing, so the Linux build has no dock but compiles the settings pages that name it.

pub const ARG: &str = "--dock";

/// The dock's parts and their rules (real file, shared with Windows).
#[path = "dock/parts.rs"]
pub mod parts;

/// The size the dock was given, as the settings file keeps it (its behaviour is Windows-only).
pub mod size_pref {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    pub struct DockSizePref(pub u16);

    impl DockSizePref {
        /// "%100" or "100%", as the Windows dock's slider shows it (same rounding as dock/size_live.rs).
        pub fn percent_text(self, turkish: bool) -> String {
            let percent = (u32::from(self.0) + 5) / 10;
            if turkish { format!("%{percent}") } else { format!("{percent}%") }
        }
    }
}

pub mod parts_status {
    use gpui_kit::App;

    use super::parts::{Part, Why};

    /// Nothing to report: the Linux build has no taskbar to hold back.
    pub fn note(_part: Part, _why: Option<Why>) {}

    pub fn cached() -> Vec<(Part, Why)> {
        Vec::new()
    }

    pub fn poll(_cx: &mut App) {}
}

pub mod weather_card {
    use gpui_kit::AnyElement;

    pub fn cards<P, S>(_p: P, _s: S) -> Vec<AnyElement> {
        Vec::new()
    }
}

pub mod cc_card {
    pub fn card<P, S>(_p: P, _s: S, _live: bool) -> gpui_kit::Div {
        gpui_kit::div()
    }
}

pub mod status_card {
    pub fn card<P, S>(_p: P, _s: S, _live: bool) -> gpui_kit::Div {
        gpui_kit::div()
    }
}

pub mod look {
    /// The dock's palette (the Windows taskbar's colours); Linux has no dock to paint.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Palette;

    pub fn plain() -> bool {
        true
    }

    pub fn popup_no_glass() -> bool {
        true
    }

    pub fn follows_app_theme() -> bool {
        false
    }

    pub fn app_theme(_dark: bool) -> Palette {
        Palette
    }

    pub fn solid_bar_rgb(_p: &Palette) -> (u32, f32) {
        (0, 1.0)
    }
}

pub mod control {
    use crate::settings::Settings;

    pub const APP: &str = "rustyfiles-dock";

    pub fn start_early(_s: &Settings) -> bool {
        false
    }

    pub fn start_if_wanted(_s: &Settings) {}

    pub fn stop_for_update() {}

    pub fn stop_now() {}

    pub fn sync_process(_s: &Settings) {}

    pub fn is_running() -> bool {
        false
    }

    /// The settings the dock's own menu sends it: none on Linux.
    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    pub struct MenuSettings;

    impl MenuSettings {
        pub fn decode(_msg: &str) -> Option<Self> {
            None
        }

        pub fn of(_s: &Settings) -> Self {
            MenuSettings
        }

        /// Nothing to write back: the Linux build has no dock to take these settings.
        pub fn apply(self, _s: &mut Settings) {}
    }
}

pub mod actions {
    use std::path::Path;

    /// Starts this program with `args` (as the Windows dock does for its menu items): Linux has no dock to ask.
    pub fn run_rustyfiles(_args: Vec<String>) {}

    pub fn show_in_folder_args<P: AsRef<Path>>(target: P) -> Vec<String> {
        vec![target.as_ref().display().to_string()]
    }
}

/// The dock's slider and side card on the Dock settings page: empty on Linux (the dock is Windows-only).
pub mod size_slider {
    use gpui_kit::{AnyElement, App, IntoElement};

    pub fn control(_p: &crate::theme::Palette, _s: &crate::settings::Settings, _cx: &mut App) -> AnyElement {
        gpui_kit::div().into_any_element()
    }
}

pub mod side_card {
    use gpui_kit::{AnyElement, App, IntoElement};

    pub fn card(_p: &crate::theme::Palette, _s: &crate::settings::Settings, _cx: &mut App) -> AnyElement {
        gpui_kit::div().into_any_element()
    }
}

/// No dock on Linux: `shell::is_host_arg` is never true here, so nothing takes the dock's place or runs it.
pub fn acquire() -> Option<((), futures::channel::mpsc::UnboundedReceiver<String>)> {
    None
}

pub fn run(_messages: Option<futures::channel::mpsc::UnboundedReceiver<String>>, _cx: &mut gpui_kit::App) {}

pub fn restart_requested() -> bool {
    false
}
