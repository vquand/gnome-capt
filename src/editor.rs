//! The annotation window.

use crate::config::Config;
use crate::draw::{self, Fill, Shape, Tool};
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
    (Tool::Move, "hand", "Move and select"),
    (Tool::Arrow, "arrow", "Arrow"),
    (Tool::Line, "line", "Line"),
    (Tool::Pen, "pen", "Pen"),
    (Tool::Highlighter, "highlighter", "Highlighter"),
    (Tool::Rect, "rect", "Rectangle"),
    (Tool::RoundRect, "round-rect", "Rounded rectangle"),
    (Tool::Ellipse, "ellipse", "Ellipse"),
    (Tool::Text, "text", "Text"),
    (Tool::Step, "step", "Numbered step"),
    (Tool::Crop, "crop", "Crop"),
];
/// Distance of the rotation handle above the top edge, in screen pixels.
/// Small enough to stay inside the padding around the image, so it is always reachable.
const ROTATE_DISTANCE: f32 = 14.;
/// Smallest size a resize drag leaves.
const MIN_SIZE: f32 = 1.;

#[derive(Clone, Default)]
struct Drawing {
    shapes: Vec<Shape>,
    crop: Option<[f32; 4]>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Anchor {
    NW, N, NE, E, SE, S, SW, W,
}

impl Anchor {
    const ALL: [Anchor; 8] = [
        Anchor::NW, Anchor::N, Anchor::NE, Anchor::E,
        Anchor::SE, Anchor::S, Anchor::SW, Anchor::W,
    ];

    fn affects_x(self) -> bool {
        matches!(self, Anchor::NW | Anchor::NE | Anchor::E | Anchor::SE | Anchor::SW | Anchor::W)
    }

    fn affects_y(self) -> bool {
        matches!(self, Anchor::NW | Anchor::N | Anchor::NE | Anchor::SE | Anchor::S | Anchor::SW)
    }

    fn is_left(self) -> bool { matches!(self, Anchor::NW | Anchor::W | Anchor::SW) }
    fn is_right(self) -> bool { matches!(self, Anchor::NE | Anchor::E | Anchor::SE) }
    fn is_top(self) -> bool { matches!(self, Anchor::NW | Anchor::N | Anchor::NE) }
    fn is_bottom(self) -> bool { matches!(self, Anchor::SW | Anchor::S | Anchor::SE) }

    /// Offset from the centre, for a box of `w` by `h`.
    fn local(self, w: f32, h: f32) -> [f32; 2] {
        let x = match self {
            Anchor::NW | Anchor::W | Anchor::SW => -w / 2.,
            Anchor::N | Anchor::S => 0.,
            Anchor::NE | Anchor::E | Anchor::SE => w / 2.,
        };
        let y = match self {
            Anchor::NW | Anchor::N | Anchor::NE => -h / 2.,
            Anchor::W | Anchor::E => 0.,
            Anchor::SW | Anchor::S | Anchor::SE => h / 2.,
        };
        [x, y]
    }

