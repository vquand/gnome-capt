//! Annotations. The preview and the saved file go through the same `render`.

use crate::config::Config;
use anyhow::{Context as _, Result};
use image::{Rgba, RgbaImage};
use resvg::{tiny_skia, usvg};
use std::collections::HashMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tool {
    Move,
    Crop,
    Arrow,
    Line,
    Pen,
    Highlighter,
    Rect,
    RoundRect,
    Ellipse,
    Text,
    Step,
}

/// What fills the inside of an area shape.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fill {
    Transparent,
    Solid,
    Mosaic,
    Blur,
}

/// All coordinates are image pixels.
#[derive(Clone, Debug)]
pub struct Shape {
    pub tool: Tool,
    pub points: Vec<[f32; 2]>,
    pub color: u32,
    pub width: f32,
    pub text: String,
    pub font: String,
    pub font_size: f32,
    /// How the inside of an area shape is filled.
    pub fill: Fill,
    /// Whether the shape keeps its outline. Only mosaic and blur fills can drop it.
    pub border: bool,
    /// Clockwise radians around the centre of `bounds`.
    pub rotation: f32,
    /// Strength of pixelate or blur, from 1 to 10.
    pub level: f32,
}

impl Shape {
    pub fn new(tool: Tool, at: [f32; 2], color: u32, width: f32, font: String, font_size: f32) -> Self {
        Self {
            tool,
            points: vec![at],
            color,
            width,
            text: String::new(),
            font,
            font_size,
            fill: Fill::Transparent,
            border: true,
            rotation: 0.,
            level: 5.,
        }
    }

    /// `[x, y, width, height]` between the first and the last point.
    pub fn rect(&self) -> [f32; 4] {
        let (a, b) = (self.points[0], self.points[self.points.len() - 1]);
        [a[0].min(b[0]), a[1].min(b[1]), (a[0] - b[0]).abs(), (a[1] - b[1]).abs()]
    }

    /// How far the visible stroke reaches outside the stored points.
    pub fn stroke_margin(&self) -> f32 {
        if self.has_effect() && !self.border {
            return 0.;
        }
        match self.tool {
            Tool::Line | Tool::Pen | Tool::Rect | Tool::RoundRect | Tool::Ellipse => self.width / 2.,
            Tool::Arrow => self.width * 2. + 3.,
            Tool::Highlighter => self.width * 2.5,
            _ => 0.,
        }
    }

    /// The whole shape in image pixels, before rotation, including its stroke.
    pub fn bounds(&self) -> [f32; 4] {
        if self.tool == Tool::Text {
            let [x, y] = self.points[0];
            let lines = self.text.split('\n').count().max(1) as f32;
            let width = text_width(&self.text, &self.font, self.font_size);
            return [x, y, width, lines * self.font_size * 1.25];
        }
        if self.tool == Tool::Step {
            let [x, y] = self.points[0];
            let radius = 10. + self.width * 2.;
            return [x - radius, y - radius, radius * 2., radius * 2.];
        }
        let first = self.points[0];
        let (mut min, mut max) = (first, first);
        for point in &self.points {
            min[0] = min[0].min(point[0]);
            min[1] = min[1].min(point[1]);
            max[0] = max[0].max(point[0]);
            max[1] = max[1].max(point[1]);
        }
        let margin = self.stroke_margin();
        [
            min[0] - margin,
            min[1] - margin,
            max[0] - min[0] + margin * 2.,
            max[1] - min[1] + margin * 2.,
        ]
    }

    pub fn center(&self) -> [f32; 2] {
        let [x, y, w, h] = self.bounds();
        [x + w / 2., y + h / 2.]
    }

