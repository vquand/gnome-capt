//! The annotation window.

use crate::draw::{self, Shape, Tool};
use crate::ui::*;
use crate::{emit, emit_failed, emit_saved, has_extension};
use anyhow::{Context as _, Result};
use gpui::{prelude::*, *};
use image::RgbaImage;
use serde_json::json;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

/// Inside the runtime folder. The extension uses the same name.
pub const TEMP_FOLDER: &str = "gnome-capt";

const TOOLS: [(Tool, &str, &str); 11] = [
    (Tool::Arrow, "arrow", "Arrow"),
    (Tool::Line, "line", "Line"),
    (Tool::Pen, "pen", "Pen"),
    (Tool::Highlighter, "highlighter", "Highlighter"),
    (Tool::Rect, "rect", "Rectangle"),
    (Tool::RoundRect, "round-rect", "Rounded rectangle"),
    (Tool::Ellipse, "ellipse", "Ellipse"),
    (Tool::Text, "text", "Text"),
    (Tool::Step, "step", "Numbered step"),
    (Tool::Pixelate, "pixelate", "Pixelate"),
    (Tool::Crop, "crop", "Crop"),
];
const COLORS: [u32; 8] =
    [0xe01b24, 0xff7800, 0xf6d32d, 0x33d17a, 0x3584e4, 0x9141ac, 0x000000, 0xffffff];

#[derive(Clone, Default)]
struct Drawing {
    shapes: Vec<Shape>,
    crop: Option<[f32; 4]>,
}

struct Editor {
    focus: FocusHandle,
    image: RgbaImage,
    picture: Arc<RenderImage>,
    /// Annotations as last painted, with the scale they were drawn for.
    layer: Option<(Arc<RenderImage>, f32)>,
    drawing: Drawing,
    undo: Vec<Drawing>,
    redo: Vec<Drawing>,
    /// The shape being dragged, or the text being typed.
    current: Option<Shape>,
    marked: Option<Range<usize>>,
    tool: Tool,
    color: u32,
    width: f32,
    fonts: Vec<String>,
    font: String,
    font_size: f32,
    font_menu: bool,
    /// Where the image is on screen, and screen pixels per image pixel.
    view: (Bounds<Pixels>, f32),
    /// True until saved: a fresh capture exists nowhere else.
    unsaved: bool,
    confirm_close: bool,
    error: Option<String>,
}

pub fn run(file: PathBuf) -> Result<()> {
    if has_extension() {
        emit(json!({"event": "annotating"}));
    }
    let image = image::open(&file).with_context(|| format!("cannot open {}", file.display()))?.to_rgba8();
    // Fresh captures come through a private runtime folder, which the extension deletes.
    let fresh = dirs::runtime_dir().is_some_and(|dir| file.starts_with(dir.join(TEMP_FOLDER)));
    gpui_platform::application().with_assets(Assets).run(move |cx| {
        let available = cx.primary_display().map_or(size(px(1280.), px(800.)), |display| display.bounds().size);
        let wanted = size(
            px(image.width() as f32 + 32.).clamp(px(1060.), (available.width * 0.9).max(px(1060.))),
            px(image.height() as f32 + 130.).clamp(px(560.), (available.height * 0.85).max(px(560.))),
        );
        let options = WindowOptions {
            window_min_size: Some(size(px(720.), px(420.))),
            ..window_options("Annotate", wanted, cx)
        };
        let opened = cx.open_window(options, move |window, cx| {
            let editor = cx.new(|cx| Editor::new(image, fresh, cx));
            window.focus(&editor.read(cx).focus.clone(), cx);
            let weak = editor.downgrade();
            window.on_window_should_close(cx, move |_, cx| {
                weak.update(cx, |editor, cx| editor.may_close(cx)).unwrap_or(true)
            });
            editor
        });
        cx.spawn(async move |_| {
            let result = opened.await.map(|_| ()).or_else(|error| {
                if fresh {
                    eprintln!("gnome-capt: {error:#}");
                    // Better without annotations than lost.
                    let path = draw::save_screenshot(&image::open(&file)?.to_rgba8())?;
                    emit_saved(&path, "image");
                    std::process::exit(1)
                }
                Err(error)
            });
            if let Err(error) = result {
                emit_failed(&error);
                std::process::exit(1)
            }
            if fresh && !has_extension() {
                let _ = std::fs::remove_file(&file);
                let _ = file.parent().map(std::fs::remove_dir);
            }
        })
        .detach();
    });
    Ok(())
}

