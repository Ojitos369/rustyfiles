//! Floating in-window drag preview for Linux (icon, name, "+N" badge, and Copy/Move/Link cue).
//! On Windows, OLE `DoDragDrop` renders a native drag image; on Linux, XDND uses an unmapped
//! 1x1 `InputOnly` window, so `Workspace` mounts this non-interactive `DragPreview` entity
//! while `ExternalPaths` is dragged over the window. Rendering it as its own entity keeps
//! pointer movement from re-rendering the full `Workspace`.

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::history::display_name;

use crate::icons::Category;
use crate::t;
use crate::theme::{self, Palette};

const PREVIEW_OFFSET_X: f32 = 14.0;
const PREVIEW_OFFSET_Y: f32 = 18.0;
const PREVIEW_EST_W: f32 = 280.0;
const PREVIEW_EST_H: f32 = 38.0;
const PREVIEW_MARGIN: f32 = 8.0;
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DragEffect {
    Copy,
    Move,
    Link,
    None,
}

#[derive(Clone, Debug, PartialEq)]
struct DragPreviewData {
    pos: Point<Pixels>,
    /// Pointer + length of the `ExternalPaths` slice and its first path, for O(1) same-drag detection.
    paths_ptr: usize,
    count: usize,
    first_path: PathBuf,
    first_name: String,
    first_ext: Option<String>,
    effect: DragEffect,
    is_dir: bool,
}

pub(crate) struct DragPreview {
    data: Option<DragPreviewData>,
    last_hint_gen: u64,
    drag_seq: u64,
    watchdog: Option<Task<()>>,
}

impl DragPreview {
    pub(crate) fn new() -> Self {
        Self {
            data: None,
            last_hint_gen: gpui_windows::dnd_hint::generation(),
            drag_seq: 0,
            watchdog: None,
        }
    }

    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        self.watchdog = None;
        gpui_windows::dnd_hint::reset();
        self.last_hint_gen = gpui_windows::dnd_hint::generation();
        if self.data.take().is_some() {
            cx.notify();
        }
    }

    /// Updates the floating preview from a `DragMoveEvent<ExternalPaths>` in O(1) time without
    /// cloning the path list or blocking the UI thread on filesystem `stat()`.
    pub(crate) fn update_from_move(
        &mut self,
        pos: Point<Pixels>,
        modifiers: Modifiers,
        paths_ptr: usize,
        count: usize,
        first_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(first) = first_path else {
            self.clear(cx);
            return;
        };
        if count == 0 {
            self.clear(cx);
            return;
        }

        let (k_ctrl, k_shift, k_alt) = rf_win::dnd::drop_keys();
        let ctrl = modifiers.control || k_ctrl;
        let shift = modifiers.shift || k_shift;
        let alt = modifiers.alt || k_alt;

        let hint_gen = gpui_windows::dnd_hint::generation();
        let hint_bits = if hint_gen != self.last_hint_gen {
            self.last_hint_gen = hint_gen;
            gpui_windows::dnd_hint::get()
        } else {
            // No drop target reported a hint during this move (non-drop zone such as toolbar/titlebar).
            gpui_windows::dnd_hint::reset();
            gpui_windows::dnd_hint::NONE
        };
        let effect = resolve_effect(
            ctrl,
            shift,
            alt,
            gpui_windows::dnd_hint::allowed(),
            hint_bits,
        );

        let same_drag = self.data.as_ref().is_some_and(|d| {
            d.paths_ptr == paths_ptr && d.count == count && d.first_path == first
        });

        if same_drag {
            if let Some(ref mut d) = self.data {
                if d.pos == pos && d.effect == effect {
                    return;
                }
                d.pos = pos;
                d.effect = effect;
                cx.notify();
            }
            return;
        }

        self.drag_seq = self.drag_seq.wrapping_add(1);
        let seq = self.drag_seq;
        let first_name = display_name(&first);
        let first_ext = first
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_owned);
        let probe = first.clone();

        self.data = Some(DragPreviewData {
            pos,
            paths_ptr,
            count,
            first_path: first,
            first_name,
            first_ext,
            effect,
            is_dir: false,
        });
        cx.notify();

        // Resolve `is_dir()` once off the UI thread so slow mounts (NFS/SMB/FUSE/gvfs) never stall dragging.
        cx.spawn(async move |this, cx| {
            let is_dir = cx
                .background_executor()
                .spawn(async move { probe.is_dir() })
                .await;
            if is_dir {
                let _ = this.update(cx, |dp, cx| {
                    if dp.drag_seq == seq
                        && let Some(ref mut d) = dp.data
                        && !d.is_dir
                    {
                        d.is_dir = true;
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        // Watch for drag end (Escape / XdndLeave / Wayland Leave) even if the backend does not repaint the window.
        if self.watchdog.is_none() {
            self.watchdog = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(WATCHDOG_INTERVAL).await;
                    let still_active = this
                        .update(cx, |dp, cx| {
                            if !cx.has_active_drag() {
                                dp.clear(cx);
                                false
                            } else {
                                dp.data.is_some()
                            }
                        })
                        .unwrap_or(false);
                    if !still_active {
                        break;
                    }
                }
            }));
        }
    }
}