    /// Whether `point` touches the shape, with `reach` extra image pixels around its edges.
    pub fn hits(&self, point: [f32; 2], reach: f32) -> bool {
        let center = self.center();
        let local = rotate_point(point, center, -self.rotation);
        let [x, y, w, h] = self.bounds();
        match self.tool {
            Tool::Move | Tool::Crop => false,
            Tool::Rect | Tool::RoundRect | Tool::Text => {
                local[0] >= x - reach
                    && local[0] <= x + w + reach
                    && local[1] >= y - reach
                    && local[1] <= y + h + reach
            }
            Tool::Ellipse => {
                let rx = w / 2. + reach;
                let ry = h / 2. + reach;
                if rx <= 0. || ry <= 0. {
                    return false;
                }
                let dx = (local[0] - center[0]) / rx;
                let dy = (local[1] - center[1]) / ry;
                dx * dx + dy * dy <= 1.
            }
            Tool::Line => {
                let a = self.points[0];
                let b = self.points[self.points.len() - 1];
                distance_to_segment(local, a, b) <= self.width / 2. + reach
            }
            Tool::Arrow => {
                let a = self.points[0];
                let b = self.points[self.points.len() - 1];
                let (p1, p2, tip) = arrow_head(a, b, self.width);
                distance_to_segment(local, a, b) <= self.width / 2. + reach
                    || inside_triangle(local, p1, p2, tip)
                    || [
                        (p1, p2),
                        (p1, tip),
                        (p2, tip),
                    ]
                    .into_iter()
                    .any(|(first, second)| distance_to_segment(local, first, second) <= reach)
            }
            Tool::Pen | Tool::Highlighter => {
                let width = if self.tool == Tool::Pen { self.width } else { self.width * 5. };
                self.points.windows(2).any(|pair| {
                    distance_to_segment(local, pair[0], pair[1]) <= width / 2. + reach
                })
            }
            Tool::Step => {
                let pivot = self.points[0];
                let radius = 10. + self.width * 2.;
                (local[0] - pivot[0]).hypot(local[1] - pivot[1]) <= radius + reach
            }
        }
    }

    /// False for an accidental click with a drag tool, and for blank text.
    pub fn is_visible(&self) -> bool {
        match self.tool {
            Tool::Move => false,
            Tool::Text => !self.text.trim().is_empty(),
            Tool::Step => true,
            Tool::Pen | Tool::Highlighter => self.points.len() > 1,
            _ => self.rect()[2].max(self.rect()[3]) >= 3.,
        }
    }

    /// Whether the shape fills its inside with mosaic or blur.
    pub fn has_effect(&self) -> bool {
        matches!(self.fill, Fill::Mosaic | Fill::Blur)
            && matches!(self.tool, Tool::Rect | Tool::RoundRect | Tool::Ellipse)
    }

