//! Small pieces every form uses, so they look and behave the same.

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputState, Position},
};
use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, TestSupportExt as _, Window, div,
};

/// A field's error under it: the danger color and an icon, as the form
/// field draws its own, so errors never rest on color alone. `id` lets UI
/// tests find it.
pub fn field_error(
    id: impl Into<SharedString>,
    text: impl Into<SharedString>,
    cx: &App,
) -> AnyElement {
    h_flex()
        .id(id.into())
        .test_support()
        .min_w_0()
        .gap_1()
        .text_xs()
        .text_color(cx.theme().danger)
        .child(Icon::new(IconName::CircleX).xsmall())
        .child(div().min_w_0().child(text.into()))
        .into_any_element()
}

/// Put `text` in a path input and show its end, the folder the path names
/// (a long path otherwise shows only its drive and first folders). Moving
/// the cursor there also focuses the input, so this is for a path the user
/// just picked.
pub fn set_path(input: &Entity<InputState>, text: &str, window: &mut Window, cx: &mut App) {
    let end = Position::new(0, text.encode_utf16().count() as u32);
    input.update(cx, |i, cx| {
        i.set_value(text.to_owned(), window, cx);
        i.set_cursor_position(end, window, cx);
    });
}

/// One of a few views to choose from, as a flat button: the one shown has
/// the color of a selected row.
pub fn choice(
    id: impl Into<gpui_kit::ElementId>,
    label: impl Into<SharedString>,
    on: bool,
) -> Button {
    let button = Button::new(id).small().label(label).selected(on);
    if on { button.primary() } else { button.ghost() }
}

/// Whether a device is on the network now, as a dot.
pub fn online_dot(online: bool, cx: &App) -> impl IntoElement + use<> {
    let sem = crate::palette::semantic(cx);
    div()
        .flex_none()
        .size_2()
        .rounded_full()
        .bg(if online { sem.done } else { sem.idle })
}
