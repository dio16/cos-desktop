//! Windows shell symbols. The parent control owns the Japanese accessible name.
use gpui::{Div, div, prelude::*, px};

pub(super) const ADD: &str = "\u{e710}";
pub(super) const SEARCH: &str = "\u{e721}";
pub(super) const IMAGE: &str = "\u{eb9f}";
pub(super) const COMPARE: &str = "\u{e89a}";
pub(super) const FLOW: &str = "\u{ef90}";
pub(super) const VIEW: &str = "\u{e890}";
pub(super) const STOP: &str = "\u{e71a}";
pub(super) const COMPLETE: &str = "\u{e930}";
pub(super) const BLOCKED: &str = "\u{ece4}";
pub(super) const HISTORY: &str = "\u{e81c}";
pub(super) const GOAL: &str = "\u{e7c1}";
pub(super) const EVALUATE: &str = "\u{e9d9}";
pub(super) const EVIDENCE: &str = "\u{e8a5}";
pub(super) const REFINE: &str = "\u{e9e9}";
pub(super) const RESULT: &str = "\u{e735}";
pub(super) const REPEAT: &str = "\u{e895}";
pub(super) const TASK: &str = "\u{e8fd}";
pub(super) const CONNECTION: &str = "\u{e968}";
pub(super) const SETTINGS: &str = "\u{e713}";
pub(super) const FIT: &str = "\u{e9a6}";
pub(super) const ZOOM_IN: &str = "\u{e8a3}";
pub(super) const ZOOM_OUT: &str = "\u{e71f}";
pub(super) const FULLSCREEN: &str = "\u{e740}";
pub(super) const RETRY: &str = "\u{e72c}";
pub(super) const SELECTED: &str = "\u{e73e}";
pub(super) const KEYBOARD: &str = "\u{e765}";

pub(super) fn symbol(glyph: &'static str) -> Div {
    div()
        .flex_none()
        .font_family("Segoe MDL2 Assets")
        .text_size(px(20.))
        .line_height(px(24.))
        .child(glyph)
}

pub(super) fn caption(glyph: &'static str, label: &'static str) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(symbol(glyph))
        .child(label)
}