    fn svg(&self, step: usize, out: &mut String) {
        let [x, y, w, h] = self.rect();
        let color = format!("#{:06x}", self.color);
        let width = self.width;
        let solid = self.fill == Fill::Solid && matches!(self.tool, Tool::Rect | Tool::RoundRect | Tool::Ellipse);
        let fill = if solid { format!("fill='{color}'") } else { "fill='none'".into() };
        let border = self.border || !self.has_effect();
        let stroke = if border {
            format!(
                "{fill} stroke='{color}' stroke-width='{width}' stroke-linejoin='round' stroke-linecap='round'"
            )
        } else {
            format!("{fill} stroke='none'")
        };
        let rotated = self.rotation.abs() > 1e-5;
        if rotated {
            let [cx, cy] = self.center();
            let _ = write!(out, "<g transform='rotate({} {cx} {cy})'>", self.rotation.to_degrees());
        }
        let _ = match self.tool {
            Tool::Move | Tool::Crop => Ok(()),
            Tool::Line => {
                let ([ax, ay], [bx, by]) = (self.points[0], self.points[self.points.len() - 1]);
                write!(out, "<line x1='{ax}' y1='{ay}' x2='{bx}' y2='{by}' {stroke}/>")
            }
            Tool::Arrow => {
                let a = self.points[0];
                let b = self.points[self.points.len() - 1];
                let (p1, p2, tip) = arrow_head(a, b, width);
                let base = [(p1[0] + p2[0]) / 2., (p1[1] + p2[1]) / 2.];
                write!(
                    out,
                    "<line x1='{}' y1='{}' x2='{}' y2='{}' {stroke}/>\
                     <polygon points='{},{},{},{},{},{}' fill='{color}'/>",
                    a[0], a[1], base[0], base[1],
                    p1[0], p1[1], tip[0], tip[1], p2[0], p2[1]
                )
            }
            Tool::Pen | Tool::Highlighter => {
                let points: Vec<_> = self.points.iter().map(|[x, y]| format!("{x},{y}")).collect();
                let (width, opacity) =
                    if self.tool == Tool::Pen { (width, 1.) } else { (width * 5., 0.4) };
                write!(
                    out,
                    "<polyline points='{}' fill='none' stroke='{color}' stroke-width='{width}' \
                     stroke-opacity='{opacity}' stroke-linejoin='round' stroke-linecap='round'/>",
                    points.join(" ")
                )
            }
            Tool::Rect | Tool::RoundRect => {
                let radius = if self.tool == Tool::Rect { 0. } else { (w.min(h) / 4.).min(24.) };
                write!(out, "<rect x='{x}' y='{y}' width='{w}' height='{h}' rx='{radius}' {stroke}/>")
            }
            Tool::Ellipse => write!(
                out,
                "<ellipse cx='{}' cy='{}' rx='{}' ry='{}' {stroke}/>",
                x + w / 2., y + h / 2., w / 2., h / 2.
            ),
            Tool::Text => self.text.split('\n').enumerate().try_for_each(|(i, line)| {
                write!(
                    out,
                    "<text x='{x}' y='{}' font-family='\"{}\"' font-size='{}' fill='{color}' xml:space='preserve'>{}</text>",
                    y + self.font_size * (1. + 1.25 * i as f32),
                    escape(&self.font), self.font_size, escape(line)
                )
            }),
            Tool::Step => {
                let radius = 10. + width * 2.;
                let ink = if luminance(self.color) > 0.6 { "#000" } else { "#fff" };
                write!(
                    out,
                    "<circle cx='{x}' cy='{y}' r='{radius}' fill='{color}'/>\
                     <text x='{x}' y='{}' font-family='sans-serif' font-weight='bold' font-size='{}' \
                     fill='{ink}' text-anchor='middle'>{step}</text>",
                    y + radius * 0.42, radius * 1.2
                )
            }
        };
        if rotated {
            out.push_str("</g>");
        }
    }
}

pub fn rotate_point(point: [f32; 2], center: [f32; 2], angle: f32) -> [f32; 2] {
    let (sin, cos) = angle.sin_cos();
    let x = point[0] - center[0];
    let y = point[1] - center[1];
    [center[0] + x * cos - y * sin, center[1] + x * sin + y * cos]
}

fn distance_to_segment(point: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let length = dx * dx + dy * dy;
    if length <= f32::EPSILON {
        return (point[0] - a[0]).hypot(point[1] - a[1]);
    }
    let t = (((point[0] - a[0]) * dx + (point[1] - a[1]) * dy) / length).clamp(0., 1.);
    (point[0] - (a[0] + t * dx)).hypot(point[1] - (a[1] + t * dy))
}

/// The two base corners and the tip of an arrowhead at `b`.
fn arrow_head(a: [f32; 2], b: [f32; 2], width: f32) -> ([f32; 2], [f32; 2], [f32; 2]) {
    let ([ax, ay], [bx, by]) = (a, b);
    let length = (bx - ax).hypot(by - ay).max(0.1);
    let (ux, uy) = ((bx - ax) / length, (by - ay) / length);
    let head = (width * 4. + 6.).min(length);
    let (cx, cy) = (bx - ux * head, by - uy * head);
    let (px, py) = (-uy * head * 0.5, ux * head * 0.5);
    ([cx + px, cy + py], [cx - px, cy - py], b)
}

fn inside_triangle(point: [f32; 2], a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> bool {
    let cross = |p: [f32; 2], q: [f32; 2], r: [f32; 2]| {
        (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
    };
    let (d1, d2, d3) = (cross(a, b, point), cross(b, c, point), cross(c, a, point));
    let negative = d1 < 0. || d2 < 0. || d3 < 0.;
    let positive = d1 > 0. || d2 > 0. || d3 > 0.;
    !(negative && positive)
}

fn luminance(color: u32) -> f32 {
    let [_, r, g, b] = color.to_be_bytes().map(|c| c as f32 / 255.);
    0.3 * r + 0.59 * g + 0.11 * b
}

fn escape(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '<' => "&lt;".into(),
            '&' => "&amp;".into(),
            '\'' => "&apos;".into(),
            '"' => "&quot;".into(),
            _ => c.to_string(),
        })
        .collect()
}

