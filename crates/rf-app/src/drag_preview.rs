//! Floating in-window drag preview for Linux (icon, name, "+N" badge, and Copy/Move/Link cue).
//! On Windows, OLE `DoDragDrop` renders a native drag image; on Linux, XDND uses an unmapped
//! 1x1 `InputOnly` window, so `Workspace` draws this non-interactive preview while `ExternalPaths`
//! is dragged over the window.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::history::display_name;

use crate::icons::Category;
use crate::t;
use crate::theme::{self, Palette};

static LAST_EFFECT_HINT: AtomicU32 = AtomicU32::new(gpui_windows::dnd_hint::COPY);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragEffect {
    Copy,
    Move,
    Link,
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DragPreviewState {
    pub pos: Point<Pixels>,
    pub paths: Vec<PathBuf>,
    pub effect: DragEffect,
    pub is_dir: bool,
}

/// Records the latest drop-effect hint computed by a hovered drop target (`folder_view::show_drop_effect`).
pub(crate) fn set_effect_hint(bits: u32) {
    LAST_EFFECT_HINT.store(bits, Ordering::Relaxed);
}

pub(crate) fn current_effect_hint() -> u32 {
    LAST_EFFECT_HINT.load(Ordering::Relaxed)
}

/// Resolves the visual drag effect from modifier keys, allowed XDND mask, and target hint bits.
pub fn resolve_effect(
    ctrl: bool,
    shift: bool,
    alt: bool,
    allowed_mask: u32,
    hint_bits: u32,
) -> DragEffect {
    use gpui_windows::dnd_hint::{COPY, LINK, MOVE, NONE};
    if hint_bits == NONE {
        return DragEffect::None;
    }
    if (alt || (ctrl && shift)) && (allowed_mask & LINK != 0) {
        return DragEffect::Link;
    }
    if ctrl && !shift {
        return DragEffect::Copy;
    }
    if shift && !ctrl && (allowed_mask & MOVE != 0) {
        return DragEffect::Move;
    }
    if (hint_bits & MOVE != 0) && (allowed_mask & MOVE != 0) {
        return DragEffect::Move;
    }
    if hint_bits & LINK != 0 && (allowed_mask & LINK != 0) {
        return DragEffect::Link;
    }
    let _ = COPY;
    DragEffect::Copy
}

/// Updates `state` from a `DragMoveEvent<ExternalPaths>` without touching disk on every frame.
pub(crate) fn update_from_move(
    state: &mut Option<DragPreviewState>,
    pos: Point<Pixels>,
    paths: &[PathBuf],
) -> bool {
    if paths.is_empty() {
        return state.take().is_some();
    }
    let (ctrl, shift, alt) = rf_win::dnd::drop_keys();
    let effect = resolve_effect(
        ctrl,
        shift,
        alt,
        gpui_windows::dnd_hint::allowed(),
        current_effect_hint(),
    );
    let same_paths = state.as_ref().is_some_and(|s| s.paths == paths);
    let is_dir = if same_paths {
        state.as_ref().is_some_and(|s| s.is_dir)
    } else {
        paths[0].is_dir()
    };
    let next = DragPreviewState {
        pos,
        paths: if same_paths {
            state.as_ref().unwrap().paths.clone()
        } else {
            paths.to_vec()
        },
        effect,
        is_dir,
    };
    if state.as_ref() == Some(&next) {
        return false;
    }
    *state = Some(next);
    true
}

pub fn preview_label(paths: &[PathBuf]) -> String {
    paths.first().map(|p| display_name(p)).unwrap_or_default()
}

pub fn extra_count(paths: &[PathBuf]) -> usize {
    paths.len().saturating_sub(1)
}

fn category_for(path: &Path, is_dir: bool) -> Category {
    if is_dir {
        Category::Folder
    } else {
        path.extension()
            .and_then(|e| e.to_str())
            .map(crate::icons::category_for_ext)
            .unwrap_or(Category::Other)
    }
}

/// Renders the non-interactive floating drag preview near the pointer.
pub(crate) fn render(state: &DragPreviewState, p: &Palette) -> Option<AnyElement> {
    let first = state.paths.first()?;
    let cat = category_for(first, state.is_dir);
    let icon = crate::icons::icon_for(cat);
    let icon_color = theme::kind_color(cat, p.dark);
    let name = preview_label(&state.paths);
    let extra = extra_count(&state.paths);

    let (badge_icon, badge_text, badge_bg, badge_fg, border_color) = match state.effect {
        DragEffect::Copy => (
            L::Copy,
            t!("Kopyala"),
            p.accent.opacity(0.16),
            p.accent,
            p.accent.opacity(0.7),
        ),
        DragEffect::Move => (
            L::ArrowRight,
            t!("Taşıma"),
            p.accent.opacity(0.16),
            p.accent,
            p.accent.opacity(0.7),
        ),
        DragEffect::Link => (
            L::Link,
            t!("Bağlantı"),
            p.accent.opacity(0.16),
            p.accent,
            p.accent.opacity(0.7),
        ),
        DragEffect::None => (
            L::CircleSlash,
            "",
            p.danger.opacity(0.16),
            p.danger,
            p.danger.opacity(0.7),
        ),
    };

    Some(
        div()
            .absolute()
            .left(state.pos.x + px(14.))
            .top(state.pos.y + px(18.))
            .child(
                h_flex()
                    .gap_2()
                    .px_2p5()
                    .py_1p5()
                    .rounded(theme::RADIUS)
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(border_color)
                    .shadow_lg()
                    .items_center()
                    .child(Icon::new(icon).size(px(16.)).text_color(icon_color))
                    .child(
                        div()
                            .max_w(px(220.))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child(name),
                    )
                    .when(extra > 0, |d| {
                        d.child(
                            div()
                                .px_1p5()
                                .py(px(1.))
                                .rounded_full()
                                .bg(p.accent)
                                .text_color(p.accent_text)
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("+{extra}")),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_1()
                            .px_1p5()
                            .py(px(1.))
                            .rounded(theme::RADIUS_SM)
                            .bg(badge_bg)
                            .text_color(badge_fg)
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .items_center()
                            .child(Icon::new(badge_icon).size(px(10.)).text_color(badge_fg))
                            .when(!badge_text.is_empty(), |d| d.child(badge_text)),
                    ),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::{DragEffect, extra_count, preview_label, resolve_effect};
    use gpui_windows::dnd_hint::{COPY, LINK, MOVE, NONE};
    use std::path::PathBuf;

    #[test]
    fn modifier_keys_and_allowed_mask_control_drag_effect() {
        let all = COPY | MOVE | LINK;
        let copy_only = COPY | LINK;

        assert_eq!(resolve_effect(true, false, false, all, MOVE), DragEffect::Copy);
        assert_eq!(resolve_effect(false, true, false, all, COPY), DragEffect::Move);
        assert_eq!(resolve_effect(false, false, true, all, COPY), DragEffect::Link);
        assert_eq!(resolve_effect(true, true, false, all, COPY), DragEffect::Link);

        // Copy-only drag (e.g. from an archive) must not show Move even with Shift or Move hint.
        assert_eq!(resolve_effect(false, true, false, copy_only, MOVE), DragEffect::Copy);
        assert_eq!(resolve_effect(false, false, false, copy_only, MOVE), DragEffect::Copy);

        // Invalid target hint always shows None.
        assert_eq!(resolve_effect(true, false, false, all, NONE), DragEffect::None);
    }

    #[test]
    fn preview_label_and_extra_count_format_single_and_multi_selection() {
        let one = vec![PathBuf::from("/tmp/readme.txt")];
        assert_eq!(preview_label(&one), "readme.txt");
        assert_eq!(extra_count(&one), 0);

        let many = vec![
            PathBuf::from("/tmp/photo.png"),
            PathBuf::from("/tmp/a.txt"),
            PathBuf::from("/tmp/b.txt"),
        ];
        assert_eq!(preview_label(&many), "photo.png");
        assert_eq!(extra_count(&many), 2);
    }
}