impl Editor {
    fn new(image: RgbaImage, unsaved: bool, cx: &mut Context<Self>) -> Self {
        let mut fonts = cx.text_system().all_font_names();
        fonts.retain(|name| !name.starts_with('.'));
        fonts.sort();
        fonts.dedup();
        let font = ["Adwaita Sans", "Cantarell", "Noto Sans"]
            .into_iter()
            .find(|name| fonts.iter().any(|font| font == name))
            .unwrap_or("sans-serif");
        Self {
            focus: cx.focus_handle(),
            picture: to_gpui(image.clone()),
            image,
            layer: None,
            drawing: Drawing::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            current: None,
            marked: None,
            tool: Tool::Arrow,
            color: COLORS[0],
            width: 4.,
            font: font.into(),
            fonts,
            font_size: 32.,
            font_menu: false,
            view: (Bounds::default(), 1.),
            unsaved,
            confirm_close: false,
            error: None,
        }
    }

    fn may_close(&mut self, cx: &mut Context<Self>) -> bool {
        self.commit();
        let close = self.confirm_close || !self.unsaved;
        self.confirm_close = true;
        self.changed(cx);
        close
    }

    /// The annotations must be drawn again.
    fn changed(&mut self, cx: &mut Context<Self>) {
        if let Some((_, scale)) = &mut self.layer {
            *scale = 0.;
        }
        cx.notify();
    }

    fn remember(&mut self) {
        self.undo.push(self.drawing.clone());
        self.redo.clear();
        self.unsaved = true;
        self.confirm_close = false;
    }

    /// Finish the shape or the text in progress.
    fn commit(&mut self) {
        self.marked = None;
        if let Some(shape) = self.current.take().filter(Shape::is_visible) {
            self.remember();
            if shape.tool == Tool::Crop {
                self.drawing.crop = Some(shape.rect());
            } else {
                self.drawing.shapes.push(shape);
            }
        }
    }

    fn step_history(&mut self, back: bool, cx: &mut Context<Self>) {
        self.commit();
        let (from, to) = if back { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
        if let Some(drawing) = from.pop() {
            to.push(std::mem::replace(&mut self.drawing, drawing));
            self.unsaved = true;
        }
        self.changed(cx);
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit();
        let result = draw::flatten(&self.image, &self.drawing.shapes, self.drawing.crop)
            .and_then(|image| draw::save_screenshot(&image));
        match result {
            Ok(path) => {
                emit_saved(&path, "image");
                window.remove_window();
            }
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                self.changed(cx);
            }
        }
    }

    fn to_image(&self, position: Point<Pixels>) -> [f32; 2] {
        let (bounds, scale) = self.view;
        let clamp = |v: Pixels, max: u32| (f32::from(v) / scale).clamp(0., max as f32);
        [
            clamp(position.x - bounds.left(), self.image.width()),
            clamp(position.y - bounds.top(), self.image.height()),
        ]
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.font_menu = false;
        let was_typing = self.current.is_some();
        self.commit();
        self.changed(cx);
        // A click outside the text only finishes it.
        if (was_typing && self.tool == Tool::Text) || !self.view.0.contains(&event.position) {
            return;
        }
        let at = self.to_image(event.position);
        self.current = Some(Shape {
            tool: self.tool,
            points: vec![at],
            color: self.color,
            width: self.width,
            text: String::new(),
            font: self.font.clone(),
            font_size: self.font_size,
        });
        if self.tool == Tool::Step {
            self.commit();
        }
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let at = self.to_image(event.position);
        let Some(shape) = self.current.as_mut().filter(|shape| shape.tool != Tool::Text) else {
            return;
        };
        if !matches!(shape.tool, Tool::Pen | Tool::Highlighter) {
            shape.points.truncate(1);
        }
        shape.points.push(at);
        self.changed(cx);
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.current.as_ref().is_some_and(|shape| shape.tool != Tool::Text) {
            self.commit();
            self.changed(cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if modifiers.control {
            match key {
                "z" => self.step_history(!modifiers.shift, cx),
                "s" => self.save(window, cx),
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.replace_text_in_range(None, &text, window, cx);
                    }
                }
                _ => return,
            }
        } else {
            let Some(shape) = self.current.as_mut().filter(|shape| shape.tool == Tool::Text) else {
                return;
            };
            match key {
                "enter" => shape.text.push('\n'),
                "backspace" => {
                    shape.text.pop();
                }
                "escape" => self.commit(),
                _ => return,
            }
            self.changed(cx);
        }
        cx.stop_propagation();
    }