type WidthKey = (String, String, u32);

/// Width of the widest line, in image pixels, measured with the same fonts as `render`.
fn text_width(text: &str, font: &str, font_size: f32) -> f32 {
    static WIDTHS: OnceLock<Mutex<HashMap<WidthKey, f32>>> = OnceLock::new();
    let key = (text.to_string(), font.to_string(), font_size.to_bits());
    let cache = WIDTHS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(width) = cache.lock().ok().and_then(|cache| cache.get(&key).copied()) {
        return width;
    }
    let mut body = String::new();
    for line in text.split('\n') {
        let _ = write!(
            body,
            "<text x='0' y='0' font-family='\"{}\"' font-size='{font_size}' xml:space='preserve'>{}</text>",
            escape(font),
            escape(line)
        );
    }
    let svg = format!("<svg xmlns='http://www.w3.org/2000/svg' width='1' height='1'>{body}</svg>");
    let measured = usvg::Tree::from_str(&svg, &svg_options())
        .ok()
        .map(|tree| {
            let bounds = tree.root().abs_bounding_box();
            bounds.right() - bounds.left()
        })
        .filter(|width| *width > 0.);
    let width = measured.unwrap_or_else(|| {
        let chars = text.split('\n').map(|line| line.chars().count()).max().unwrap_or(0).max(1);
        chars as f32 * font_size * 0.6
    });
    if let Ok(mut cache) = cache.lock() {
        cache.insert(key, width);
    }
    width
}

fn fonts() -> Arc<usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut fonts = usvg::fontdb::Database::new();
            fonts.load_system_fonts();
            // fontdb maps "sans-serif" to Arial, which most Linux systems lack.
            let sans = ["Adwaita Sans", "Cantarell", "Noto Sans", "DejaVu Sans"].into_iter().find(|name| {
                fonts.faces().any(|face| face.families.iter().any(|(family, _)| family == *name))
            });
            if let Some(name) = sans {
                fonts.set_sans_serif_family(name);
            }
            // Text with an unknown font falls back to Serif, so it must resolve too.
            let serif = ["DejaVu Serif", "Noto Serif", "Liberation Serif"].into_iter().find(|name| {
                fonts.faces().any(|face| face.families.iter().any(|(family, _)| family == *name))
            }).or(sans);
            if let Some(name) = serif {
                fonts.set_serif_family(name);
            }
            Arc::new(fonts)
        })
        .clone()
}

fn svg_options() -> usvg::Options<'static> {
    let fontdb = fonts();
    let font_family = fontdb.family_name(&usvg::fontdb::Family::SansSerif).to_string();
    usvg::Options { fontdb, font_family, ..Default::default() }
}

/// The annotations alone, on a transparent canvas, `scale` times the image size.
pub fn render(base: &RgbaImage, shapes: &[Shape], scale: f32) -> Result<tiny_skia::Pixmap> {
    render_layer(base.width(), base.height(), Some(base), shapes, scale)
}

/// Draw the annotations on a transparent layer. The base image is only needed for mosaic and blur.
pub fn render_layer(
    width: u32,
    height: u32,
    base: Option<&RgbaImage>,
    shapes: &[Shape],
    scale: f32,
) -> Result<tiny_skia::Pixmap> {
    let size = |length: u32| ((length as f32 * scale).round() as u32).max(1);
    let mut canvas = tiny_skia::Pixmap::new(size(width), size(height))
        .context("image is too large")?;
    let transform = tiny_skia::Transform::from_scale(scale, scale);

    if let Some(base) = base {
        for shape in shapes.iter().filter(|shape| shape.has_effect()) {
            apply_effect(base, shape, &mut canvas, transform);
        }
    }

    let mut svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='{height}'>"
    );
    let mut step = 0;
    for shape in shapes {
        step += (shape.tool == Tool::Step) as usize;
        shape.svg(step, &mut svg);
    }
    svg.push_str("</svg>");
    let tree = usvg::Tree::from_str(&svg, &svg_options()).context("cannot draw annotations")?;
    resvg::render(&tree, transform, &mut canvas.as_mut());
    Ok(canvas)
}

