//! Windows shell symbols. The parent control owns the Japanese accessible name.
use gpui::{Animation, AnimationExt, Div, div, prelude::*, px, rgb};

pub(super) const ADD: &str = "\u{e710}";
pub(super) const SEARCH: &str = "\u{e721}";
pub(super) const IMAGE: &str = "\u{eb9f}";
pub(super) const COMPARE: &str = "\u{e89a}";
pub(super) const FLOW: &str = "\u{ef90}";
pub(super) const VIEW: &str = "\u{e890}";
pub(super) const STOP: &str = "\u{e71a}";
pub(super) const COMPLETE: &str = "\u{e930}";
pub(super) const BLOCKED: &str = "\u{ece4}";
pub(super) const CANCEL: &str = "\u{e711}";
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

/// Opacity-only breathing for an active, fresh task state. GPUI skips frames and
/// renders the static initial value when the OS asks for reduced motion.
pub(super) fn animated_symbol(
    id: impl Into<gpui::ElementId>,
    glyph: &'static str,
    animate: bool,
    color: u32,
) -> gpui::AnyElement {
    let base = symbol(glyph).flex_none().text_color(rgb(color));
    if !animate {
        return base.into_any_element();
    }
    base.with_animation(
        id,
        Animation::new(std::time::Duration::from_millis(1200))
            .repeat_synced()
            .with_max_fps(12.0),
        |element, progress| {
            let wave = (std::f32::consts::TAU * progress).cos();
            element.opacity(0.775 + 0.225 * wave)
        },
    )
    .into_any_element()
}

pub(super) fn caption(glyph: &'static str, label: &'static str) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(symbol(glyph))
        .child(label)
}
