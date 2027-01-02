//! Shared look: icons, buttons, window frame.

use anyhow::Result;
use gpui::{prelude::*, *};
use image::RgbaImage;
use std::borrow::Cow;
use std::sync::Arc;

/// A window can fail to open, for example when a game has taken all the graphics memory.
/// Without this the program would stay around with nothing to see.
pub fn exit_if_failed<V: 'static>(opened: Task<Result<WindowHandle<V>>>, cx: &mut App) {
    cx.spawn(async move |_| {
        if let Err(error) = opened.await {
            crate::emit_failed(&error);
            std::process::exit(1)
        }
    })
    .detach();
}

pub const PANEL: u32 = 0x36363a;
pub const RAISED: u32 = 0x4a4a4f;
pub const ACCENT: u32 = 0x3584e4;
pub const DANGER: u32 = 0xe01b24;
pub const TEXT: u32 = 0xffffff;
pub const COLORS: [u32; 9] = [
    0xe01b24, 0xff7800, 0xf6d32d,
    0x33d17a, 0x00c6a7, 0x3584e4,
    0x9141ac, 0x000000, 0xffffff,
];

/// 16x16 line icons.
const ICONS: &[(&str, &str)] = &[
    ("area", "<path d='M2 5V2h3M11 2h3v3M14 11v3h-3M5 14H2v-3M7 2h2M7 14h2M2 7v2M14 7v2'/>"),
    ("screen", "<rect x='1.5' y='2.5' width='13' height='9' rx='1'/><path d='M5 14h6'/>"),
    ("window", "<rect x='1.5' y='2.5' width='13' height='11' rx='1.5'/><path d='M2 6h12'/>"),
    ("camera", "<path d='M2 5h3l1-2h4l1 2h3v8H2z'/><circle cx='8' cy='8.7' r='2.3'/>"),
    ("folder", "<path d='M1.5 4.5a1 1 0 0 1 1-1h3l1.2 1.5h6.8a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1z'/>"),
    ("video", "<rect x='1.5' y='4' width='9' height='8' rx='1.5'/><path d='M10.5 7l4-2v6l-4-2'/>"),
    ("live", "<circle cx='8' cy='8' r='1.5'/><path d='M5.2 5.2a4 4 0 0 0 0 5.6M10.8 5.2a4 4 0 0 1 0 5.6M3 3a7 7 0 0 0 0 10M13 3a7 7 0 0 1 0 10'/>"),
    ("sound", "<path d='M2 6v4h2.5L8 13V3L4.5 6zM10.5 6a3 3 0 0 1 0 4M12.5 4a6 6 0 0 1 0 8'/>"),
    ("wave", "<path d='M2 7v2M5 4.5v7M8 2v12M11 5v6M14 7v2'/>"),
    ("mute", "<path d='M2 6v4h2.5L8 13V3L4.5 6zM11 6l3.5 4M14.5 6L11 10'/>"),
    ("app", "<rect x='2' y='2' width='5' height='5' rx='1'/><rect x='9' y='2' width='5' height='5' rx='1'/><rect x='2' y='9' width='5' height='5' rx='1'/><rect x='9' y='9' width='5' height='5' rx='1'/>"),
    ("pointer", "<path d='M4 2l8 7H8l2 4.5-1.8.8L6.3 9.8 4 12z'/>"),
    ("settings", "<path d='M2 4.5h6M12 4.5h2M2 11.5h2M8 11.5h6'/><circle cx='10' cy='4.5' r='2'/><circle cx='6' cy='11.5' r='2'/>"),
    ("move", "<path d='M8 1.5v13M1.5 8h13M6 3.5l2-2 2 2M6 12.5l2 2 2-2M3.5 6l-2 2 2 2M12.5 6l2 2-2 2'/>"),
    ("hand", "<path d='M5.5 8V3a.75.75 0 0 1 1.5 0v4M7 7V2a.75.75 0 0 1 1.5 0v5M8.5 7V2.5a.75.75 0 0 1 1.5 0V8M10 7.5V4.5a.75.75 0 0 1 1.5 0V10c0 2-1.5 3.5-3.5 3.5S5.5 12 4.5 10l-1-2a.75.75 0 0 1 1.2-.9L5.5 8'/>"),
    ("up-left", "<path transform='rotate(-45 8 8)' d='M8 13V3M4 7l4-4 4 4'/>"),
    ("up", "<path transform='rotate(0 8 8)' d='M8 13V3M4 7l4-4 4 4'/>"),
    ("up-right", "<path transform='rotate(45 8 8)' d='M8 13V3M4 7l4-4 4 4'/>"),
    ("left", "<path transform='rotate(-90 8 8)' d='M8 13V3M4 7l4-4 4 4'/>"),
    ("right", "<path transform='rotate(90 8 8)' d='M8 13V3M4 7l4-4 4 4'/>"),
    ("down-left", "<path transform='rotate(-135 8 8)' d='M8 13V3M4 7l4-4 4 4'/>"),
    ("down", "<path transform='rotate(180 8 8)' d='M8 13V3M4 7l4-4 4 4'/>"),
    ("down-right", "<path transform='rotate(135 8 8)' d='M8 13V3M4 7l4-4 4 4'/>"),
    ("close", "<path d='M4 4l8 8M12 4l-8 8'/>"),
    ("crop", "<path d='M4.5 1v10.5H15M1 4.5h10.5V15'/>"),
    ("arrow", "<path d='M3 13L13 3M6 3h7v7'/>"),
    ("line", "<path d='M3 13L13 3'/>"),
    ("pen", "<path d='M3 13l1-3.5L11 2.5l2.5 2.5L6.5 12z'/>"),
    ("highlighter", "<path d='M5 9l6-6.5 2.5 2.5L7 11.5H5zM2 14.5h12'/>"),
    ("rect", "<path d='M2 3.5h12v9H2z'/>"),
    ("round-rect", "<rect x='2' y='3.5' width='12' height='9' rx='3.5'/>"),
    ("ellipse", "<ellipse cx='8' cy='8' rx='6.5' ry='4.5'/>"),
    ("border", "<rect x='2' y='2' width='12' height='12' stroke-width='2.5'/><path d='M5 5h6v6H5z' stroke-width='1' stroke-opacity='.5'/>"),
    ("no-border", "<rect x='2' y='2' width='12' height='12' stroke-width='2.5' stroke-opacity='.3'/><path d='M3 13L13 3' stroke-width='2.5'/>"),
    ("rect-solid", "<rect x='2' y='3.5' width='12' height='9' fill='#fff'/>"),
    ("round-rect-solid", "<rect x='2' y='3.5' width='12' height='9' rx='3.5' fill='#fff'/>"),
    ("ellipse-solid", "<ellipse cx='8' cy='8' rx='6.5' ry='4.5' fill='#fff'/>"),
    ("text", "<path d='M3 5V3h10v2M8 3v10M6 13h4'/>"),
    ("step", "<circle cx='8' cy='8' r='6.3'/><path d='M6.5 6L8.3 4.8V11.3'/>"),
    ("pixelate", "<path d='M2 2h4v4H2zM10 2h4v4h-4zM6 6h4v4H6zM2 10h4v4H2zM10 10h4v4h-4z' fill='#fff'/>"),
    ("blur", "<circle cx='5.5' cy='8' r='3.5'/><circle cx='10.5' cy='8' r='3.5'/>"),
    ("undo", "<path d='M5 3L2 6l3 3M2 6h8a3.5 3.5 0 0 1 0 7H6'/>"),
    ("redo", "<path d='M11 3l3 3-3 3M14 6H6a3.5 3.5 0 0 0 0 7h4'/>"),
    ("play", "<path d='M5 3l8 5-8 5z'/>"),
    ("play-all", "<path d='M3 3v10M6 3.5l7 4.5-7 4.5z'/>"),
    ("stop", "<rect x='3' y='3' width='10' height='10' rx='1.5' fill='#fff'/>"),
    ("save", "<path d='M3 2.5h8l2 2v9H3zM5.5 2.5v4h4v-4M5.5 13V9h5v4'/>"),
    ("cut-before", "<path d='M3 2v12'/><rect x='6' y='4' width='7' height='8' rx='1' fill='#fff'/>"),
    ("cut-selection", "<circle cx='4' cy='5' r='2'/><circle cx='4' cy='11' r='2'/><path d='M5.5 6l8 4.5M5.5 10l8-4.5'/>"),
    ("cut-after", "<rect x='3' y='4' width='7' height='8' rx='1' fill='#fff'/><path d='M13 2v12'/>"),
    ("keep", "<path d='M8 3v10M3 8h10'/>"),];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS.iter().find(|(name, _)| *name == path).map(|(_, body)| {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16' viewBox='0 0 16 16' \
                 fill='none' stroke='#fff' stroke-width='1.5' stroke-linecap='round' stroke-linejoin='round'>{body}</svg>"
            );
            Cow::Owned(svg.into_bytes())
        }))
    }

    fn list(&self, _: &str) -> Result<Vec<SharedString>> {
        Ok(ICONS.iter().map(|(name, _)| (*name).into()).collect())
    }
}

