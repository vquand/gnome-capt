//! Annotations. The preview and the saved file go through the same `render`.

use crate::config::Config;
use anyhow::{Context as _, Result};
use image::{Rgba, RgbaImage};
use resvg::{tiny_skia, usvg};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tool {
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
    Pixelate,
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
}

impl Shape {
    /// `[x, y, width, height]` between the first and the last point.
    pub fn rect(&self) -> [f32; 4] {
        let (a, b) = (self.points[0], self.points[self.points.len() - 1]);
        [a[0].min(b[0]), a[1].min(b[1]), (a[0] - b[0]).abs(), (a[1] - b[1]).abs()]
    }

    /// False for an accidental click with a drag tool, and for blank text.
    pub fn is_visible(&self) -> bool {
        match self.tool {
            Tool::Text => !self.text.trim().is_empty(),
            Tool::Step => true,
            Tool::Pen | Tool::Highlighter => self.points.len() > 1,
            _ => self.rect()[2].max(self.rect()[3]) >= 3.,
        }
    }

    fn svg(&self, step: usize, out: &mut String) {
        let [x, y, w, h] = self.rect();
        let color = format!("#{:06x}", self.color);
        let width = self.width;
        let stroke = format!(
            "fill='none' stroke='{color}' stroke-width='{width}' stroke-linejoin='round' stroke-linecap='round'"
        );
        let _ = match self.tool {
            Tool::Crop | Tool::Pixelate => Ok(()),
            Tool::Line => {
                let ([ax, ay], [bx, by]) = (self.points[0], self.points[self.points.len() - 1]);
                write!(out, "<line x1='{ax}' y1='{ay}' x2='{bx}' y2='{by}' {stroke}/>")
            }
            Tool::Arrow => {
                let ([ax, ay], [bx, by]) = (self.points[0], self.points[self.points.len() - 1]);
                let length = (bx - ax).hypot(by - ay).max(0.1);
                let (ux, uy) = ((bx - ax) / length, (by - ay) / length);
                let head = (width * 4. + 6.).min(length);
                let (cx, cy) = (bx - ux * head, by - uy * head);
                let (px, py) = (-uy * head * 0.5, ux * head * 0.5);
                write!(
                    out,
                    "<line x1='{ax}' y1='{ay}' x2='{cx}' y2='{cy}' {stroke}/>\
                     <polygon points='{bx},{by} {},{} {},{}' fill='{color}'/>",
                    cx + px, cy + py, cx - px, cy - py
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
    }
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

fn fonts() -> Arc<usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut fonts = usvg::fontdb::Database::new();
            fonts.load_system_fonts();
            // fontdb maps "sans-serif" to Arial, which most Linux systems lack.
            let sans = ["Adwaita Sans", "Cantarell", "Noto Sans", "DejaVu Sans"].into_iter().find(|name| {
                fonts.faces().any(|face| face.families.iter().any(|(family, _)| family == name))
            });
            if let Some(name) = sans {
                fonts.set_sans_serif_family(name);
            }
            Arc::new(fonts)
        })
        .clone()
}

/// The annotations alone, on a transparent canvas, `scale` times the image size.
pub fn render(base: &RgbaImage, shapes: &[Shape], scale: f32) -> Result<tiny_skia::Pixmap> {
    let size = |length: u32| ((length as f32 * scale).round() as u32).max(1);
    let mut canvas = tiny_skia::Pixmap::new(size(base.width()), size(base.height()))
        .context("image is too large")?;
    let transform = tiny_skia::Transform::from_scale(scale, scale);

    for shape in shapes.iter().filter(|shape| shape.tool == Tool::Pixelate) {
        pixelate(base, shape.rect(), &mut canvas, transform);
    }

    let mut svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{}' height='{}'>",
        base.width(), base.height()
    );
    let mut step = 0;
    for shape in shapes {
        step += (shape.tool == Tool::Step) as usize;
        shape.svg(step, &mut svg);
    }
    svg.push_str("</svg>");
    let options = usvg::Options { fontdb: fonts(), ..Default::default() };
    let tree = usvg::Tree::from_str(&svg, &options).context("cannot draw annotations")?;
    resvg::render(&tree, transform, &mut canvas.as_mut());
    Ok(canvas)
}

/// Cover `rect` with opaque blocks, each the average of the pixels under it.
fn pixelate(base: &RgbaImage, rect: [f32; 4], canvas: &mut tiny_skia::Pixmap, transform: tiny_skia::Transform) {
    let clamp = |v: f32, max: u32| v.clamp(0., max as f32) as u32;
    let (left, top) = (clamp(rect[0], base.width()), clamp(rect[1], base.height()));
    let right = clamp((rect[0] + rect[2]).ceil(), base.width());
    let bottom = clamp((rect[1] + rect[3]).ceil(), base.height());
    // Small blocks leave text readable.
    let block = ((right - left).min(bottom - top) / 6).clamp(14, 48);
    for y in (top..bottom).step_by(block as usize) {
        for x in (left..right).step_by(block as usize) {
            let (w, h) = (block.min(right - x), block.min(bottom - y));
            let mut sum = [0u32; 3];
            for py in y..y + h {
                for px in x..x + w {
                    let pixel = base.get_pixel(px, py);
                    (0..3).for_each(|i| sum[i] += pixel[i] as u32);
                }
            }
            let [r, g, b] = sum.map(|s| (s / (w * h)) as u8);
            let mut paint = tiny_skia::Paint { anti_alias: false, ..Default::default() };
            paint.set_color_rgba8(r, g, b, 255);
            if let Some(rect) = tiny_skia::Rect::from_xywh(x as f32, y as f32, w as f32, h as f32) {
                canvas.fill_rect(rect, &paint, transform, None);
            }
        }
    }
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
    fn pixelate_hides_detail_only_inside() {
        let base = RgbaImage::from_fn(100, 100, |x, _| Rgba([(x % 2 * 255) as u8, 0, 0, 255]));
        let result = flatten(&base, &[shape(Tool::Pixelate, &[[20., 20.], [80., 80.]])], None).unwrap();
        assert_eq!(result.get_pixel(40, 40), result.get_pixel(41, 40));
        assert_eq!(result.get_pixel(5, 5), base.get_pixel(5, 5));
        assert_eq!(result.get_pixel(90, 90), base.get_pixel(90, 90));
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
