//! The frame every panel shares: a header with its title and tools, then its body.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

/// A panel: `title` and `tools` in a header row, `body` filling the rest.
pub fn panel(
    title: impl Into<SharedString>,
    tools: impl IntoIterator<Item = AnyElement>,
    body: impl IntoElement,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme.background)
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.0))
                .h(px(30.0))
                .px(px(10.0))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.title_bar)
                .text_size(px(12.0))
                .child(
                    div()
                        .flex_1()
                        .text_color(theme.muted_foreground)
                        .child(title.into()),
                )
                .children(tools),
        )
        .child(div().flex_1().min_h_0().relative().child(body))
}

/// A centred, muted line for an empty panel.
pub fn empty_state(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(13.0))
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}