    /// Fit the image into `area`, and redraw the annotations if needed.
    fn layout(&mut self, area: Bounds<Pixels>, window: &mut Window) {
        let (width, height) = (self.image.width() as f32, self.image.height() as f32);
        let scale = (f32::from(area.size.width) / width)
            .min(f32::from(area.size.height) / height)
            .clamp(0.01, 1. / window.scale_factor());
        let size = size(px(width * scale), px(height * scale));
        let origin = area.origin + point((area.size.width - size.width) / 2., (area.size.height - size.height) / 2.);
        self.view = (Bounds::new(origin, size), scale);

        let pixel_scale = scale * window.scale_factor();
        if self.layer.as_ref().is_some_and(|(_, drawn)| *drawn == pixel_scale) {
            return;
        }
        let mut shapes = self.drawing.shapes.clone();
        shapes.extend(self.current.clone().map(|mut shape| {
            if shape.tool == Tool::Text {
                shape.text.push('|');
            }
            shape
        }));
        match draw::render(&self.image, &shapes, pixel_scale) {
            Ok(layer) => {
                let (width, height) = (layer.width(), layer.height());
                let pixels = layer.take_demultiplied();
                if let Some(layer) = RgbaImage::from_raw(width, height, pixels)
                    && let Some((old, _)) = self.layer.replace((to_gpui(layer), pixel_scale))
                {
                    let _ = window.drop_image(old);
                }
            }
            Err(error) => self.error = Some(format!("{error:#}")),
        }
    }

    fn paint(&mut self, window: &mut Window) {
        let (bounds, scale) = self.view;
        for picture in [Some(&self.picture), self.layer.as_ref().map(|(layer, _)| layer)].into_iter().flatten() {
            let _ = window.paint_image(bounds, bounds, Corners::default(), picture.clone(), 0, false);
        }
        let dragged = self.current.as_ref().filter(|shape| shape.tool == Tool::Crop).map(Shape::rect);
        if let Some([x, y, w, h]) = dragged.or(self.drawing.crop) {
            let hole = Bounds::new(
                bounds.origin + point(px(x * scale), px(y * scale)),
                size(px(w * scale), px(h * scale)),
            );
            paint_around(bounds, hole, window);
        }
    }