/// Resolves the visual drag effect from modifier keys, allowed XDND mask, and target hint bits.
pub(crate) fn resolve_effect(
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

/// Clamps the floating preview position so it stays inside the window viewport.
pub(crate) fn clamp_preview_pos(pos: Point<Pixels>, viewport: Size<Pixels>) -> Point<Pixels> {
    let vw = f32::from(viewport.width);
    let vh = f32::from(viewport.height);
    let raw_x = f32::from(pos.x) + PREVIEW_OFFSET_X;
    let raw_y = f32::from(pos.y) + PREVIEW_OFFSET_Y;
    let x = if vw > 0.0 {
        raw_x.clamp(PREVIEW_MARGIN, (vw - PREVIEW_EST_W - PREVIEW_MARGIN).max(PREVIEW_MARGIN))
    } else {
        raw_x.max(PREVIEW_MARGIN)
    };
    let y = if vh > 0.0 {
        raw_y.clamp(PREVIEW_MARGIN, (vh - PREVIEW_EST_H - PREVIEW_MARGIN).max(PREVIEW_MARGIN))
    } else {
        raw_y.max(PREVIEW_MARGIN)
    };
    point(px(x), px(y))
}

#[cfg(test)]
fn preview_label(paths: &[PathBuf]) -> String {
    paths.first().map(|p| display_name(p)).unwrap_or_default()
}

pub(crate) fn extra_count(count: usize) -> usize {
    count.saturating_sub(1)
}

fn category_for(ext: Option<&str>, is_dir: bool) -> Category {
    if is_dir {
        Category::Folder
    } else {
        ext.map(crate::icons::category_for_ext)
            .unwrap_or(Category::Other)
    }
}

impl Render for DragPreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !cx.has_active_drag() {
            if self.data.is_some() {
                self.data = None;
                self.watchdog = None;
                gpui_windows::dnd_hint::reset();
                self.last_hint_gen = gpui_windows::dnd_hint::generation();
            }
            return div().into_any_element();
        }
        let Some(ref state) = self.data else {
            return div().into_any_element();
        };

        let p = Palette::for_window(window);
        let pos = clamp_preview_pos(state.pos, window.viewport_size());
        let cat = category_for(state.first_ext.as_deref(), state.is_dir);
        let icon = crate::icons::icon_for(cat);
        let icon_color = theme::kind_color(cat, p.dark);
        let extra = extra_count(state.count);

        let accent_bg = p.accent.opacity(if p.dark { 0.16 } else { 0.10 });
        let accent_border = p.accent.opacity(if p.dark { 0.70 } else { 0.85 });
        let danger_bg = p.danger.opacity(if p.dark { 0.16 } else { 0.08 });
        let danger_border = p.danger.opacity(if p.dark { 0.70 } else { 0.85 });

        let (badge_icon, badge_text, badge_bg, badge_fg, border_color) = match state.effect {
            DragEffect::Copy => (L::Copy, t!("Kopyala"), accent_bg, p.accent, accent_border),
            DragEffect::Move => (L::ArrowRight, t!("Taşıma"), accent_bg, p.accent, accent_border),
            DragEffect::Link => (L::Link, t!("Bağlantı"), accent_bg, p.accent, accent_border),
            DragEffect::None => (L::CircleSlash, "", danger_bg, p.danger, danger_border),
        };

        div()
            .absolute()
            .left(pos.x)
            .top(pos.y)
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
                            .child(state.first_name.clone()),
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
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DragEffect, PREVIEW_EST_H, PREVIEW_EST_W, PREVIEW_MARGIN, clamp_preview_pos, extra_count,
        preview_label, resolve_effect,
    };
    use gpui_kit::{point, px, size};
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

        // Invalid target or non-drop zone hint always shows None.
        assert_eq!(resolve_effect(true, false, false, all, NONE), DragEffect::None);
        assert_eq!(resolve_effect(false, true, false, all, NONE), DragEffect::None);
        assert_eq!(resolve_effect(false, false, true, all, NONE), DragEffect::None);
    }

    #[test]
    fn preview_label_and_extra_count_format_single_and_multi_selection() {
        let one = vec![PathBuf::from("/tmp/readme.txt")];
        assert_eq!(preview_label(&one), "readme.txt");
        assert_eq!(extra_count(one.len()), 0);

        let many = vec![
            PathBuf::from("/tmp/photo.png"),
            PathBuf::from("/tmp/a.txt"),
            PathBuf::from("/tmp/b.txt"),
        ];
        assert_eq!(preview_label(&many), "photo.png");
        assert_eq!(extra_count(many.len()), 2);
        assert_eq!(extra_count(0), 0);
    }

    #[test]
    fn clamp_preview_pos_keeps_ghost_inside_viewport() {
        let vp = size(px(800.0), px(600.0));
        // Middle of window: preserves pointer offset.
        let mid = clamp_preview_pos(point(px(100.0), px(200.0)), vp);
        assert_eq!(mid, point(px(114.0), px(218.0)));

        // Near bottom-right corner: clamped to stay visible.
        let corner = clamp_preview_pos(point(px(795.0), px(595.0)), vp);
        assert_eq!(
            corner,
            point(
                px(800.0 - PREVIEW_EST_W - PREVIEW_MARGIN),
                px(600.0 - PREVIEW_EST_H - PREVIEW_MARGIN)
            )
        );

        // Negative coordinates: clamped to margin.
        let neg = clamp_preview_pos(point(px(-50.0), px(-50.0)), vp);
        assert_eq!(neg, point(px(PREVIEW_MARGIN), px(PREVIEW_MARGIN)));
    }
}
