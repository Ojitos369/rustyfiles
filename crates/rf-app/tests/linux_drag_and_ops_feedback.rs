#![cfg(not(windows))]

use rf_app::{
    DragEffect, LINUX_TOAST_MS, OpPhase, extra_count, preview_label, resolve_effect,
    should_show_linux_toast,
};
use std::path::PathBuf;

const NONE: u32 = 0;
const COPY: u32 = 1;
const MOVE: u32 = 2;
const LINK: u32 = 4;

#[test]
fn drag_preview_resolves_modifiers_copy_only_and_invalid_targets() {
    let all = COPY | MOVE | LINK;
    let copy_only = COPY | LINK;

    assert_eq!(resolve_effect(true, false, false, all, MOVE), DragEffect::Copy);
    assert_eq!(resolve_effect(false, true, false, all, COPY), DragEffect::Move);
    assert_eq!(resolve_effect(false, false, true, all, COPY), DragEffect::Link);
    assert_eq!(resolve_effect(true, true, false, all, COPY), DragEffect::Link);

    // Copy-only drags (e.g. archive/FTP) must never show Move.
    assert_eq!(resolve_effect(false, true, false, copy_only, MOVE), DragEffect::Copy);
    assert_eq!(resolve_effect(false, false, false, copy_only, MOVE), DragEffect::Copy);

    // Invalid target hint always shows None.
    assert_eq!(resolve_effect(true, false, false, all, NONE), DragEffect::None);
}

#[test]
fn drag_preview_formats_name_and_extra_count() {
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

#[test]
fn linux_op_toast_shows_fast_and_completed_ops_without_duplicating_card_or_strip() {
    assert!(should_show_linux_toast(&OpPhase::Running, false, None, true, false, false, true));
    assert!(!should_show_linux_toast(&OpPhase::Running, false, None, true, true, false, true));
    assert!(should_show_linux_toast(&OpPhase::Done, false, Some(200), true, false, false, true));
    assert!(!should_show_linux_toast(&OpPhase::Done, false, Some(LINUX_TOAST_MS), true, false, false, true));
    assert!(!should_show_linux_toast(&OpPhase::Done, false, Some(200), false, true, true, false));
    assert!(should_show_linux_toast(&OpPhase::Failed("err".into()), false, Some(60_000), false, false, false, true));
    assert!(!should_show_linux_toast(&OpPhase::Failed("err".into()), true, Some(100), false, false, false, true));
}