    fn tool_options(&self, cx: &mut Context<Self>) -> Div {
        let is_text = self.tool == Tool::Text;
        let colors = COLORS.into_iter().enumerate().map(|(i, color)| {
            div()
                .id(("color", i))
                .size(px(24.))
                .rounded_full()
                .cursor_pointer()
                .bg(rgb(color))
                .border_2()
                .border_color(if self.color == color { rgb(TEXT) } else { rgb(RAISED) })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.color = color;
                    if let Some(shape) = &mut this.current {
                        shape.color = color;
                    }
                    this.changed(cx);
                }))
        });
        let resize = |id: &'static str, label: &'static str, step: f32| {
            filled(id, RAISED).child(label).on_click(cx.listener(move |this, _, _, cx| {
                if this.tool == Tool::Text {
                    this.font_size = (this.font_size + step * 4.).clamp(8., 200.);
                } else {
                    this.width = (this.width + step).clamp(1., 30.);
                }
                if let Some(shape) = &mut this.current {
                    (shape.font_size, shape.width) = (this.font_size, this.width);
                }
                this.changed(cx);
            }))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_3()
            .pb_2()
            .bg(rgb(PANEL))
            .children(colors)
            .child(div().w_4())
            .child(if is_text { "Font size" } else { "Thickness" })
            .child(resize("smaller", "−", -1.))
            .child(format!("{}", if is_text { self.font_size } else { self.width }))
            .child(resize("larger", "+", 1.))
            .when(is_text, |bar| {
                bar.child(div().w_4()).child(
                    div()
                        .relative()
                        .child(
                            filled("font", RAISED).child(self.font.clone()).child("▾").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.font_menu = !this.font_menu;
                                    cx.notify();
                                }),
                            ),
                        )
                        .when(self.font_menu, |anchor| anchor.child(self.font_list(cx))),
                )
            })
            .when(self.drawing.crop.is_some(), |bar| {
                bar.child(filled("reset-crop", RAISED).child("Remove crop").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.remember();
                        this.drawing.crop = None;
                        this.changed(cx);
                    },
                )))
            })
            .children(self.error.clone().map(|error| div().text_color(rgb(0xff7b63)).child(error)))
    }

    fn font_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.fonts.iter().enumerate().map(|(i, name)| {
            let font = name.clone();
            button(("font", i), *name == self.font)
                .justify_start()
                .child(name.clone())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.font = font.clone();
                    this.font_menu = false;
                    if let Some(shape) = &mut this.current {
                        shape.font = font.clone();
                    }
                    window.focus(&this.focus, cx);
                    this.changed(cx);
                }))
        });
        deferred(
            div()
                .id("fonts")
                .absolute()
                .top(px(36.))
                .left_0()
                .w(px(280.))
                .h(px(320.))
                .p_1()
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .occlude()
                .rounded_lg()
                .bg(rgb(PANEL))
                .border_1()
                .border_color(rgb(RAISED))
                .children(rows),
        )
    }
}

/// Darken `outer` except for `hole`.
pub fn paint_around(outer: Bounds<Pixels>, hole: Bounds<Pixels>, window: &mut Window) {
    let hole = hole.intersect(&outer);
    for (from, to) in [
        (outer.origin, point(outer.right(), hole.top())),
        (point(outer.left(), hole.bottom()), point(outer.right(), outer.bottom())),
        (point(outer.left(), hole.top()), point(hole.left(), hole.bottom())),
        (point(hole.right(), hole.top()), point(outer.right(), hole.bottom())),
    ] {
        window.paint_quad(fill(Bounds::from_corners(from, to), rgba(0x00000099)));
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tools: Vec<_> = TOOLS
            .into_iter()
            .map(|(tool, name, tip)| {
                no_drag(icon_button(name, tip, self.tool == tool)).on_click(cx.listener(move |this, _, _, cx| {
                    this.commit();
                    this.tool = tool;
                    this.font_menu = false;
                    this.changed(cx);
                }))
            })
            .collect();
        let close = if self.confirm_close {
            filled("discard", DANGER).child("Discard picture")
        } else {
            icon_button("close", "Close", false)
        };
        let entity = cx.entity();
        let resizable = !window.is_maximized() && !window.is_fullscreen();

        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(0x1d1d20))
            .text_color(rgb(TEXT))
            .text_sm()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(
                header()
                    .children(tools)
                    .child(div().flex_1())
                    .child(
                        no_drag(icon_button("undo", "Undo", false))
                            .on_click(cx.listener(|this, _, _, cx| this.step_history(true, cx))),
                    )
                    .child(
                        no_drag(icon_button("redo", "Redo", false))
                            .on_click(cx.listener(|this, _, _, cx| this.step_history(false, cx))),
                    )
                    .child(
                        no_drag(button("save", true))
                            .px_4()
                            .child("Save")
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    )
                    .child(no_drag(close).on_click(cx.listener(|this, _, window, cx| {
                        if this.may_close(cx) {
                            window.remove_window();
                        }
                    }))),
            )
            .child(self.tool_options(cx))
            .child(
                div()
                    .id("canvas")
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .cursor(if self.tool == Tool::Text { CursorStyle::IBeam } else { CursorStyle::Crosshair })
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
                    .child(
                        canvas(
                            {
                                let entity = entity.clone();
                                move |bounds, window, cx| entity.update(cx, |this, _| this.layout(bounds, window))
                            },
                            move |bounds, _, window, cx| {
                                let focus = entity.read(cx).focus.clone();
                                window.handle_input(&focus, ElementInputHandler::new(bounds, entity.clone()), cx);
                                entity.update(cx, |this, _| this.paint(window));
                            },
                        )
                        .size_full(),
                    ),
            )
            .when(resizable, |root| root.children(resize_edges()))
    }
}

