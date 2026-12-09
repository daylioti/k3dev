//! Small building blocks shared by the views.

use gpui::{div, prelude::*, px, Div, ElementId, Rgba, SharedString, Stateful};

use super::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

/// A button. Attach `.on_click` only when enabled; a disabled button renders
/// dimmed and has no handler.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    enabled: bool,
) -> Stateful<Div> {
    let (bg, hover, fg, border): (Rgba, Rgba, Rgba, Rgba) = match kind {
        ButtonKind::Primary => (
            theme::accent(),
            theme::accent_hover(),
            gpui::rgb(0x0d1424),
            theme::accent(),
        ),
        ButtonKind::Secondary => (
            theme::surface(),
            theme::surface_hover(),
            theme::text(),
            theme::border(),
        ),
        ButtonKind::Danger => (
            theme::surface(),
            theme::surface_hover(),
            theme::red(),
            theme::border(),
        ),
        ButtonKind::Ghost => (
            gpui::transparent_black().into(),
            theme::surface_hover(),
            theme::text_muted(),
            gpui::transparent_black().into(),
        ),
    };

    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(28.))
        .px_3()
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_sm()
        .whitespace_nowrap()
        .child(label.into())
        .when(enabled, |b| b.cursor_pointer().hover(move |s| s.bg(hover)))
        .when(!enabled, |b| b.opacity(0.4))
}

/// A small colored dot.
pub fn dot(color: Rgba) -> Div {
    div().flex_none().size(px(8.)).rounded_full().bg(color)
}

/// Rounded pill with a label, e.g. the cluster status.
pub fn badge(label: impl Into<SharedString>, color: Rgba) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_0p5()
        .rounded_full()
        .border_1()
        .border_color(gpui::Hsla::from(color).opacity(0.5))
        .bg(gpui::Hsla::from(color).opacity(0.12))
        .text_xs()
        .text_color(color)
        .child(dot(color))
        .child(label.into())
}

/// Tab in a tab strip.
pub fn tab(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .text_sm()
        .cursor_pointer()
        .border_b_2()
        .when(active, |t| {
            t.border_color(theme::accent()).text_color(theme::text())
        })
        .when(!active, |t| {
            t.border_color(gpui::transparent_black())
                .text_color(theme::text_muted())
                .hover(|s| s.text_color(theme::text()))
        })
        .child(label.into())
}

/// Section heading in the sidebar and panels.
pub fn heading(label: impl Into<SharedString>) -> Div {
    div()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(label.into())
}

/// Centered placeholder for empty or unavailable views.
pub fn empty_state(title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap_1()
        .child(div().text_color(theme::text_muted()).child(title.into()))
        .child(
            div()
                .max_w(px(640.))
                .text_sm()
                .text_center()
                .text_color(theme::text_faint())
                .child(detail.into()),
        )
}