/// Cover the shape with opaque blocks, or blur what is under it.
fn apply_effect(base: &RgbaImage, shape: &Shape, canvas: &mut tiny_skia::Pixmap, transform: tiny_skia::Transform) {
    let [x, y, w, h] = shape.rect();
    if w <= 0. || h <= 0. {
        return;
    }
    let center = [x + w / 2., y + h / 2.];
    let corners = [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
        .map(|point| rotate_point(point, center, shape.rotation));
    let min_x = corners.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min).floor().max(0.);
    let min_y = corners.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min).floor().max(0.);
    let max_x = corners.iter().map(|p| p[0]).fold(f32::NEG_INFINITY, f32::max).ceil().min(base.width() as f32);
    let max_y = corners.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max).ceil().min(base.height() as f32);
    if max_x <= min_x || max_y <= min_y {
        return;
    }
    let (left, top, right, bottom) = (min_x as u32, min_y as u32, max_x as u32, max_y as u32);
    let (width, height) = (right - left, bottom - top);
    let Some(mut layer) = tiny_skia::Pixmap::new(width, height) else {
        return;
    };
    let data = layer.data_mut();
    let (sin, cos) = (-shape.rotation).sin_cos();
    let inside = |px: u32, py: u32| -> Option<[f32; 2]> {
        let dx = px as f32 + 0.5 - center[0];
        let dy = py as f32 + 0.5 - center[1];
        let lx = center[0] + dx * cos - dy * sin;
        let ly = center[1] + dx * sin + dy * cos;
        let inside_shape = lx >= x && lx < x + w && ly >= y && ly < y + h && match shape.tool {
            Tool::Ellipse => {
                let ex = (lx - center[0]) / (w / 2.);
                let ey = (ly - center[1]) / (h / 2.);
                ex * ex + ey * ey <= 1.
            }
            Tool::RoundRect => {
                let radius = (w.min(h) / 4.).min(24.);
                let nx = lx.clamp(x + radius, x + w - radius);
                let ny = ly.clamp(y + radius, y + h - radius);
                (lx - nx).powi(2) + (ly - ny).powi(2) <= radius * radius
            }
            _ => true,
        };
        inside_shape.then_some([lx, ly])
    };
    match shape.fill {
        Fill::Mosaic => {
            let level = shape.level.clamp(1., 10.);
            let cell = (w.min(h) / 6.).clamp(8., 48.);
            let block = (cell * level / 5.).clamp(2., 160.);
            let cols = ((w / block).ceil() as usize).max(1);
            let rows = ((h / block).ceil() as usize).max(1);
            let mut sums = vec![[0u32; 4]; cols * rows];
            let mut cells = vec![-1i32; (width * height) as usize];
            for py in top..bottom {
                for px in left..right {
                    let Some([lx, ly]) = inside(px, py) else { continue };
                    let col = (((lx - x) / block).floor() as usize).min(cols - 1);
                    let row = (((ly - y) / block).floor() as usize).min(rows - 1);
                    let cell = row * cols + col;
                    cells[((py - top) * width + px - left) as usize] = cell as i32;
                    let pixel = base.get_pixel(px, py);
                    for channel in 0..3 {
                        sums[cell][channel] += pixel[channel] as u32;
                    }
                    sums[cell][3] += 1;
                }
            }
            for py in top..bottom {
                for px in left..right {
                    let cell = cells[((py - top) * width + px - left) as usize];
                    if cell < 0 {
                        continue;
                    }
                    let sum = sums[cell as usize];
                    if sum[3] == 0 {
                        continue;
                    }
                    let color = [
                        (sum[0] / sum[3]) as u8,
                        (sum[1] / sum[3]) as u8,
                        (sum[2] / sum[3]) as u8,
                        255,
                    ];
                    let i = (((py - top) * width + px - left) * 4) as usize;
                    data[i..i + 4].copy_from_slice(&color);
                }
            }
        }
        Fill::Blur => {
            let sigma = (shape.level.clamp(1., 10.) * 1.2).max(0.5);
            let pad = (sigma * 3.).ceil() as u32;
            let crop_left = left.saturating_sub(pad);
            let crop_top = top.saturating_sub(pad);
            let crop_right = (right + pad).min(base.width());
            let crop_bottom = (bottom + pad).min(base.height());
            let crop = image::imageops::crop_imm(
                base,
                crop_left,
                crop_top,
                crop_right - crop_left,
                crop_bottom - crop_top,
            )
            .to_image();
            let blurred = image::imageops::fast_blur(&crop, sigma);
            for py in top..bottom {
                for px in left..right {
                    if inside(px, py).is_none() {
                        continue;
                    }
                    let pixel = blurred.get_pixel(px - crop_left, py - crop_top);
                    let color = [pixel[0], pixel[1], pixel[2], 255];
                    let i = (((py - top) * width + px - left) * 4) as usize;
                    data[i..i + 4].copy_from_slice(&color);
                }
            }
        }
        _ => return,
    }
    canvas.draw_pixmap(
        left as i32,
        top as i32,
        layer.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        transform,
        None,
    );
}