/// Invisible strips that resize the window, because GNOME gives it no border.
fn resize_edges() -> impl Iterator<Item = Div> {
    let strip = |edge: ResizeEdge, cursor: CursorStyle| {
        div().absolute().occlude().cursor(cursor).on_mouse_down(MouseButton::Left, move |_, window, cx| {
            window.start_window_resize(edge);
            cx.stop_propagation();
        })
    };
    let (thin, corner) = (px(5.), px(12.));
    [
        strip(ResizeEdge::Left, CursorStyle::ResizeLeftRight).left_0().top_0().bottom_0().w(thin),
        strip(ResizeEdge::Right, CursorStyle::ResizeLeftRight).right_0().top_0().bottom_0().w(thin),
        strip(ResizeEdge::Top, CursorStyle::ResizeUpDown).top_0().left_0().right_0().h(thin),
        strip(ResizeEdge::Bottom, CursorStyle::ResizeUpDown).bottom_0().left_0().right_0().h(thin),
        strip(ResizeEdge::BottomRight, CursorStyle::ResizeUpLeftDownRight).bottom_0().right_0().size(corner),
        strip(ResizeEdge::BottomLeft, CursorStyle::ResizeUpRightDownLeft).bottom_0().left_0().size(corner),
    ]
    .into_iter()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn byte_offset(text: &str, utf16: usize) -> usize {
    let mut count = 0;
    text.char_indices()
        .find(|(_, c)| {
            let reached = count >= utf16;
            count += c.len_utf16();
            reached
        })
        .map_or(text.len(), |(i, _)| i)
}

/// Text entry with input method support. The caret is always at the end.
impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self, range: Range<usize>, actual: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>,
    ) -> Option<String> {
        let text = &self.current.as_ref()?.text;
        let bytes = byte_offset(text, range.start)..byte_offset(text, range.end);
        *actual = Some(utf16_len(&text[..bytes.start])..utf16_len(&text[..bytes.end]));
        Some(text[bytes].into())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let end = utf16_len(&self.current.as_ref()?.text);
        Some(UTF16Selection { range: end..end, reversed: false })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let text = &self.current.as_ref()?.text;
        self.marked.as_ref().map(|m| utf16_len(&text[..m.start])..utf16_len(&text[..m.end]))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self, range: Option<Range<usize>>, new_text: &str, window: &mut Window, cx: &mut Context<Self>,
    ) {
        self.replace_and_mark_text_in_range(range, new_text, None, window, cx);
        self.marked = None;
    }

    fn replace_and_mark_text_in_range(
        &mut self, range: Option<Range<usize>>, new_text: &str, _: Option<Range<usize>>, _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(shape) = self.current.as_mut().filter(|shape| shape.tool == Tool::Text) else {
            return;
        };
        let end = shape.text.len();
        let range = range
            .map(|r| byte_offset(&shape.text, r.start)..byte_offset(&shape.text, r.end))
            .or(self.marked.take())
            .unwrap_or(end..end);
        self.marked = (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());
        shape.text.replace_range(range, new_text);
        self.changed(cx);
    }

    fn bounds_for_range(
        &mut self, _: Range<usize>, _: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let shape = self.current.as_ref()?;
        let (bounds, scale) = self.view;
        let [x, y] = shape.points[0];
        let height = px(shape.font_size * 1.25 * scale);
        Some(Bounds::new(bounds.origin + point(px(x * scale), px(y * scale)), size(px(1.), height)))
    }

    fn character_index_for_point(
        &mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        self.current.as_ref().is_some_and(|shape| shape.tool == Tool::Text)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn utf16_offsets_become_byte_offsets() {
        let text = "aế😀b";
        let offsets: Vec<_> = [0, 1, 2, 4, 5, 9].map(|n| super::byte_offset(text, n)).into();
        assert_eq!(offsets, [0, 1, 4, 8, 9, 9]);
    }
}