pub fn icon(name: &'static str) -> Svg {
    svg().path(name).size(px(18.)).flex_none().text_color(rgb(TEXT))
}

/// A clickable box. `active` marks the chosen one in a group.
pub fn button(id: impl Into<ElementId>, active: bool) -> Stateful<Div> {
    if active { filled(id, ACCENT) } else { clickable(id).hover(|style| style.bg(rgb(RAISED))) }
}

/// A button with its own colour.
pub fn filled(id: impl Into<ElementId>, color: u32) -> Stateful<Div> {
    clickable(id).bg(rgb(color)).hover(|style| style.opacity(0.85))
}

pub fn clickable(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_2()
        .px_2()
        .h(px(32.))
        .rounded_lg()
        .cursor_pointer()
}

pub fn icon_button(name: &'static str, tip: &'static str, active: bool) -> Stateful<Div> {
    button(name, active)
        .child(icon(name))
        .aria_label(tip)
        .tooltip(move |_, cx| tip_view(tip, cx))
}

/// A single colour swatch that opens a small palette above it.
pub fn color_picker<T: 'static>(
    id: &'static str,
    color: u32,
    open: bool,
    cx: &mut Context<T>,
    on_toggle: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
    on_pick: impl Fn(&mut T, u32, &mut Window, &mut Context<T>) + Clone + 'static,
) -> Div {
    let mut picker = div().relative().child(
        clickable((id, 998u32))
            .size(px(32.))
            .bg(rgb(RAISED))
            .hover(|style| style.opacity(0.85))
            .rounded_lg()
            .child(
                div()
                    .size(px(20.))
                    .rounded_full()
                    .bg(rgb(color))
                    .border_1()
                    .border_color(rgb(TEXT)),
            )
            .on_click(cx.listener(move |this, _, window, cx| on_toggle(this, window, cx))),
    );
    if open {
        let rows = COLORS.chunks(3).map(|row| {
            let swatches = row.iter().map(|&choice| {
                let pick = on_pick.clone();
                div()
                    .id((id, choice))
                    .size(px(22.))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(rgb(choice))
                    .border_2()
                    .border_color(if color == choice { rgb(TEXT) } else { rgb(RAISED) })
                    .on_click(cx.listener(move |this, _, window, cx| pick(this, choice, window, cx)))
            });
            div().flex().gap_2().children(swatches)
        });
        picker = picker.child(deferred(
            div()
                .id((id, 999u32))
                .absolute()
                .bottom(px(38.))
                .left_0()
                .p_2()
                .flex()
                .flex_col()
                .gap_2()
                .occlude()
                .rounded_lg()
                .bg(rgb(PANEL))
                .border_1()
                .border_color(rgb(RAISED))
                .shadow_lg()
                .children(rows),
        ));
    }
    picker
}