/// The final image: base, annotations, then crop.
pub fn flatten(base: &RgbaImage, shapes: &[Shape], crop: Option<[f32; 4]>) -> Result<RgbaImage> {
    let mut result = base.clone();
    if !shapes.is_empty() {
        let layer = render(base, shapes, 1.)?;
        for (under, over) in result.pixels_mut().zip(layer.pixels()) {
            if over.alpha() > 0 {
                let over = over.demultiply();
                image::Pixel::blend(under, &Rgba([over.red(), over.green(), over.blue(), over.alpha()]));
            }
        }
    }
    Ok(match crop {
        Some(rect) => crop_image(&result, rect),
        None => result,
    })
}

pub fn crop_image(image: &RgbaImage, [x, y, w, h]: [f32; 4]) -> RgbaImage {
    let (left, top) = (x.max(0.).round() as u32, y.max(0.).round() as u32);
    let left = left.min(image.width().saturating_sub(1));
    let top = top.min(image.height().saturating_sub(1));
    let right = ((x + w).round() as u32).clamp(left + 1, image.width().max(left + 1));
    let bottom = ((y + h).round() as u32).clamp(top + 1, image.height().max(top + 1));
    image::imageops::crop_imm(image, left, top, right - left, bottom - top).to_image()
}

/// Into the chosen folder, or the default one if that fails, for example on an
/// unplugged drive. The moment on the screen may not come back.
pub fn save_screenshot(image: &RgbaImage) -> Result<PathBuf> {
    let save_to = |config: Config| {
        let path = config.image.new_file("Screenshot From")?;
        save(image, &path)?;
        Ok(path)
    };
    save_to(Config::load()).or_else(|error: anyhow::Error| {
        eprintln!("gnome-capt: {error:#}");
        save_to(Config::default())
    })
}

