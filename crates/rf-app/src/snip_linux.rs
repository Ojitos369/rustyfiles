//! Linux stand-in for snip/ (the screen snip: a Windows overlay). Off Windows it is never started.

pub fn is_arg(_arg: Option<&str>) -> bool {
    false
}

pub fn active(_cx: &mut gpui_kit::App) -> bool {
    false
}

pub fn run_standalone(_cx: &mut gpui_kit::App) {}

pub fn settings_cards<P, S>(_p: P, _s: S) -> Vec<gpui_kit::AnyElement> {
    Vec::new()
}
