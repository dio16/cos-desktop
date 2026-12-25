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

/// Draws a partial progress ring at `progress` revolutions without allocating a
/// texture or moving layout.
fn spinner_ring(progress: f32, color: u32) -> gpui::Canvas<()> {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            let cx = f32::from(center.x);
            let cy = f32::from(center.y);
            let radius = f32::from(px(7.5));
            let start = progress * std::f32::consts::TAU;
            let sweep = std::f32::consts::PI * 1.3;
            let segments = 20;
            let mut builder = gpui::PathBuilder::stroke(px(2.25));
            for index in 0..=segments {
                let ratio = index as f32 / segments as f32;
                let angle = start + sweep * ratio;
                let point =
                    gpui::point(px(cx + radius * angle.cos()), px(cy + radius * angle.sin()));
                if index == 0 {
                    builder.move_to(point);
                } else {
                    builder.line_to(point);
                }
            }
            if let Ok(path) = builder.build() {
                window.paint_path(path, rgb(color));
            }
        },
    )
}

/// Rotates a progress ring while a fresh task state is `Active`. When motion is
/// held (stale, disconnected, pending switch), renders the static `glyph` instead.
/// GPUI's reduced-motion branch draws one static ring and schedules no frames.
pub(super) fn animated_symbol(
    id: impl Into<gpui::ElementId>,
    glyph: &'static str,
    animate: bool,
    color: u32,
) -> gpui::AnyElement {
    if !animate {
        return symbol(glyph)
            .flex_none()
            .text_color(rgb(color))
            .into_any_element();
    }
    div()
        .flex_none()
        .w(px(20.))
        .h(px(24.))
        .flex()
        .items_center()
        .justify_center()
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(1000))
                .repeat_synced()
                .with_max_fps(30.0),
            move |element, progress| element.child(spinner_ring(progress, color)),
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