pub fn save(image: &RgbaImage, path: &Path) -> Result<()> {
    let encode = || -> Result<Vec<u8>> {
        // In memory first: the encoders hide write errors, such as a full disk.
        let mut bytes = std::io::Cursor::new(Vec::new());
        let format = image::ImageFormat::from_path(path)?;
        if format == image::ImageFormat::Jpeg {
            // JPEG has no transparency: put rounded window corners on white.
            let mut flat = RgbaImage::from_pixel(image.width(), image.height(), Rgba([255; 4]));
            image::imageops::overlay(&mut flat, image, 0, 0);
            let rgb = image::DynamicImage::ImageRgba8(flat).to_rgb8();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 92).encode_image(&rgb)?;
        } else {
            image.write_to(&mut bytes, format)?;
        }
        Ok(bytes.into_inner())
    };
    encode()
        .and_then(|bytes| {
            std::fs::write(path, bytes).inspect_err(|_| {
                let _ = std::fs::remove_file(path);
            })?;
            Ok(())
        })
        .with_context(|| format!("cannot save {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(tool: Tool, points: &[[f32; 2]]) -> Shape {
        Shape {
            tool,
            points: points.to_vec(),
            color: 0xff0000,
            width: 4.,
            text: "a<b & 'c'".into(),
            font: "it's".into(),
            font_size: 30.,
            fill: Fill::Transparent,
            border: true,
            rotation: 0.,
            level: 5.,
        }
    }

    #[test]
    fn every_tool_draws_and_stays_in_place() {
        let base = RgbaImage::from_pixel(200, 200, Rgba([255; 4]));
        for tool in [
            Tool::Arrow, Tool::Line, Tool::Pen, Tool::Highlighter, Tool::Rect, Tool::RoundRect,
            Tool::Ellipse, Tool::Text, Tool::Step,
        ] {
            let result = flatten(&base, &[shape(tool, &[[60., 60.], [120., 120.]])], None).unwrap();
            assert_ne!(result, base, "{tool:?} drew nothing");
            assert_eq!(result.get_pixel(5, 5), &Rgba([255; 4]), "{tool:?} drew outside");
        }
    }

    #[test]
    fn mosaic_hides_detail_only_inside() {
        let base = RgbaImage::from_fn(100, 100, |x, _| Rgba([(x % 2 * 255) as u8, 0, 0, 255]));
        let mut mosaic = shape(Tool::Rect, &[[20., 20.], [80., 80.]]);
        mosaic.fill = Fill::Mosaic;
        let result = flatten(&base, &[mosaic], None).unwrap();
        assert_eq!(result.get_pixel(40, 40), result.get_pixel(41, 40));
        assert_eq!(result.get_pixel(5, 5), base.get_pixel(5, 5));
        assert_eq!(result.get_pixel(90, 90), base.get_pixel(90, 90));
    }

    #[test]
    fn ellipse_effect_stays_inside_the_ellipse() {
        let base = RgbaImage::from_fn(100, 100, |x, _| Rgba([(x % 2 * 255) as u8, 0, 0, 255]));
        let mut mosaic = shape(Tool::Ellipse, &[[10., 10.], [90., 90.]]);
        mosaic.fill = Fill::Mosaic;
        let result = flatten(&base, &[mosaic], None).unwrap();
        assert_eq!(result.get_pixel(50, 50), result.get_pixel(51, 50));
        assert_eq!(result.get_pixel(12, 12), base.get_pixel(12, 12));
    }

    #[test]
    fn solid_shapes_fill_their_inside() {
        let base = RgbaImage::from_pixel(100, 100, Rgba([255; 4]));
        for tool in [Tool::Rect, Tool::RoundRect, Tool::Ellipse] {
            let mut outlined = shape(tool, &[[20., 20.], [80., 80.]]);
            let result = flatten(&base, &[outlined.clone()], None).unwrap();
            assert_eq!(result.get_pixel(50, 50), &Rgba([255; 4]), "{tool:?} was filled");
            outlined.fill = Fill::Solid;
            let result = flatten(&base, &[outlined], None).unwrap();
            assert_eq!(result.get_pixel(50, 50), &Rgba([0xff, 0, 0, 255]), "{tool:?} was not filled");
        }
    }

    #[test]
    fn blur_and_levels_change_the_effect() {
        let edge = RgbaImage::from_fn(100, 100, |x, _| {
            if x < 50 { Rgba([0, 0, 0, 255]) } else { Rgba([255, 255, 255, 255]) }
        });
        let mut blur = shape(Tool::Rect, &[[20., 20.], [80., 80.]]);
        blur.fill = Fill::Blur;
        let result = flatten(&edge, &[blur.clone()], None).unwrap();
        assert_ne!(result.get_pixel(48, 40), edge.get_pixel(48, 40));
        assert_eq!(result.get_pixel(5, 5), edge.get_pixel(5, 5));
        assert_eq!(result.get_pixel(90, 90), edge.get_pixel(90, 90));
        blur.level = 10.;
        let more = flatten(&edge, &[blur], None).unwrap();
        assert_ne!(result.get_pixel(48, 40), more.get_pixel(48, 40));
        let gradient = RgbaImage::from_fn(100, 100, |x, _| Rgba([(x * 2) as u8, 0, 0, 255]));
        let mut mosaic = shape(Tool::Rect, &[[20., 20.], [80., 80.]]);
        mosaic.fill = Fill::Mosaic;
        let fine = flatten(&gradient, &[mosaic.clone()], None).unwrap();
        mosaic.level = 10.;
        let coarse = flatten(&gradient, &[mosaic], None).unwrap();
        assert_ne!(fine.get_pixel(40, 40), coarse.get_pixel(40, 40));
    }

    #[test]
    fn rotated_shapes_stay_near_their_centre() {
        let base = RgbaImage::from_pixel(200, 200, Rgba([255; 4]));
        let mut rect = shape(Tool::Rect, &[[80., 90.], [120., 110.]]);
        rect.rotation = std::f32::consts::FRAC_PI_2;
        let result = flatten(&base, &[rect], None).unwrap();
        assert_ne!(result.get_pixel(110, 100), base.get_pixel(110, 100));
        assert_ne!(result.get_pixel(90, 100), base.get_pixel(90, 100));
        assert_eq!(result.get_pixel(100, 100), base.get_pixel(100, 100));
        assert_eq!(result.get_pixel(80, 70), base.get_pixel(80, 70));
    }

    #[test]
    fn a_full_disk_is_an_error() {
        let dir = std::env::temp_dir().join(format!("gnome-capt-full-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for format in ["png", "jpg", "webp"] {
            let path = dir.join(format!("a.{format}"));
            save(&RgbaImage::new(20, 20), &path).unwrap();
            assert_eq!(image::open(&path).unwrap().width(), 20);
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("/dev/full", &path).unwrap();
            assert!(save(&RgbaImage::new(20, 20), &path).is_err(), "{format}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_width_follows_the_glyphs() {
        let mut wide = shape(Tool::Text, &[[10., 10.]]);
        wide.text = "WWWW".into();
        let mut narrow = shape(Tool::Text, &[[10., 10.]]);
        narrow.text = "iiii".into();
        assert!(wide.bounds()[2] > narrow.bounds()[2] * 1.5);
    }

    #[test]
    fn thick_strokes_and_arrowheads_are_clickable() {
        let mut outline = shape(Tool::Rect, &[[40., 40.], [100., 100.]]);
        outline.width = 20.;
        assert!(outline.hits([32., 70.], 0.));
        let arrow = shape(Tool::Arrow, &[[20., 100.], [180., 100.]]);
        assert!(arrow.hits([162., 106.], 0.));
        let base = RgbaImage::from_pixel(220, 200, Rgba([255; 4]));
        let drawn = flatten(&base, &[arrow], None).unwrap();
        assert_eq!(drawn.get_pixel(162, 106), &Rgba([0xff, 0, 0, 255]));
    }

    #[test]
    fn any_font_name_is_valid() {
        let base = RgbaImage::from_pixel(200, 200, Rgba([255; 4]));
        for font in ["Exo 2", "It's \"<&>\" 3"] {
            let mut text = shape(Tool::Text, &[[60., 60.], [120., 120.]]);
            text.font = font.into();
            assert_ne!(flatten(&base, &[text], None).unwrap(), base, "{font}");
        }
    }

    #[test]
    fn crop_is_clamped() {
        let base = RgbaImage::new(100, 50);
        assert_eq!(crop_image(&base, [10., 10., 20., 30.]).dimensions(), (20, 30));
        assert_eq!(crop_image(&base, [90., 40., 500., 500.]).dimensions(), (10, 10));
        assert_eq!(crop_image(&base, [-10., -10., 20., 20.]).dimensions(), (10, 10));
        assert_eq!(crop_image(&base, [100., 50., 0., 0.]).dimensions(), (1, 1));
    }
}