    fn cursor(self, rotation: f32) -> CursorStyle {
        let [ux, uy] = self.local(2., 2.);
        let [dx, dy] = rotate_vec([ux, uy], rotation);
        let angle = dy.atan2(dx).rem_euclid(std::f32::consts::PI);
        match ((angle / (std::f32::consts::PI / 4.)).round() as i32).rem_euclid(4) {
            0 => CursorStyle::ResizeLeftRight,
            1 => CursorStyle::ResizeUpLeftDownRight,
            2 => CursorStyle::ResizeUpDown,
            _ => CursorStyle::ResizeUpRightDownLeft,
        }
    }
}

enum Hit {
    Rotate,
    Resize(Anchor),
}

#[derive(Clone, Copy)]
enum DragKind {
    Move,
    Rotate { center: [f32; 2], start_angle: f32 },
    Resize(Anchor),
}

struct HandDrag {
    index: usize,
    kind: DragKind,
    start: Shape,
    from: [f32; 2],
    history: bool,
}

struct Editor {
    focus: FocusHandle,
    size: (u32, u32),
    /// The base picture holds the only copy of its pixels; turn them back to RGBA when needed.
    picture: Arc<RenderImage>,
    /// Base pixels kept only while a mosaic or blur shape needs them.
    base_copy: Option<RgbaImage>,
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
    fill: Fill,
    border: bool,
    mosaic_level: f32,
    blur_level: f32,
    fonts: Vec<String>,
    font: String,
    font_size: f32,
    font_menu: bool,
    color_menu: bool,
    /// Where the image is on screen, and screen pixels per image pixel.
    view: (Bounds<Pixels>, f32),
    /// True until saved: a fresh capture exists nowhere else.
    unsaved: bool,
    confirm_close: bool,
    error: Option<String>,
    selected: Option<usize>,
    hand_drag: Option<HandDrag>,
    hover_cursor: CursorStyle,
    editing_existing: bool,
    /// Where the text being edited sat in the drawing order.
    editing_index: Option<usize>,
    can_copy: bool,
    slider_bounds: Option<Bounds<Pixels>>,
    slider_drag: bool,
    slider_remembered: bool,
}

pub fn run(file: PathBuf, can_copy: bool) -> Result<()> {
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
            let editor = cx.new(|cx| Editor::new(image, fresh, can_copy, cx));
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

fn supports_fill(tool: Tool) -> bool {
    matches!(tool, Tool::Rect | Tool::RoundRect | Tool::Ellipse)
}

fn rotate_vec(vector: [f32; 2], angle: f32) -> [f32; 2] {
    let (sin, cos) = angle.sin_cos();
    [vector[0] * cos - vector[1] * sin, vector[0] * sin + vector[1] * cos]
}

fn handle_position(shape: &Shape, anchor: Anchor) -> [f32; 2] {
    let center = shape.center();
    let [_, _, w, h] = shape.bounds();
    let offset = rotate_vec(anchor.local(w, h), shape.rotation);
    [center[0] + offset[0], center[1] + offset[1]]
}

fn rotate_handle_position(shape: &Shape, scale: f32) -> [f32; 2] {
    let center = shape.center();
    let [_, _, _, h] = shape.bounds();
    let offset = rotate_vec([0., -h / 2. - ROTATE_DISTANCE / scale.max(0.01)], shape.rotation);
    [center[0] + offset[0], center[1] + offset[1]]
}

fn normalize_angle(angle: f32) -> f32 {
    let mut angle = angle;
    while angle > std::f32::consts::PI {
        angle -= std::f32::consts::TAU;
    }
    while angle < -std::f32::consts::PI {
        angle += std::f32::consts::TAU;
    }
    angle
}

/// Drag one handle of `start` to `at`, keeping the opposite side in place.
fn resized_shape(start: &Shape, anchor: Anchor, at: [f32; 2]) -> Shape {
    let mut shape = start.clone();
    let [x, y, w, h] = start.bounds();
    let center = [x + w / 2., y + h / 2.];
    let mouse = rotate_vec([at[0] - center[0], at[1] - center[1]], -start.rotation);
    if start.tool == Tool::Step {
        let radius = match (anchor.affects_x(), anchor.affects_y()) {
            (true, true) => ((mouse[0] * mouse[0] + mouse[1] * mouse[1]) / 2.).sqrt(),
            (true, false) => mouse[0].abs(),
            (false, true) => mouse[1].abs(),
            (false, false) => 0.,
        };
        shape.width = ((radius - 10.) / 2.).clamp(1., 30.);
        return shape;
    }
    let margin = start.stroke_margin();
    let min_outer = 2. * margin + MIN_SIZE;
    let (mut left, mut right) = (-w / 2., w / 2.);
    let (mut top, mut bottom) = (-h / 2., h / 2.);
    if w >= 0.5 && anchor.affects_x() {
        if anchor.is_left() {
            left = mouse[0].min(right - min_outer);
        } else {
            right = mouse[0].max(left + min_outer);
        }
    }
    if h >= 0.5 && anchor.affects_y() {
        if anchor.is_top() {
            top = mouse[1].min(bottom - min_outer);
        } else {
            bottom = mouse[1].max(top + min_outer);
        }
    }
    let middle = [(left + right) / 2., (top + bottom) / 2.];
    let rotated_middle = rotate_vec(middle, start.rotation);
    if start.tool == Tool::Text {
        let scale = if anchor.affects_x() && anchor.affects_y() {
            ((right - left) / w * (bottom - top) / h).sqrt()
        } else if anchor.affects_x() {
            (right - left) / w
        } else if anchor.affects_y() {
            (bottom - top) / h
        } else {
            1.
        };
        shape.font_size = (start.font_size * scale).clamp(8., 400.);
        let probe = Shape { points: vec![[0., 0.]], ..shape.clone() };
        let [_, _, new_w, new_h] = probe.bounds();
        let corner = [
            if anchor.is_left() { w / 2. - new_w } else if anchor.is_right() { -w / 2. } else { -new_w / 2. },
            if anchor.is_top() { h / 2. - new_h } else if anchor.is_bottom() { -h / 2. } else { -new_h / 2. },
        ];
        let new_center = [corner[0] + new_w / 2., corner[1] + new_h / 2.];
        let new_center = rotate_vec(new_center, start.rotation);
        shape.points = vec![[
            center[0] + new_center[0] - new_w / 2.,
            center[1] + new_center[1] - new_h / 2.,
        ]];
        return shape;
    }
    let inner_w = w - 2. * margin;
    let inner_h = h - 2. * margin;
    let new_left = left + margin;
    let new_right = right - margin;
    let new_top = top + margin;
    let new_bottom = bottom - margin;
    for point in &mut shape.points {
        let v = [point[0] - center[0], point[1] - center[1]];
        let nx = if inner_w >= 0.5 {
            let u = (v[0] + inner_w / 2.) / inner_w;
            new_left + u * (new_right - new_left)
        } else {
            v[0]
        };
        let ny = if inner_h >= 0.5 {
            let u = (v[1] + inner_h / 2.) / inner_h;
            new_top + u * (new_bottom - new_top)
        } else {
            v[1]
        };
        point[0] = center[0] + rotated_middle[0] + nx - middle[0];
        point[1] = center[1] + rotated_middle[1] + ny - middle[1];
    }
    shape
}

fn filled_shape_icon(tool: Tool) -> (&'static str, &'static str) {
    match tool {
        Tool::RoundRect => ("round-rect", "round-rect-solid"),
        Tool::Ellipse => ("ellipse", "ellipse-solid"),
        _ => ("rect", "rect-solid"),
    }
}

fn floating_group(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .occlude()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .rounded_3xl()
        .bg(rgb(PANEL))
        .shadow_lg()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

impl Editor {
    fn new(image: RgbaImage, unsaved: bool, can_copy: bool, cx: &mut Context<Self>) -> Self {
        let mut fonts = cx.text_system().all_font_names();
        fonts.retain(|name| !name.starts_with('.'));
        fonts.sort();
        fonts.dedup();
        let font = ["Adwaita Sans", "Cantarell", "Noto Sans"]
            .into_iter()
            .find(|name| fonts.iter().any(|font| font == name))
            .unwrap_or("sans-serif");
        let config = Config::load();
        let size = (image.width(), image.height());
        Self {
            focus: cx.focus_handle(),
            size,
            picture: to_gpui(image),
            base_copy: None,
            layer: None,
            drawing: Drawing::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            current: None,
            marked: None,
            tool: Tool::Arrow,
            color: COLORS[0],
            width: 4.,
            fill: Fill::Transparent,
            border: true,
            mosaic_level: config.pixelate_level,
            blur_level: config.blur_level,
            font: font.into(),
            fonts,
            font_size: 32.,
            font_menu: false,
            color_menu: false,
            view: (Bounds::default(), 1.),
            unsaved,
            confirm_close: false,
            error: None,
            selected: None,
            hand_drag: None,
            hover_cursor: CursorStyle::Arrow,
            editing_existing: false,
            editing_index: None,
            can_copy,
            slider_bounds: None,
            slider_drag: false,
            slider_remembered: false,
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
        let editing = std::mem::take(&mut self.editing_existing);
        let editing_index = self.editing_index.take();
        if let Some(shape) = self.current.take().filter(Shape::is_visible) {
            if editing {
                // The undo state was saved before the old text was taken out.
                let index = editing_index.unwrap_or(self.drawing.shapes.len()).min(self.drawing.shapes.len());
                self.drawing.shapes.insert(index, shape);
            } else {
                self.remember();
                if shape.tool == Tool::Crop {
                    self.drawing.crop = Some(shape.rect());
                } else {
                    self.drawing.shapes.push(shape);
                }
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
        self.selected = None;
        self.hand_drag = None;
        self.editing_existing = false;
        self.editing_index = None;
        self.changed(cx);
    }

    fn base_image(&self) -> RgbaImage {
        from_gpui(&self.picture, self.size.0, self.size.1)
    }

    fn flatten(&self) -> Result<RgbaImage> {
        match &self.base_copy {
            Some(base) => draw::flatten(base, &self.drawing.shapes, self.drawing.crop),
            None => draw::flatten(&self.base_image(), &self.drawing.shapes, self.drawing.crop),
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit();
        let result = self.flatten().and_then(|image| draw::save_screenshot(&image));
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

    fn copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit();
        let result = self.flatten().and_then(|image| self.put_on_clipboard(&image));
        match result {
            Ok(()) => window.remove_window(),
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                self.changed(cx);
            }
        }
    }

    /// GPUI cannot put images on the Wayland clipboard, so the extension does it.
    fn put_on_clipboard(&self, image: &RgbaImage) -> Result<()> {
        anyhow::ensure!(
            self.can_copy,
            "Copying needs the GNOME extension. If it is installed, log out and in to update it."
        );
        let dir = dirs::runtime_dir().context("no runtime folder")?.join(TEMP_FOLDER);
        std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let file = dir.join(format!("copy-{}.png", std::process::id()));
        draw::save(image, &file)?;
        emit(json!({"event": "copy", "file": file}));
        // The extension reads the file before it answers. Skip replies to the closed capture screen.
        let answer = (|| -> Result<()> {
            loop {
                let mut line = String::new();
                let read = std::io::stdin().read_line(&mut line).context("cannot copy to the clipboard")?;
                anyhow::ensure!(read > 0, "cannot copy to the clipboard");
                if line.trim() == "{}" {
                    return Ok(());
                }
            }
        })();
        let _ = std::fs::remove_file(&file);
        answer
    }

    fn active_tool(&self) -> Tool {
        if self.tool == Tool::Move {
            self.selected
                .and_then(|index| self.drawing.shapes.get(index))
                .map_or(Tool::Move, |shape| shape.tool)
        } else {
            self.tool
        }
    }

    fn active_fill(&self) -> Fill {
        if self.tool == Tool::Move {
            self.selected
                .and_then(|index| self.drawing.shapes.get(index))
                .filter(|shape| supports_fill(shape.tool))
                .map_or(Fill::Transparent, |shape| shape.fill)
        } else if supports_fill(self.tool) {
            self.fill
        } else {
            Fill::Transparent
        }
    }

    fn active_border(&self) -> bool {
        if !matches!(self.active_fill(), Fill::Mosaic | Fill::Blur) {
            return true;
        }
        if self.tool == Tool::Move {
            self.selected
                .and_then(|index| self.drawing.shapes.get(index))
                .map_or(true, |shape| shape.border)
        } else {
            self.border
        }
    }

    fn active_level(&self) -> f32 {
        match self.active_fill() {
            Fill::Blur => self.blur_level,
            Fill::Mosaic => self.mosaic_level,
            _ => 5.,
        }
    }

    fn set_fill(&mut self, fill: Fill, cx: &mut Context<Self>) {
        self.fill = fill;
        if !matches!(fill, Fill::Mosaic | Fill::Blur) {
            self.border = true;
        }
        let border = self.border;
        let level = match fill {
            Fill::Mosaic => self.mosaic_level,
            Fill::Blur => self.blur_level,
            _ => 5.,
        };
        self.edit_style(|shape| {
            if supports_fill(shape.tool) {
                shape.fill = fill;
                shape.border = border;
                if matches!(fill, Fill::Mosaic | Fill::Blur) {
                    shape.level = level;
                }
            }
        }, cx);
    }

    fn set_border(&mut self, border: bool, cx: &mut Context<Self>) {
        self.border = border;
        self.edit_style(|shape| {
            if supports_fill(shape.tool) && matches!(shape.fill, Fill::Mosaic | Fill::Blur) {
                shape.border = border;
            }
        }, cx);
    }

    fn sync_from_selected(&mut self) {
        if let Some(shape) = self.selected.and_then(|index| self.drawing.shapes.get(index)).cloned() {
            self.color = shape.color;
            self.width = shape.width;
            self.font = shape.font;
            self.font_size = shape.font_size;
            if supports_fill(shape.tool) {
                self.fill = shape.fill;
                self.border = shape.border;
                match shape.fill {
                    Fill::Mosaic => self.mosaic_level = shape.level,
                    Fill::Blur => self.blur_level = shape.level,
                    _ => {}
                }
            }
        }
    }

    /// Change the chosen shape and/or the text being made.
    fn edit_style(&mut self, mut edit: impl FnMut(&mut Shape), cx: &mut Context<Self>) {
        if let Some(index) = self.selected.filter(|index| *index < self.drawing.shapes.len()) {
            self.remember();
            edit(&mut self.drawing.shapes[index]);
        }
        if let Some(shape) = &mut self.current {
            edit(shape);
        }
        self.changed(cx);
    }

    fn select(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        self.selected = index;
        self.hand_drag = None;
        self.slider_remembered = false;
        if index.is_some() {
            self.sync_from_selected();
        }
        self.changed(cx);
    }

    fn hit_shape(&self, at: [f32; 2]) -> Option<usize> {
        let reach = 4. / self.view.1.max(0.01);
        self.drawing.shapes.iter().enumerate().rev().find_map(|(index, shape)| {
            shape.hits(at, reach).then_some(index)
        })
    }

    fn hit_selected_handle(&self, at: [f32; 2]) -> Option<Hit> {
        let shape = self.selected.and_then(|index| self.drawing.shapes.get(index))?;
        let reach = 9. / self.view.1.max(0.01);
        let distance = |point: [f32; 2]| (at[0] - point[0]).hypot(at[1] - point[1]);
        if distance(rotate_handle_position(shape, self.view.1)) <= reach {
            return Some(Hit::Rotate);
        }
        let mut nearest: Option<(f32, Anchor)> = None;
        for anchor in Anchor::ALL {
            let distance = distance(handle_position(shape, anchor));
            if distance <= reach && nearest.is_none_or(|(best, _)| distance < best) {
                nearest = Some((distance, anchor));
            }
        }
        nearest.map(|(_, anchor)| Hit::Resize(anchor))
    }

    fn update_hover(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.tool != Tool::Move {
            return;
        }
        let at = self.to_image_raw(position);
        let cursor = match self.hit_selected_handle(at) {
            Some(Hit::Rotate) => CursorStyle::PointingHand,
            Some(Hit::Resize(anchor)) => {
                let rotation = self
                    .selected
                    .and_then(|index| self.drawing.shapes.get(index))
                    .map_or(0., |shape| shape.rotation);
                anchor.cursor(rotation)
            }
            None if self.view.0.contains(&position) && self.hit_shape(at).is_some() => CursorStyle::OpenHand,
            None => CursorStyle::Arrow,
        };
        if cursor != self.hover_cursor {
            self.hover_cursor = cursor;
            cx.notify();
        }
    }

    fn to_image_raw(&self, position: Point<Pixels>) -> [f32; 2] {
        let (bounds, scale) = self.view;
        [
            f32::from(position.x - bounds.left()) / scale,
            f32::from(position.y - bounds.top()) / scale,
        ]
    }

    fn to_image(&self, position: Point<Pixels>) -> [f32; 2] {
        let at = self.to_image_raw(position);
        [
            at[0].clamp(0., self.size.0 as f32),
            at[1].clamp(0., self.size.1 as f32),
        ]
    }

    fn begin_text_edit(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.drawing.shapes.get(index).is_none_or(|shape| shape.tool != Tool::Text) {
            return;
        }
        self.remember();
        let shape = self.drawing.shapes.remove(index);
        self.current = Some(shape);
        self.editing_existing = true;
        self.editing_index = Some(index);
        self.selected = None;
        self.hand_drag = None;
        self.tool = Tool::Text;
        self.font_menu = false;
        self.color_menu = false;
        self.hover_cursor = CursorStyle::Arrow;
        self.changed(cx);
    }

    fn apply_hand_drag(&mut self, at: [f32; 2], cx: &mut Context<Self>) {
        let Some(drag) = self.hand_drag.as_ref() else {
            return;
        };
        let (index, kind, start, from, history) = (drag.index, drag.kind, drag.start.clone(), drag.from, drag.history);
        let updated = match kind {
            DragKind::Move => {
                let (dx, dy) = (at[0] - from[0], at[1] - from[1]);
                if dx == 0. && dy == 0. {
                    return;
                }
                let mut shape = start;
                for point in &mut shape.points {
                    point[0] += dx;
                    point[1] += dy;
                }
                shape
            }
            DragKind::Rotate { center, start_angle } => {
                let angle = (at[1] - center[1]).atan2(at[0] - center[0]);
                let rotation = normalize_angle(start.rotation + angle - start_angle);
                let mut shape = start;
                shape.rotation = rotation;
                shape
            }
            DragKind::Resize(anchor) => resized_shape(&start, anchor, at),
        };
        if !history {
            self.remember();
            if let Some(drag) = self.hand_drag.as_mut() {
                drag.history = true;
            }
        }
        if let Some(shape) = self.drawing.shapes.get_mut(index) {
            *shape = updated;
        }
        self.changed(cx);
    }

    fn slider_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.slider_drag = true;
        self.slider_remembered = false;
        self.set_level_from_x(event.position.x, cx);
    }

    fn slider_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.slider_drag && event.pressed_button == Some(MouseButton::Left) {
            self.set_level_from_x(event.position.x, cx);
        }
    }

    fn slider_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.slider_drag {
            return;
        }
        self.slider_drag = false;
        self.slider_remembered = false;
        self.persist_levels();
        cx.notify();
    }

    fn root_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.slider_drag && event.pressed_button == Some(MouseButton::Left) {
            self.set_level_from_x(event.position.x, cx);
        }
    }

    fn root_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.slider_drag {
            self.slider_up(event, window, cx);
        }
    }

    fn set_level_from_x(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(bounds) = self.slider_bounds else {
            return;
        };
        let width = f32::from(bounds.size.width);
        if width <= 0. {
            return;
        }
        let fraction = (f32::from(x - bounds.left()) / width).clamp(0., 1.);
        self.set_active_level(1. + fraction * 9., cx);
    }

    fn set_active_level(&mut self, value: f32, cx: &mut Context<Self>) {
        let value = value.clamp(1., 10.);
        match self.active_fill() {
            Fill::Mosaic => self.mosaic_level = value,
            Fill::Blur => self.blur_level = value,
            _ => return,
        }
        if let Some(index) = self.selected.filter(|index| *index < self.drawing.shapes.len()) {
            if !self.slider_remembered {
                self.remember();
                self.slider_remembered = true;
            }
            self.drawing.shapes[index].level = value;
        }
        if let Some(shape) = &mut self.current
            && matches!(shape.fill, Fill::Mosaic | Fill::Blur)
        {
            shape.level = value;
        }
        self.changed(cx);
    }

    fn persist_levels(&mut self) {
        let mut config = Config::load();
        config.pixelate_level = self.mosaic_level;
        config.blur_level = self.blur_level;
        if let Err(error) = config.save() {
            eprintln!("gnome-capt: {error:#}");
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.font_menu = false;
        self.color_menu = false;
        if self.tool == Tool::Move {
            let at = self.to_image_raw(event.position);
            if let Some(hit) = self.hit_selected_handle(at) {
                let Some(index) = self.selected else { return };
                let start = self.drawing.shapes[index].clone();
                let kind = match hit {
                    Hit::Rotate => DragKind::Rotate {
                        center: start.center(),
                        start_angle: (at[1] - start.center()[1]).atan2(at[0] - start.center()[0]),
                    },
                    Hit::Resize(anchor) => DragKind::Resize(anchor),
                };
                self.hover_cursor = match hit {
                    Hit::Rotate => CursorStyle::PointingHand,
                    Hit::Resize(anchor) => anchor.cursor(start.rotation),
                };
                self.hand_drag = Some(HandDrag { index, kind, start, from: at, history: false });
                cx.notify();
                return;
            }
            if !self.view.0.contains(&event.position) {
                self.select(None, cx);
                return;
            }
            if let Some(index) = self.hit_shape(at) {
                let was_selected = self.selected == Some(index);
                let is_text = self.drawing.shapes[index].tool == Tool::Text;
                if was_selected && is_text && event.click_count >= 2 {
                    self.begin_text_edit(index, cx);
                    return;
                }
                self.selected = Some(index);
                self.slider_remembered = false;
                self.sync_from_selected();
                let start = self.drawing.shapes[index].clone();
                self.hand_drag = Some(HandDrag { index, kind: DragKind::Move, start, from: at, history: false });
                self.hover_cursor = CursorStyle::ClosedHand;
                self.changed(cx);
            } else {
                self.select(None, cx);
                self.update_hover(event.position, cx);
            }
            return;
        }
        let was_typing = self.current.is_some();
        self.commit();
        self.changed(cx);
        // A click outside the text only finishes it.
        if (was_typing && self.tool == Tool::Text) || !self.view.0.contains(&event.position) {
            return;
        }
        let at = self.to_image(event.position);
        let mut shape = Shape::new(self.tool, at, self.color, self.width, self.font.clone(), self.font_size);
        shape.fill = if supports_fill(self.tool) { self.fill } else { Fill::Transparent };
        shape.border = true;
        if shape.fill == Fill::Mosaic || shape.fill == Fill::Blur {
            shape.border = self.border;
        }
        shape.level = match self.fill {
            Fill::Mosaic => self.mosaic_level,
            Fill::Blur => self.blur_level,
            _ => 5.,
        };
        self.current = Some(shape);
        if self.tool == Tool::Step {
            self.commit();
        }
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.slider_drag {
            return;
        }
        if self.tool == Tool::Move {
            if let Some(kind) = self.hand_drag.as_ref().map(|drag| drag.kind) {
                if event.pressed_button == Some(MouseButton::Left) {
                    let at = match kind {
                        DragKind::Move => self.to_image(event.position),
                        DragKind::Rotate { .. } | DragKind::Resize(_) => self.to_image_raw(event.position),
                    };
                    self.apply_hand_drag(at, cx);
                }
            } else {
                self.update_hover(event.position, cx);
            }
            return;
        }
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

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.slider_drag {
            return;
        }
        if self.tool == Tool::Move {
            self.hand_drag = None;
            self.update_hover(event.position, cx);
            cx.notify();
            return;
        }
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
                "c" => self.copy(window, cx),
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.replace_text_in_range(None, &text, window, cx);
                    }
                }
                _ => return,
            }
        } else if self.tool == Tool::Move {
            match key {
                "enter" if self.selected.is_some_and(|index| {
                    self.drawing.shapes.get(index).is_some_and(|shape| shape.tool == Tool::Text)
                }) => {
                    if let Some(index) = self.selected {
                        self.begin_text_edit(index, cx);
                    }
                }
                "escape" => {
                    self.selected = None;
                    self.hand_drag = None;
                    self.changed(cx);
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
        let (width, height) = (self.size.0 as f32, self.size.1 as f32);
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
        if shapes.is_empty() {
            self.base_copy = None;
            if let Some((old, _)) = self.layer.take() {
                let _ = window.drop_image(old);
            }
            return;
        }
        let needs_base = shapes.iter().any(Shape::has_effect);
        if needs_base {
            if self.base_copy.is_none() {
                self.base_copy = Some(self.base_image());
            }
        } else {
            self.base_copy = None;
        }
        match draw::render_layer(self.size.0, self.size.1, self.base_copy.as_ref(), &shapes, pixel_scale) {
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
        if self.tool == Tool::Move {
            self.paint_selection(bounds, scale, window);
        }
    }

    fn paint_selection(&self, bounds: Bounds<Pixels>, scale: f32, window: &mut Window) {
        let Some(shape) = self.selected.and_then(|index| self.drawing.shapes.get(index)) else {
            return;
        };
        let center = shape.center();
        let [_, _, w, h] = shape.bounds();
        let to_screen = |at: [f32; 2]| {
            bounds.origin + point(px(at[0] * scale), px(at[1] * scale))
        };
        let corner = |local: [f32; 2]| {
            let offset = rotate_vec(local, shape.rotation);
            to_screen([center[0] + offset[0], center[1] + offset[1]])
        };
        let corners = [
            corner([-w / 2., -h / 2.]),
            corner([w / 2., -h / 2.]),
            corner([w / 2., h / 2.]),
            corner([-w / 2., h / 2.]),
        ];
        let mut outline_path = PathBuilder::stroke(px(1.5));
        outline_path.move_to(corners[0]);
        for corner in &corners[1..] {
            outline_path.line_to(*corner);
        }
        outline_path.close();
        if let Ok(path) = outline_path.build() {
            window.paint_path(path, rgb(ACCENT));
        }
        let top = corner([0., -h / 2.]);
        let rotate_point = rotate_handle_position(shape, scale);
        let rotate_screen = to_screen(rotate_point);
        let mut connector = PathBuilder::stroke(px(1.5));
        connector.move_to(top);
        connector.line_to(rotate_screen);
        if let Ok(path) = connector.build() {
            window.paint_path(path, rgb(ACCENT));
        }
        for anchor in Anchor::ALL {
            let screen = to_screen(handle_position(shape, anchor));
            let handle = Bounds::centered_at(screen, size(px(9.), px(9.)));
            window.paint_quad(fill(handle, rgb(TEXT)).corner_radii(px(2.)));
        }
        let knob = Bounds::centered_at(rotate_screen, size(px(12.), px(12.)));
        window.paint_quad(fill(knob, rgb(ACCENT)).corner_radii(px(6.)));
    }

    fn paint_slider(&self, bounds: Bounds<Pixels>, window: &mut Window) {
        let fraction = ((self.active_level() - 1.) / 9.).clamp(0., 1.);
        let track = Bounds::new(
            point(bounds.origin.x, bounds.origin.y + bounds.size.height / 2. - px(2.)),
            size(bounds.size.width, px(4.)),
        );
        window.paint_quad(fill(track, rgb(RAISED)).corner_radii(px(2.)));
        let filled = Bounds::new(
            track.origin,
            size(px(f32::from(track.size.width) * fraction), track.size.height),
        );
        window.paint_quad(fill(filled, rgb(ACCENT)).corner_radii(px(2.)));
        let knob_start = bounds.origin.x + px(f32::from(bounds.size.width) * fraction);
        let knob = Bounds::centered_at(
            point(knob_start, bounds.origin.y + bounds.size.height / 2.),
            size(px(14.), px(14.)),
        );
        window.paint_quad(fill(knob, rgb(TEXT)).corner_radii(px(7.)));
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
                    this.edit_style(|shape| shape.font = font.clone(), cx);
                    window.focus(&this.focus, cx);
                    this.changed(cx);
                }))
        });
        deferred(
            div()
                .id("fonts")
                .absolute()
                .bottom(px(36.))
                .right_0()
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

    fn main_controls(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let active = self.active_tool();
        let show_colors = !matches!(active, Tool::Move | Tool::Crop) && self.active_border();
        let show_thickness = self.active_border()
            && matches!(
                active,
                Tool::Arrow | Tool::Line | Tool::Pen | Tool::Highlighter
                    | Tool::Rect | Tool::RoundRect | Tool::Ellipse | Tool::Step
            );
        let show_text = active == Tool::Text;
        let show_edit_text = self.tool == Tool::Move
            && self.selected.is_some_and(|index| {
                self.drawing.shapes.get(index).is_some_and(|shape| shape.tool == Tool::Text)
            });
        let show_remove_crop = self.drawing.crop.is_some();
        if !(show_colors || show_thickness || show_text || show_edit_text || show_remove_crop) {
            return None;
        }
        let mut bar = floating_group("main-controls");
        if show_colors {
            bar = bar.child(color_picker(
                "color",
                self.color,
                self.color_menu,
                cx,
                |this, _, cx| {
                    this.color_menu = !this.color_menu;
                    cx.notify();
                },
                |this, color, _, cx| {
                    this.color = color;
                    this.color_menu = false;
                    this.edit_style(|shape| shape.color = color, cx);
                },
            ));
        }
        if show_colors && (show_thickness || show_text) {
            bar = bar.child(div().w_2());
        }
        if show_thickness {
            let resize = |id: &'static str, label: &'static str, step: f32| {
                filled(id, RAISED).child(label).on_click(cx.listener(move |this, _, _, cx| {
                    let value = (this.width + step).clamp(1., 30.);
                    this.width = value;
                    this.edit_style(|shape| shape.width = value, cx);
                }))
            };
            bar = bar
                .child("Thickness")
                .child(resize("smaller", "−", -1.))
                .child(format!("{}", self.width))
                .child(resize("larger", "+", 1.));
        }
        if show_text {
            let resize = |id: &'static str, label: &'static str, step: f32| {
                filled(id, RAISED).child(label).on_click(cx.listener(move |this, _, _, cx| {
                    let value = (this.font_size + step * 4.).clamp(8., 200.);
                    this.font_size = value;
                    this.edit_style(|shape| shape.font_size = value, cx);
                }))
            };
            bar = bar
                .child("Font size")
                .child(resize("smaller", "−", -1.))
                .child(format!("{}", self.font_size))
                .child(resize("larger", "+", 1.))
                .child(div().w_2())
                .child(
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
                );
        }
        if show_edit_text {
            bar = bar.child(filled("edit-text", RAISED).child("Edit text").on_click(cx.listener(
                |this, _, window, cx| {
                    if let Some(index) = this.selected {
                        this.begin_text_edit(index, cx);
                        window.focus(&this.focus, cx);
                    }
                },
            )));
        }
        if show_remove_crop {
            bar = bar.child(filled("reset-crop", RAISED).child("Remove crop").on_click(cx.listener(
                |this, _, _, cx| {
                    this.remember();
                    this.drawing.crop = None;
                    this.changed(cx);
                },
            )));
        }
        Some(bar)
    }

    fn fill_controls(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let active = self.active_tool();
        if !supports_fill(active) {
            return None;
        }
        let (outline, solid) = filled_shape_icon(active);
        let fill = self.active_fill();
        let level = self.active_level();
        let entity = cx.entity();
        let track = canvas(
            {
                let entity = entity.clone();
                move |bounds, _, cx| {
                    entity.update(cx, |this, _| this.slider_bounds = Some(bounds));
                }
            },
            move |bounds, _, window, cx| {
                entity.update(cx, |this, _| this.paint_slider(bounds, window));
            },
        )
        .size_full();
        let option = |icon: &'static str, tip: &'static str, value: Fill, cx: &mut Context<Self>| {
            icon_button(icon, tip, fill == value).on_click(cx.listener(move |this, _, _, cx| {
                this.set_fill(value, cx);
            }))
        };
        let mut bar = floating_group("fill-controls")
            .child(option(outline, "Transparent inside", Fill::Transparent, cx))
            .child(option(solid, "Solid inside", Fill::Solid, cx))
            .child(option("pixelate", "Mosaic inside", Fill::Mosaic, cx))
            .child(option("blur", "Blur inside", Fill::Blur, cx));
        if matches!(fill, Fill::Mosaic | Fill::Blur) {
            let bordered = self.active_border();
            bar = bar
                .child(div().w_2())
                .child(
                    icon_button(
                        if bordered { "border" } else { "no-border" },
                        if bordered { "Border" } else { "No border" },
                        bordered,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let border = !this.active_border();
                        this.set_border(border, cx);
                    })),
                );
            let label = if fill == Fill::Blur { "Blur" } else { "Mosaic" };
            bar = bar
                .child(div().w_2())
                .child(label)
                .child(
                    div()
                        .id("level-track")
                        .relative()
                        .w(px(180.))
                        .h(px(20.))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, cx.listener(Self::slider_down))
                        .on_mouse_move(cx.listener(Self::slider_move))
                        .on_mouse_up(MouseButton::Left, cx.listener(Self::slider_up))
                        .on_mouse_up_out(MouseButton::Left, cx.listener(Self::slider_up))
                        .child(track),
                )
                .child(div().w(px(24.)).child(format!("{}", level.round())));
        }
        Some(bar)
    }

    fn floating_controls(&self, cx: &mut Context<Self>) -> Div {
        let mut groups: Vec<AnyElement> = Vec::new();
        if let Some(bar) = self.main_controls(cx) {
            groups.push(bar.into_any_element());
        }
        if let Some(bar) = self.fill_controls(cx) {
            groups.push(bar.into_any_element());
        }
        if let Some(error) = &self.error {
            groups.push(
                div()
                    .id("annotation-error")
                    .occlude()
                    .px_3()
                    .py_1()
                    .rounded_xl()
                    .bg(rgb(PANEL))
                    .text_color(rgb(0xff7b63))
                    .child(error.clone())
                    .into_any_element(),
            );
        }
        div()
            .absolute()
            .bottom(px(14.))
            .left_0()
            .right_0()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap_2()
            .children(groups)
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
                    if tool != this.tool {
                        this.selected = None;
                        this.hand_drag = None;
                        this.slider_remembered = false;
                    }
                    this.tool = tool;
                    this.hover_cursor = CursorStyle::Arrow;
                    this.font_menu = false;
                    this.color_menu = false;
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
        let floating = self.floating_controls(cx);
        let canvas_cursor = if self.tool == Tool::Move {
            self.hover_cursor
        } else if self.tool == Tool::Text {
            CursorStyle::IBeam
        } else {
            CursorStyle::Crosshair
        };

        div()
            .id("editor")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(0x1d1d20))
            .text_color(rgb(TEXT))
            .text_sm()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_move(cx.listener(Self::root_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::root_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::root_mouse_up))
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
                        no_drag(button("copy", false))
                            .px_3()
                            .child("Copy")
                            .aria_label("Copy to clipboard")
                            .tooltip(|_, cx| tip_view("Copy to clipboard (Ctrl+C)", cx))
                            .on_click(cx.listener(|this, _, window, cx| this.copy(window, cx))),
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
            .child(
                div()
                    .id("canvas")
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .cursor(canvas_cursor)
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
            .child(floating)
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
    use super::{Anchor, resized_shape};
    use crate::draw::{Shape, Tool};
    use gpui::CursorStyle;

    #[test]
    fn utf16_offsets_become_byte_offsets() {
        let text = "aế😀b";
        let offsets: Vec<_> = [0, 1, 2, 4, 5, 9].map(|n| super::byte_offset(text, n)).into();
        assert_eq!(offsets, [0, 1, 4, 8, 9, 9]);
    }

    #[test]
    fn resizing_keeps_the_opposite_side() {
        let shape = Shape::new(Tool::Rect, [10., 20.], 0xff0000, 4., "sans".into(), 30.);
        let mut shape = Shape { points: vec![[10., 20.], [50., 60.]], ..shape };
        let resized = resized_shape(&shape, Anchor::SE, [70., 80.]);
        assert_eq!(resized.bounds(), [8., 18., 62., 62.]);
        shape.rotation = std::f32::consts::FRAC_PI_2;
        let resized = resized_shape(&shape, Anchor::SE, [40., 100.]);
        let center = resized.center();
        let [_, _, w, h] = resized.bounds();
        let corner = |offset: [f32; 2]| {
            let [dx, dy] = super::rotate_vec(offset, resized.rotation);
            [center[0] + dx, center[1] + dy]
        };
        let nw = corner([-w / 2., -h / 2.]);
        let se = corner([w / 2., h / 2.]);
        assert!((nw[0] - 52.).abs() < 0.01 && (nw[1] - 18.).abs() < 0.01, "{nw:?}");
        assert!((se[0] - 40.).abs() < 0.01 && (se[1] - 100.).abs() < 0.01, "{se:?}");
    }

    #[test]
    fn cursor_follows_the_rotated_handle() {
        assert_eq!(Anchor::E.cursor(0.), CursorStyle::ResizeLeftRight);
        assert_eq!(Anchor::E.cursor(std::f32::consts::FRAC_PI_2), CursorStyle::ResizeUpDown);
        assert_eq!(Anchor::SE.cursor(0.), CursorStyle::ResizeUpLeftDownRight);
    }
}
