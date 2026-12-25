//! Small pieces every form uses, so they look and behave the same.

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputState, Position},
};
use gpui_kit::{
    AnyElement, App, Entity, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, SharedString, Size, Styled as _, TestSupportExt as _, Window, WindowButton,
    WindowButtonLayout, WindowControls, div, px, size,
};

/// The room for what the window shows: without the shadow around it, which
/// is part of the window where gannet draws its own frame (Linux).
pub fn content_size(window: &Window) -> Size<Pixels> {
    let around = gpui_kit::component::window_paddings(window);
    let all = window.viewport_size();
    size(
        all.width - around.left - around.right,
        all.height - around.top - around.bottom,
    )
}

/// What the title bar keeps for its start edge and the window's own buttons:
/// only for those that are drawn, so nothing is left free beside them.
pub fn title_bar_kept(window: &Window, cx: &App) -> Pixels {
    if cfg!(target_os = "macos") {
        // The system draws them, over the start edge: the library keeps 80
        // there, and 0.75 rem more in full screen.
        let full_screen = if window.is_fullscreen() {
            window.rem_size() * 0.75
        } else {
            px(0.)
        };
        return px(86.) + full_screen;
    }
    // A desktop that draws the title bar itself has its buttons there.
    let drawn_here = !cfg!(target_os = "linux")
        || matches!(
            window.window_decorations(),
            gpui_kit::Decorations::Client { .. }
        );
    let buttons = if drawn_here {
        window_buttons(cx.button_layout(), window.window_controls())
    } else {
        0
    };
    px(18.) + gpui_kit::component::TITLE_BAR_HEIGHT * buttons as f32
}

/// How many buttons the title bar draws: Linux desktops say which they want
/// (`layout`) and which they can do (`supported`).
fn window_buttons(layout: Option<WindowButtonLayout>, supported: WindowControls) -> usize {
    let drawn = |button: &WindowButton| match button {
        WindowButton::Minimize => supported.minimize,
        WindowButton::Maximize => supported.maximize,
        WindowButton::Close => true,
    };
    let all = [
        WindowButton::Minimize,
        WindowButton::Maximize,
        WindowButton::Close,
    ];
    match layout {
        Some(l) => (l.left.iter().chain(&l.right).flatten())
            .filter(|b| drawn(b))
            .count(),
        None => all.iter().filter(|b| drawn(b)).count(),
    }
}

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
/// the color of a selected row (`selected` would give it that of a button
/// held down).
pub fn choice(
    id: impl Into<gpui_kit::ElementId>,
    label: impl Into<SharedString>,
    on: bool,
) -> Button {
    let button = Button::new(id).small().label(label);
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

/// A flat bar with `text` on it.
pub fn bar(share: f32, text: String, color: Hsla, cx: &App) -> gpui_kit::Div {
    let sem = crate::palette::semantic(cx);
    div()
        .relative()
        .w_full()
        .h(px(15.))
        .bg(sem.track)
        .border_1()
        .border_color(cx.theme().border)
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(gpui_kit::relative(share.clamp(0., 1.)))
                .bg(color),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .line_height(px(13.))
                .text_color(gpui_kit::white())
                .child(text),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_only_for_the_buttons_drawn() {
        let all = WindowControls::default();
        assert_eq!(window_buttons(None, all), 3);
        // A desktop set to show only Close.
        let only_close = WindowButtonLayout {
            left: [None; 3],
            right: [Some(WindowButton::Close), None, None],
        };
        assert_eq!(window_buttons(Some(only_close), all), 1);
        // One that can neither minimize nor maximize.
        let neither = WindowControls {
            minimize: false,
            maximize: false,
            ..all
        };
        assert_eq!(window_buttons(None, neither), 1);
        // Buttons on both sides.
        let both = WindowButtonLayout {
            left: [Some(WindowButton::Close), None, None],
            right: [
                Some(WindowButton::Minimize),
                Some(WindowButton::Maximize),
                None,
            ],
        };
        assert_eq!(window_buttons(Some(both), all), 3);
        assert_eq!(window_buttons(Some(both), neither), 1);
    }
}
