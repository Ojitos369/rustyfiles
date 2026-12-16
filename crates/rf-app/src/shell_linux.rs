//! Linux stand-in for shell/ (the Windows Explorer replacement: desktop cover, switcher, shell host, exit log).
//! None of that exists off Windows. The names the rest of the app calls stay, and do nothing: nothing is covered,
//! nothing is switched, no host runs.

pub fn is_host_arg(_arg: Option<&str>) -> bool {
    false
}

pub fn note_host_start(_args: &[String]) {}

pub mod timing {
    pub fn mark(_what: &str) {}
}

pub mod exits {
    /// Why a shell host ended (the names the Windows log uses; nothing ends a host here).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Exit {
        AnotherHost,
    }

    pub fn log_exit(_exit: Exit, _detail: &str) {}

    pub fn after_run() {}

    pub fn on_panic(_info: &std::panic::PanicHookInfo<'_>) {}
}

pub mod probe {
    pub const ARG: &str = "--shell-probe";

    pub fn run() -> i32 {
        0
    }
}

pub mod cover {
    /// The windows of the desktop cover: none on Linux.
    pub fn window_ids(_cx: &mut gpui_kit::App) -> Vec<gpui_kit::WindowId> {
        Vec::new()
    }

    pub fn recover_explorer_icons() {}
}

pub mod keylayer {
    pub fn watch_main(_cx: &mut gpui_kit::App) {}
}

pub mod lost_guard {
    pub fn restart_if_lost() {}
}

pub mod switcher {
    pub const ARG: &str = "--switcher-preview";

    /// The window switcher (Windows only): there is none here, so the preview cannot open.
    pub fn open_preview(_cx: &mut gpui_kit::App) -> bool {
        false
    }
}

pub mod desktop {
    pub fn window_open(_cx: &mut gpui_kit::App) -> bool {
        false
    }

    pub fn open_preview<A>(_args: A, _cx: &mut gpui_kit::App) {}

    pub mod args {
        pub const ARG: &str = "--desktop-preview";
        pub const ENV_DIR: &str = "RUSTYFILES_DESKTOP_DIR";

        #[derive(Debug, Clone, Default)]
        pub struct PreviewArgs;

        pub fn parse(_args: &[String], _dir: Option<&str>) -> PreviewArgs {
            PreviewArgs
        }
    }

    pub mod open {
        pub fn mark(_what: &str) {}
    }

    pub mod typeahead {
        /// The type-to-select state of the desktop's icons (Windows only).
        #[derive(Debug, Clone, Default)]
        pub struct TypeSelect;

        impl TypeSelect {
            /// Never matches on Linux: there are no desktop icons to select.
            pub fn key<I, N>(&mut self, _ch: &str, _now: N, _items: &[(I, String)], _cursor: Option<&I>) -> Option<I> {
                None
            }
        }
    }

    pub mod choices {
        /// Which parts of the desktop the settings turn on (the desktop is Windows only, so there is only the default).
        #[derive(Debug, Clone, Default, PartialEq, Eq)]
        pub struct Choices;

        impl Choices {
            pub fn is_default(&self) -> bool {
                true
            }
        }

        pub fn from_settings(_s: &crate::settings::Settings) -> Choices {
            Choices
        }
    }
}