pub fn tip_view(tip: impl Into<SharedString>, cx: &mut App) -> AnyView {
    let tip = tip.into();
    cx.new(|_| Tip(tip)).into()
}

struct Tip(SharedString);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().px_2().py_1().rounded_md().bg(rgb(0x1e1e20)).text_color(rgb(TEXT)).text_sm().child(self.0.clone())
    }
}

/// GNOME draws no title bar for GPUI windows, so the header moves the window.
pub fn header() -> Stateful<Div> {
    div()
        .id("header")
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .p_2()
        .bg(rgb(PANEL))
        .on_mouse_down(MouseButton::Left, |event, window, _| {
            if event.click_count == 2 {
                window.zoom_window();
            } else {
                window.start_window_move();
            }
        })
}

/// Keeps a press on a control inside the header from moving the window.
pub fn no_drag(element: Stateful<Div>) -> Stateful<Div> {
    element.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

pub fn window_options(title: &'static str, size: Size<Pixels>, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size, cx))),
        titlebar: Some(TitlebarOptions { title: Some(title.into()), ..Default::default() }),
        app_id: Some("gnome-capt".into()),
        window_decorations: Some(WindowDecorations::Client),
        ..Default::default()
    }
}

/// GPUI wants BGRA.
pub fn to_gpui(mut image: RgbaImage) -> Arc<RenderImage> {
    image.pixels_mut().for_each(|pixel| pixel.0.swap(0, 2));
    Arc::new(RenderImage::new(vec![image::Frame::new(image)]))
}

/// Turn a picture kept by GPUI back into RGBA pixels.
pub fn from_gpui(picture: &RenderImage, width: u32, height: u32) -> RgbaImage {
    let pixels = picture.as_bytes(0).map(<[u8]>::to_vec).unwrap_or_default();
    let mut image = RgbaImage::from_raw(width, height, pixels).unwrap_or_else(|| RgbaImage::new(width, height));
    image.pixels_mut().for_each(|pixel| pixel.0.swap(0, 2));
    image
}

#[cfg(test)]
mod tests {
    use super::{from_gpui, to_gpui};
    use image::{Rgba, RgbaImage};

    #[test]
    fn gpui_image_keeps_colours_and_alpha() {
        let image = RgbaImage::from_fn(3, 2, |x, y| {
            Rgba([x as u8 * 70, y as u8 * 90, 17 + x as u8, 40 + y as u8 * 100])
        });
        let picture = to_gpui(image.clone());
        assert_eq!(from_gpui(&picture, 3, 2), image);
    }
}
