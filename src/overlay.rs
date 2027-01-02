//! The full-screen picker, shown over a frozen picture of the desktop.

use crate::config::Config;
use crate::editor::paint_around;
use crate::record::{self, Area, Job, PlayingApp, Sound};
use crate::ui::*;
use crate::{become_command, draw, emit, emit_failed, emit_saved, has_extension};
use anyhow::{Context as _, Result};
use gpui::{prelude::*, *};
use image::RgbaImage;
use serde::Deserialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Deserialize)]
struct Pointer {
    x: f32,
    y: f32,
    scale: f32,
    #[serde(default)]
    file: Option<PathBuf>,
}

#[derive(Clone, Deserialize)]
struct Target {
    id: u64,
    title: String,
    app: String,
    rect: [f32; 4],
    /// Captured buffer rectangle, including client-side shadows.
    #[serde(default)]
    buffer: Option<[f32; 4]>,
}

/// What the extension sends once the desktop is frozen. Positions are logical
/// pixels; windows and the pointer are relative to the monitor.
#[derive(Clone, Deserialize)]
pub struct Desktop {
    /// Private folder for temporary files.
    pub dir: PathBuf,
    pub monitor: [i32; 4],
    /// Of the picture, which has the scale of the sharpest monitor.
    pub scale: f32,
    /// Of this monitor alone, if it can differ.
    monitor_scale: Option<f32>,
    pointer: Option<Pointer>,
    /// Topmost first.
    windows: Vec<Target>,
    video: bool,
    recording: bool,
    /// Whether the extension can copy. An older one stays loaded until the next login.
    #[serde(default)]
    can_copy: bool,
    /// The extension inhibits unredirect, so a transparent video overlay is safe.
    #[serde(default)]
    can_live_video: bool,
    /// The extension supports fresh capture and live window snapshots.
    #[serde(default)]
    can_capture_now: bool,
    /// The other monitors, with a picture of each in `dir`.
    #[serde(default)]
    others: Vec<Other>,
    /// The extension can send the other monitors' pictures when asked.
    #[serde(default)]
    lazy_screens: bool,
}

#[derive(Clone, Deserialize)]
struct Other {
    monitor: [i32; 4],
    monitor_scale: Option<f32>,
    file: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Image,
    Video,
    Audio,
}

impl Mode {
    fn next(self) -> Self {
        match self {
            Self::Image => Self::Video,
            Self::Video => Self::Audio,
            Self::Audio => Self::Image,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Pick {
    /// The monitor with this rectangle, which need not be the one showing the overlay.
    Screen([i32; 4]),
    Window,
    Area,
}

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Screen,
    Window,
    Sound,
    Place,
}

/// Icons for the places in `Config::panel`.
const PLACES: [Option<&str>; 9] = [
    Some("up-left"), Some("up"), Some("up-right"),
    Some("left"), None, Some("right"),
    Some("down-left"), Some("down"), Some("down-right"),
];

/// Which edges follow the mouse, or the whole area when none do.
#[derive(Clone, Copy)]
struct Drag {
    edges: [bool; 4],
    from: Point<Pixels>,
    start: Bounds<Pixels>,
}

impl Desktop {
    /// What is known without the extension: no windows and no pointer.
    pub fn plain(dir: PathBuf, monitor: [i32; 4], scale: f32) -> Self {
        Self { dir, monitor, scale, monitor_scale: None, pointer: None, windows: Vec::new(), video: false, recording: false, can_copy: false, can_live_video: false, can_capture_now: false, others: Vec::new(), lazy_screens: false }
    }
}

impl Target {
    /// On the whole desktop, while `rect` is relative to the monitor of the overlay.
    fn center(&self, desktop: &Desktop) -> [f32; 2] {
        let [x, y, w, h] = self.rect;
        [desktop.monitor[0] as f32 + x + w / 2., desktop.monitor[1] as f32 + y + h / 2.]
    }
}

fn holds(monitor: [i32; 4], [x, y]: [f32; 2]) -> bool {
    let [left, top, width, height] = monitor.map(|v| v as f32);
    x >= left && x < left + width && y >= top && y < top + height
}

struct Overlay {
    focus: FocusHandle,
    desktop: Desktop,
    /// Pictures of the monitors this window is not on.
    others: Vec<OtherScreen>,
    image: RgbaImage,
    picture: Arc<RenderImage>,
    pointer: Option<(RgbaImage, Arc<RenderImage>)>,
    pointer_raw: Option<RgbaImage>,
    show_pointer: bool,
    mode: Mode,
    image_live: bool,
    audio_live: bool,
    pick: Pick,
    area: Bounds<Pixels>,
    drag: Option<Drag>,
    /// Edges of the area that the mouse can drag from where it is, for the mouse cursor.
    hovered: [bool; 4],
    window: Option<usize>,
    /// Recording sound alone needs a source, a video does not.
    video_sound: Sound,
    audio_sound: Sound,
    apps: Vec<PlayingApp>,
    /// The app picked last, for its icon.
    app: Option<PlayingApp>,
    menu: Option<Menu>,
    /// See `Config::panel`.
    place: usize,
}

fn read_line() -> Result<String> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    anyhow::ensure!(!line.is_empty(), "the GNOME extension closed the connection");
    Ok(line)
}

fn open_image(path: &Path) -> Result<RgbaImage> {
    Ok(image::open(path).with_context(|| format!("cannot open {}", path.display()))?.to_rgba8())
}

struct OtherScreen {
    desktop: Desktop,
    file: String,
    picture: Option<(RgbaImage, Arc<RenderImage>)>,
    loading: bool,
    error: Option<String>,
}

struct ScreenItem {
    monitor: [i32; 4],
    picture: Option<Arc<RenderImage>>,
    status: Option<String>,
}

struct Loaded {
    desktop: Desktop,
    image: RgbaImage,
    pointer: Option<(RgbaImage, RgbaImage)>,
    others: Vec<OtherScreen>,
}

fn screen_picture(image: RgbaImage) -> (RgbaImage, Arc<RenderImage>) {
    let picture = to_gpui(image.clone());
    (image, picture)
}

/// One request and answer at a time, so background screen loads cannot steal a window answer.
static PIPE: Mutex<()> = Mutex::new(());

fn request_screen(file: String) -> Result<(RgbaImage, Arc<RenderImage>)> {
    let guard = PIPE.lock().unwrap_or_else(|error| error.into_inner());
    emit(json!({"event": "screen", "file": file}));
    #[derive(Deserialize)]
    struct Answer {
        file: Option<PathBuf>,
        error: Option<String>,
    }
    let answer: Answer = serde_json::from_str(&read_line()?).context("cannot capture this screen")?;
    if let Some(error) = answer.error {
        anyhow::bail!("{error}");
    }
    let file = answer.file.context("the extension did not send this screen")?;
    drop(guard);
    Ok(screen_picture(open_image(&file)?))
}

fn capture_now(monitor: [i32; 4], pointer: bool, fallback_scale: f32) -> Result<(RgbaImage, f32, Option<Pointer>)> {
    let _guard = PIPE.lock().unwrap_or_else(|error| error.into_inner());
    emit(json!({"event": "capture", "monitor": monitor, "pointer": pointer}));
    #[derive(Deserialize)]
    struct Answer {
        file: Option<PathBuf>,
        error: Option<String>,
        pointer: Option<Pointer>,
        scale: Option<f32>,
    }
    let answer: Answer = serde_json::from_str(&read_line()?).context("cannot capture this screen")?;
    if let Some(error) = answer.error {
        anyhow::bail!("{error}");
    }
    let file = answer.file.context("the extension did not send a screenshot")?;
    Ok((open_image(&file)?, answer.scale.unwrap_or(fallback_scale), answer.pointer))
}

fn load() -> Result<Loaded> {
    let desktop: Desktop = serde_json::from_str(&read_line()?).context("start this from the GNOME extension")?;
    let image = open_image(&desktop.dir.join("screen.png"))?;
    let pointer = match &desktop.pointer {
        Some(pointer) => {
            let raw = open_image(&desktop.dir.join("pointer.png"))?;
            let size = |length: u32| ((length as f32 * pointer.scale * desktop.scale).round() as u32).max(1);
            let (width, height) = (size(raw.width()), size(raw.height()));
            let image = image::imageops::resize(&raw, width, height, image::imageops::FilterType::Triangle);
            Some((image, raw))
        }
        None => None,
    };
    let others = desktop
        .others
        .iter()
        .map(|other| {
            let plain = Desktop::plain(desktop.dir.clone(), other.monitor, desktop.scale);
            let picture = if desktop.lazy_screens {
                None
            } else {
                Some(screen_picture(open_image(&desktop.dir.join(&other.file))?))
            };
            Ok(OtherScreen {
                desktop: Desktop { monitor_scale: other.monitor_scale, ..plain },
                file: other.file.clone(),
                picture,
                loading: false,
                error: None,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Loaded { desktop, image, pointer, others })
}

pub fn run() -> Result<()> {
    // GPUI starts while the extension is still writing the picture.
    open(std::thread::spawn(load))
}

/// Without the extension: one picture for each monitor.
pub fn run_with(screens: impl FnOnce() -> Result<Vec<(Desktop, RgbaImage)>> + Send + 'static) -> Result<()> {
    open(std::thread::spawn(|| {
        let mut screens = screens()?.into_iter();
        let (desktop, image) = screens.next().context("no screens")?;
        let others = screens
            .map(|(desktop, image)| OtherScreen {
                desktop,
                file: String::new(),
                picture: Some(screen_picture(image)),
                loading: false,
                error: None,
            })
            .collect();
        Ok(Loaded { desktop, image, pointer: None, others })
    }))
}

fn open(loading: std::thread::JoinHandle<Result<Loaded>>) -> Result<()> {
    gpui_platform::application().with_assets(Assets).run(move |cx| {
        cx.spawn(async move |cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { loading.join().unwrap_or_else(|_| Err(anyhow::anyhow!("loading crashed"))) })
                .await;
            let loaded = match loaded {
                Ok(loaded) => loaded,
                Err(error) => {
                    emit_failed(&error);
                    std::process::exit(1)
                }
            };
            let [_, _, width, height] = loaded.desktop.monitor;
            let bounds = Bounds::new(Point::default(), size(px(width as f32), px(height as f32)));
            cx.update(|cx| {
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Fullscreen(bounds)),
                    // Video mode leaves the desktop visible instead of painting its frozen picture.
                    window_background: WindowBackgroundAppearance::Transparent,
                    ..window_options("Screen Capture", bounds.size, cx)
                };
                let opened = cx.open_window(options, move |window, cx| {
                    let overlay = cx.new(|cx| Overlay::new(loaded, cx));
                    window.focus(&overlay.read(cx).focus.clone(), cx);
                    overlay
                });
                exit_if_failed(opened, cx);
            });
        })
        .detach();
    });
    Ok(())
}

impl Overlay {
    fn new(loaded: Loaded, cx: &mut Context<Self>) -> Self {
        let Loaded { desktop, image, pointer, mut others } = loaded;
        let picture = to_gpui(image.clone());
        let (pointer, pointer_raw) = match pointer {
            Some((image, raw)) => {
                let picture = to_gpui(image.clone());
                (Some((image, picture)), Some(raw))
            }
            None => (None, None),
        };
        let [_, _, width, height] = desktop.monitor.map(|v| px(v as f32));
        let pending: Vec<_> = others
            .iter()
            .enumerate()
            .filter(|(_, other)| other.picture.is_none())
            .map(|(index, other)| (index, other.file.clone()))
            .collect();
        for (index, _) in &pending {
            others[*index].loading = true;
        }
        let overlay = Self {
            focus: cx.focus_handle(),
            picture,
            image,
            pointer,
            pointer_raw,
            show_pointer: false,
            mode: if desktop.video && !desktop.recording { Mode::Video } else { Mode::Image },
            image_live: false,
            audio_live: false,
            pick: Pick::Area,
            area: Bounds::new(point(width / 4., height / 4.), size(width / 2., height / 2.)),
            drag: None,
            hovered: [false; 4],
            // The topmost window here, or else anywhere.
            window: desktop
                .windows
                .iter()
                .position(|target| holds(desktop.monitor, target.center(&desktop)))
                .or((!desktop.windows.is_empty()).then_some(0)),
            video_sound: Sound::Off,
            audio_sound: Sound::System,
            app: None,
            apps: Vec::new(),
            menu: None,
            place: Config::load().panel,
            desktop,
            others,
        };
        if !pending.is_empty() {
            cx.spawn(async move |this, cx| {
                for (index, file) in pending {
                    let result = cx.background_executor().spawn(async move { request_screen(file) }).await;
                    let updated = this
                        .update(cx, |overlay, cx| {
                            let other = &mut overlay.others[index];
                            other.loading = false;
                            match result {
                                Ok(picture) => {
                                    other.picture = Some(picture);
                                    other.error = None;
                                }
                                Err(error) => other.error = Some(format!("{error:#}")),
                            }
                            cx.notify();
                        })
                        .is_ok();
                    if !updated {
                        break;
                    }
                }
            })
            .detach();
        }
        overlay
    }

    fn other_index(&self) -> Option<usize> {
        if self.mode == Mode::Audio {
            return None;
        }
        match self.pick {
            Pick::Area => None,
            Pick::Screen(rect) => self.others.iter().position(|other| other.desktop.monitor == rect),
            Pick::Window => {
                let center = self.desktop.windows.get(self.window?)?.center(&self.desktop);
                self.others.iter().position(|other| holds(other.desktop.monitor, center))
            }
        }
    }

    /// Without the extension GNOME picks the monitor for the window. Show the picture that
    /// belongs there.
    fn follow_monitor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if has_extension() {
            return;
        }
        let Some(origin) = window.display(cx).map(|display| display.bounds().origin) else {
            return;
        };
        let is_here = |desktop: &Desktop| {
            // GPUI divides the position by the scale, rounded up.
            let [x, y, _, _] = desktop.monitor.map(|v| px(v as f32 / desktop.scale.ceil()));
            origin == point(x, y)
        };
        if is_here(&self.desktop) {
            return;
        }
        if let Some(other) = self.others.iter_mut().find(|other| is_here(&other.desktop)) {
            std::mem::swap(&mut self.desktop, &mut other.desktop);
            if let Some((mut image, mut picture)) = other.picture.take() {
                std::mem::swap(&mut self.image, &mut image);
                std::mem::swap(&mut self.picture, &mut picture);
                other.picture = Some((image, picture));
            }
            self.area = self.default_area();
        }
    }

    /// The monitor of the chosen screen or window, if it is not the one showing the overlay.
    fn other_screen(&self) -> Option<(&Desktop, &RgbaImage, &Arc<RenderImage>)> {
        let other = &self.others[self.other_index()?];
        let (image, picture) = other.picture.as_ref()?;
        Some((&other.desktop, image, picture))
    }

    /// All monitors from left to right, including ones whose picture is still loading.
    fn screens(&self) -> Vec<ScreenItem> {
        let mut screens: Vec<_> = self
            .others
            .iter()
            .map(|other| {
                let status = other
                    .error
                    .clone()
                    .or_else(|| other.loading.then(|| "Loading…".to_string()));
                ScreenItem {
                    monitor: other.desktop.monitor,
                    picture: other.picture.as_ref().map(|(_, picture)| picture.clone()),
                    status,
                }
            })
            .collect();
        screens.push(ScreenItem {
            monitor: self.desktop.monitor,
            picture: Some(self.picture.clone()),
            status: None,
        });
        screens.sort_by_key(|screen| screen.monitor);
        screens
    }

    fn default_area(&self) -> Bounds<Pixels> {
        let size = self.screen().size;
        Bounds::new(point(size.width / 4., size.height / 4.), size.map(|v| v / 2.))
    }

    fn screen(&self) -> Bounds<Pixels> {
        let [_, _, width, height] = self.desktop.monitor.map(|v| px(v as f32));
        Bounds::new(Point::default(), size(width, height))
    }

    /// The bright part of the screen.
    fn selection(&self) -> Option<Bounds<Pixels>> {
        match (self.mode, self.pick) {
            (Mode::Audio, _) => None,
            (_, Pick::Area) => Some(self.area),
            (_, Pick::Screen(_)) => Some(self.screen()),
            (_, Pick::Window) => self.window.map(|i| {
                let [x, y, w, h] = self.desktop.windows[i].rect.map(px);
                Bounds::new(point(x, y), size(w, h))
            }),
        }
    }

    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if mode != Mode::Image && self.desktop.recording {
            return;
        }
        self.mode = mode;
        self.menu = None;
        cx.notify();
    }

    fn can_live_preview(&self) -> bool {
        self.desktop.can_live_video && match self.mode {
            Mode::Image => self.desktop.can_capture_now,
            Mode::Video => false,
            Mode::Audio => true,
        }
    }

    fn live(&self) -> bool {
        self.desktop.can_live_video && match self.mode {
            Mode::Video => true,
            Mode::Image => self.desktop.can_capture_now && self.image_live,
            Mode::Audio => self.audio_live,
        }
    }

    fn set_live(&mut self, live: bool, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Image => self.image_live = live,
            Mode::Audio => self.audio_live = live,
            Mode::Video => {}
        }
        cx.notify();
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        if self.mode != Mode::Audio && self.pick == Pick::Area {
            let (at, area) = (event.position, self.area);
            let edges = edges_at(area, at);
            self.drag = Some(if edges.contains(&true) || area.contains(&at) {
                Drag { edges, from: at, start: area }
            } else {
                Drag { edges: [false, false, true, true], from: at, start: Bounds::new(at, Size::default()) }
            });
        } else if self.pick == Pick::Window {
            self.window = self.window_at(event.position).or(self.window);
        }
        cx.notify();
    }

    fn window_at(&self, at: Point<Pixels>) -> Option<usize> {
        self.desktop.windows.iter().position(|window| {
            let [x, y, w, h] = window.rect.map(px);
            Bounds::new(point(x, y), size(w, h)).contains(&at)
        })
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(drag) = self.drag.filter(|_| event.pressed_button == Some(MouseButton::Left)) {
            self.area = dragged(drag, event.position, self.screen());
            cx.notify();
        }
        let hovered = match self.drag {
            // The mouse may drift along the edge, or away from an area that is being moved.
            Some(drag) if drag.edges.iter().filter(|follows| **follows).count() < 2 => drag.edges,
            // A dragged corner can flip, but stays under the mouse.
            _ => edges_at(self.area, event.position),
        };
        if hovered != self.hovered {
            self.hovered = hovered;
            cx.notify();
        }
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        // A plain click outside must not leave an empty area.
        if self.drag.take().is_some()
            && (self.area.size.width < px(4.) || self.area.size.height < px(4.))
        {
            self.area = self.default_area();
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" if self.menu.is_some() => self.menu = None,
            "escape" => window.remove_window(),
            "c" if event.keystroke.modifiers.control => {
                if self.mode == Mode::Image {
                    self.copy(window);
                }
            }
            "enter" if self.mode == Mode::Image => self.capture(false, window, cx),
            "enter" => self.record(),
            "s" => self.pick = Pick::Area,
            "c" => self.pick = Pick::Screen(self.desktop.monitor),
            "w" if self.mode != Mode::Audio && !self.desktop.windows.is_empty() => self.pick = Pick::Window,
            "p" => self.show_pointer = !self.show_pointer,
            "v" => self.set_mode(self.mode.next(), cx),
            _ => return,
        }
        cx.notify();
    }

    fn load_pointer_image(&self, pointer: Option<&Pointer>, scale: f32) -> Option<RgbaImage> {
        let pointer = pointer?;
        let raw = match &pointer.file {
            Some(file) => open_image(file).ok()?,
            None => self.pointer_raw.clone()?,
        };
        let size = |length: u32| ((length as f32 * pointer.scale * scale).round() as u32).max(1);
        let (width, height) = (size(raw.width()), size(raw.height()));
        Some(image::imageops::resize(&raw, width, height, image::imageops::FilterType::Triangle))
    }

    fn take_picture(&mut self) -> Result<RgbaImage> {
        if let Some(index) = self.other_index() {
            let other = &self.others[index];
            if let Some(error) = &other.error {
                anyhow::bail!("cannot capture this screen: {error}");
            }
            anyhow::ensure!(other.picture.is_some(), "this screen is still loading");
        }
        let live = self.live();
        let show_pointer = self.show_pointer;
        let draw_pointer = |image: &mut RgbaImage,
                            origin: [f32; 2],
                            at: Option<&Pointer>,
                            pointer_image: Option<&RgbaImage>,
                            scale: f32| {
            if let (Some(pointer_image), Some(at)) = (pointer_image, at) {
                let x = ((at.x - origin[0]) * scale).round() as i64;
                let y = ((at.y - origin[1]) * scale).round() as i64;
                image::imageops::overlay(image, pointer_image, x, y);
            }
        };
        if self.pick == Pick::Window {
            let target = &self.desktop.windows[self.window.context("no window selected")?];
            let line = {
                let _guard = PIPE.lock().unwrap_or_else(|error| error.into_inner());
                emit(json!({"event": "window", "id": target.id, "live": live, "pointer": show_pointer}));
                read_line()?
            };
            #[derive(Deserialize)]
            struct Answer {
                file: Option<PathBuf>,
                origin: Option<[f32; 2]>,
                error: Option<String>,
                pointer: Option<Pointer>,
                pointer_error: Option<String>,
                scale: Option<f32>,
            }
            let answer: Answer = serde_json::from_str(&line).context("cannot capture this window")?;
            if let Some(error) = answer.error {
                anyhow::bail!("{error}");
            }
            if let Some(error) = answer.pointer_error {
                eprintln!("gnome-capt: could not capture pointer: {error}");
            }
            let file = answer.file.context("the extension did not send this window")?;
            let origin = answer.origin.context("the extension did not send the window position")?;
            let at = if live {
                answer.pointer.as_ref()
            } else {
                answer.pointer.as_ref().or(self.desktop.pointer.as_ref())
            };
            let scale = answer.scale.unwrap_or(self.desktop.scale);
            let pointer_image = show_pointer.then(|| self.load_pointer_image(at, scale)).flatten();
            let mut image = open_image(&file)?;
            draw_pointer(&mut image, origin, at, pointer_image.as_ref(), scale);
            return Ok(image);
        }
        if live && let Some(index) = self.other_index() {
            let monitor = self.others[index].desktop.monitor;
            let (mut image, scale, pointer) = capture_now(monitor, show_pointer, self.desktop.scale)?;
            let pointer_image = show_pointer.then(|| self.load_pointer_image(pointer.as_ref(), scale)).flatten();
            draw_pointer(&mut image, [0., 0.], pointer.as_ref(), pointer_image.as_ref(), scale);
            return Ok(image);
        }
        if !live && let Some((_, image, _)) = self.other_screen() {
            return Ok(image.clone());
        }
        let area = self.selection().context("nothing selected")?;
        let rect = [area.left(), area.top(), area.size.width, area.size.height].map(f32::from);
        if live {
            let (mut image, scale, pointer) = capture_now(self.desktop.monitor, show_pointer, self.desktop.scale)?;
            let pointer_image = show_pointer.then(|| self.load_pointer_image(pointer.as_ref(), scale)).flatten();
            draw_pointer(&mut image, [0., 0.], pointer.as_ref(), pointer_image.as_ref(), scale);
            return Ok(draw::crop_image(&image, rect.map(|value| value * scale)));
        }
        let scale = self.desktop.scale;
        let mut image = self.image.clone();
        let pointer_image = show_pointer.then(|| self.load_pointer_image(self.desktop.pointer.as_ref(), scale)).flatten();
        draw_pointer(&mut image, [0., 0.], self.desktop.pointer.as_ref(), pointer_image.as_ref(), scale);
        Ok(draw::crop_image(&image, rect.map(|value| value * scale)))
    }

    fn capture(&mut self, annotate: bool, window: &mut Window, _: &mut Context<Self>) {
        if self.other_index().is_some_and(|index| self.others[index].picture.is_none()) {
            return;
        }
        let result = self.take_picture().and_then(|picture| {
            if annotate {
                let file = self.desktop.dir.join("annotate.png");
                std::fs::create_dir_all(&self.desktop.dir)
                    .map_err(Into::into)
                    .and_then(|_| draw::save(&picture, &file))
                    .or_else(|error| save_instead(&picture, error))?;
                let file = file.to_string_lossy();
                if self.desktop.can_copy {
                    become_command(&["annotate", &file]);
                } else {
                    become_command(&["annotate", &file, "--no-copy"]);
                }
            }
            emit_saved(&draw::save_screenshot(&picture)?, "image");
            Ok(())
        });
        if let Err(error) = result {
            emit_failed(&error);
        }
        window.remove_window();
    }

    /// GPUI cannot put images on the Wayland clipboard, so the extension does it.
    fn copy(&mut self, window: &mut Window) {
        if self.other_index().is_some_and(|index| self.others[index].picture.is_none()) {
            return;
        }
        let dir = self.desktop.dir.clone();
        let can_copy = self.desktop.can_copy;
        let send = |picture: &RgbaImage| {
            anyhow::ensure!(
                can_copy,
                "Copying needs the GNOME extension. If it is installed, log out and in to update it."
            );
            let file = dir.join("copy.png");
            draw::save(picture, &file)?;
            {
                let _guard = PIPE.lock().unwrap_or_else(|error| error.into_inner());
                emit(json!({"event": "copy", "file": file}));
                // The extension deletes the folder when this process ends, so wait until it has read the file.
                read_line().context("cannot copy to the clipboard")?;
            }
            Ok(())
        };
        let result = self
            .take_picture()
            .and_then(|picture| send(&picture).or_else(|error| save_instead(&picture, error)));
        if let Err(error) = result {
            emit_failed(&error);
        }
        window.remove_window();
    }

    fn record(&mut self) {
        let video = if self.mode == Mode::Audio {
            None
        } else if self.pick == Pick::Window {
            self.window.and_then(|index| self.desktop.windows.get(index)).map(|target| {
                let [bx, by, bw, bh] = target.buffer.unwrap_or(target.rect);
                let desktop = &self.desktop;
                let scale = self
                    .other_index()
                    .and_then(|index| self.others[index].desktop.monitor_scale)
                    .or(desktop.monitor_scale)
                    .unwrap_or(desktop.scale);
                let round = |value: f32| value.round() as i32;
                let even = |length: i32| (length & !1).max(2);
                let (w, h) = (even(round(bw)), even(round(bh)));
                Area {
                    rect: [desktop.monitor[0] + round(bx), desktop.monitor[1] + round(by), w, h],
                    pixels: [w, h].map(|length| (length as f32 * scale).round() as u32),
                    pointer: self.show_pointer,
                    window: Some(target.id),
                }
            })
        } else {
            // An area on this monitor, or all of another one.
            let source = match self.other_index() {
                Some(index) => {
                    let desktop = &self.others[index].desktop;
                    let [_, _, width, height] = desktop.monitor.map(|v| px(v as f32));
                    Some((desktop, Bounds::new(Point::default(), size(width, height))))
                }
                None => self.selection().map(|area| (&self.desktop, area)),
            };
            source.map(|(desktop, area)| {
                let [left, top, _, _] = desktop.monitor;
                let round = |v: Pixels| f32::from(v).round() as i32;
                let (x, y) = (round(area.left()), round(area.top()));
                // Video needs even sizes. Cutting a pixel is sharper than scaling.
                let even = |length: i32| (length & !1).max(2);
                let scale = desktop.monitor_scale.unwrap_or(desktop.scale);
                let (w, h) = (even(round(area.right()) - x), even(round(area.bottom()) - y));
                Area {
                    rect: [left + x, top + y, w, h],
                    pixels: [w, h].map(|v| (v as f32 * scale).round() as u32),
                    pointer: self.show_pointer,
                    window: None,
                }
            })
        };
        let job = Job { video, sound: self.sound().clone() };
        become_command(&["record", &json!(job).to_string()]);
    }

    fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = (self.menu != Some(menu)).then_some(menu);
        cx.notify();
    }

    /// A menu just above the panel, or just below it when the panel is at the top.
    /// Never leaves the screen.
    fn popup(&self, menu: Stateful<Div>) -> impl IntoElement {
        // From the far edge of the button to just outside the panel.
        let distance = 56.;
        let (corner, anchor) = if self.place < 3 {
            (div().top(px(distance)), Anchor::TopLeft)
        } else {
            (div().bottom(px(distance)), Anchor::BottomLeft)
        };
        let menu = menu.occlude().p_1().rounded_lg().bg(rgb(PANEL)).border_1().border_color(rgb(RAISED)).shadow_lg();
        deferred(
            corner
                .absolute()
                .left_0()
                .child(anchored().anchor(anchor).snap_to_window_with_margin(px(8.)).child(menu)),
        )
    }

    fn screen_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let single = self.others.is_empty();
        div()
            .relative()
            .child(icon_button("screen", "Screen", matches!(self.pick, Pick::Screen(_))).on_click(cx.listener(
                move |this, _, _, cx| {
                    if !matches!(this.pick, Pick::Screen(_)) {
                        this.pick = Pick::Screen(this.desktop.monitor);
                    }
                    if !single {
                        this.toggle_menu(Menu::Screen, cx);
                    }
                    cx.notify();
                },
            )))
            .when(self.menu == Some(Menu::Screen), |anchor| {
                let rows: Vec<_> = self
                    .screens()
                    .into_iter()
                    .enumerate()
                    .map(|(i, item)| {
                        let monitor = item.monitor;
                        let preview = match item.picture {
                            Some(picture) => img(picture)
                                .w(px(160.))
                                .h(px(90.))
                                .object_fit(ObjectFit::Contain)
                                .into_any_element(),
                            None => div()
                                .w(px(160.))
                                .h(px(90.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .child(item.status.unwrap_or_else(|| "Loading…".into()))
                                .into_any_element(),
                        };
                        button(("screen", i), self.pick == Pick::Screen(monitor))
                            .flex_col()
                            .gap_1()
                            .h(px(130.))
                            .w(px(176.))
                            .child(preview)
                            .child(format!("Screen {}", i + 1))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick = Pick::Screen(monitor);
                                this.menu = None;
                                cx.notify();
                            }))
                    })
                    .collect();
                anchor.child(self.popup(
                    div()
                        .id("screen-menu")
                        .child(div().px_2().py_1().child("Choose a screen"))
                        // Four in a row.
                        .child(div().flex().flex_wrap().gap_1().max_w(px(4. * 180.)).children(rows)),
                ))
            })
    }

    fn window_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = self
            .desktop
            .windows
            .iter()
            .enumerate()
            .map(|(i, target)| {
                button(("window", i), self.window == Some(i))
                    .justify_start()
                    .child(icon("window"))
                    .child(div().flex_none().child(target.app.clone()))
                    .child(div().min_w_0().truncate().text_color(rgb(0xc0bfbc)).child(target.title.clone()))
                    // Hovering shows which window it is.
                    .on_hover(cx.listener(move |this, inside, _, cx| {
                        if *inside {
                            this.window = Some(i);
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.window = Some(i);
                        this.menu = None;
                        cx.notify();
                    }))
            })
            .collect();
        div()
            .relative()
            .child(icon_button("window", "Window", self.pick == Pick::Window).on_click(cx.listener(
                |this, _, _, cx| {
                    this.pick = Pick::Window;
                    this.toggle_menu(Menu::Window, cx);
                },
            )))
            .when(self.menu == Some(Menu::Window), |anchor| {
                anchor.child(self.popup(
                    div()
                        .id("window-menu")
                        .w(px(380.))
                        .max_h(px(360.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .child(div().flex_none().px_2().py_1().child("Choose a window, or click it on the screen"))
                        .children(rows),
                ))
            })
    }

    fn move_panel(&mut self, place: usize, cx: &mut Context<Self>) {
        self.place = place;
        self.menu = None;
        let mut config = Config::load();
        config.panel = place;
        if let Err(error) = config.save() {
            eprintln!("gnome-capt: {error:#}");
        }
        cx.notify();
    }

    fn place_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cells: Vec<_> = PLACES
            .into_iter()
            .enumerate()
            .map(|(place, name)| match name {
                Some(name) => button(("place", place), self.place == place)
                    .size(px(36.))
                    .child(icon(name))
                    .aria_label(name)
                    .on_click(cx.listener(move |this, _, _, cx| this.move_panel(place, cx)))
                    .into_any_element(),
                None => div().size(px(36.)).into_any_element(),
            })
            .collect();
        div()
            .relative()
            .child(
                icon_button("move", "Move this panel", self.menu == Some(Menu::Place))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Place, cx))),
            )
            .when(self.menu == Some(Menu::Place), |anchor| {
                anchor.child(self.popup(
                    div().id("place-menu").w(px(126.)).flex().flex_wrap().gap_1().children(cells),
                ))
            })
    }

    fn sound(&self) -> &Sound {
        if self.mode == Mode::Audio { &self.audio_sound } else { &self.video_sound }
    }

    fn set_sound(&mut self, sound: Sound, cx: &mut Context<Self>) {
        if self.mode == Mode::Audio {
            self.audio_sound = sound;
        } else {
            self.video_sound = sound;
        }
        self.menu = None;
        cx.notify();
    }

    fn open_sound_menu(&mut self, cx: &mut Context<Self>) {
        self.toggle_menu(Menu::Sound, cx);
        if self.menu.is_none() {
            return;
        }
        self.apps = record::apps().unwrap_or_else(|error| {
            eprintln!("gnome-capt: {error:#}");
            Vec::new()
        });
        cx.notify();
    }

    fn sound_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let choice = |sound: Sound, name, tip, cx: &mut Context<Self>| {
            icon_button(name, tip, *self.sound() == sound)
                .on_click(cx.listener(move |this, _, _, cx| this.set_sound(sound.clone(), cx)))
        };
        let app_icon = |app: Option<&PlayingApp>| match app.and_then(|app| app.icon.clone()) {
            Some(file) => img(file).size(px(20.)).flex_none().into_any_element(),
            None => icon("app").into_any_element(),
        };
        let rows: Vec<_> = self
            .apps
            .iter()
            .enumerate()
            .map(|(i, playing)| {
                let picked = playing.clone();
                button(("app", i), *self.sound() == Sound::App(playing.app.clone()))
                    .justify_start()
                    .child(app_icon(Some(playing)))
                    .child(div().min_w_0().truncate().child(playing.label.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.app = Some(picked.clone());
                        this.set_sound(Sound::App(picked.app.clone()), cx);
                    }))
            })
            .collect();
        // The other mode may have picked a different app.
        let current = self.app.as_ref().filter(|app| *self.sound() == Sound::App(app.app.clone()));
        let tip = SharedString::from(match current {
            Some(app) => format!("Sound of {}", app.label),
            None => "Sound of one app".into(),
        });
        let app_button = button("one-app", matches!(self.sound(), Sound::App(_)))
            .child(app_icon(current))
            .aria_label(tip.clone())
            .tooltip(move |_, cx| tip_view(tip.clone(), cx))
            .on_click(cx.listener(|this, _, _, cx| this.open_sound_menu(cx)));
        group()
            .when(self.mode == Mode::Video, |group| group.child(choice(Sound::Off, "mute", "No sound", cx)))
            .child(choice(Sound::System, "sound", "System sound", cx))
            .child(div().relative().child(app_button).when(self.menu == Some(Menu::Sound), |anchor| {
                anchor.child(self.popup(
                    div()
                        .id("sound-menu")
                        .w(px(260.))
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .child(div().flex_none().px_2().py_1().child("Choose an app"))
                        .children(rows)
                        .when(self.apps.is_empty(), |menu| {
                            menu.child(div().p_2().text_color(rgb(0xc0bfbc)).child("No app is playing sound"))
                        }),
                ))
            }))
    }

    fn live_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = match self.mode {
            Mode::Image => self.image_live,
            Mode::Audio => self.audio_live,
            Mode::Video => false,
        };
        let tip = match (self.mode, active) {
            (Mode::Audio, true) => "Live preview: desktop stays live",
            (Mode::Audio, false) => "Live preview: desktop frozen on open",
            (_, true) => "Live preview: capture on click",
            (_, false) => "Live preview: frozen on open",
        };
        button("live-preview", active)
            .size(px(32.))
            .child(icon("live"))
            .aria_label("Live preview")
            .tooltip(move |_, cx| tip_view(tip, cx))
            .on_click(cx.listener(|this, _, _, cx| {
                let next = match this.mode {
                    Mode::Image => !this.image_live,
                    Mode::Audio => !this.audio_live,
                    Mode::Video => false,
                };
                this.set_live(next, cx);
            }))
    }

    fn panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let modes = [
            (Mode::Image, "camera", "Screenshot"),
            (Mode::Video, "video", "Record screen"),
            (Mode::Audio, "wave", "Record sound only"),
        ]
        .into_iter()
        .filter(|(mode, ..)| *mode == Mode::Image || !self.desktop.recording)
        .map(|(mode, name, tip)| {
            icon_button(name, tip, self.mode == mode)
                .on_click(cx.listener(move |this, _, _, cx| this.set_mode(mode, cx)))
        });
        let modes: Vec<_> = modes.collect();
        div()
            .id("panel")
            .occlude()
            .cursor_default()
            .flex()
            .items_center()
            .gap_3()
            .p_3()
            .rounded_3xl()
            .bg(rgb(PANEL))
            .shadow_lg()
            // Clicks here must not start a new selection.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(group().children(modes))
            .when(self.mode != Mode::Audio, |row| {
                row.child(
                    group()
                        .child(self.screen_picker(cx))
                        .when(self.mode != Mode::Audio && !self.desktop.windows.is_empty(), |group| {
                            group.child(self.window_picker(cx))
                        })
                        .child(icon_button("area", "Area", self.pick == Pick::Area).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.pick = Pick::Area;
                                this.menu = None;
                                cx.notify();
                            },
                        ))),
                )
            })
            .when(self.mode != Mode::Image, |row| row.child(self.sound_picker(cx)))
            .map(|row| match self.mode {
                Mode::Image => row
                    .child(
                        shutter("capture", "Capture", TEXT)
                            .on_click(cx.listener(|this, _, window, cx| this.capture(false, window, cx))),
                    )
                    .child(
                        shutter("capture-annotate", "Capture and annotate", TEXT)
                            .on_click(cx.listener(|this, _, window, cx| this.capture(true, window, cx))),
                    ),
                _ => row.child(
                    shutter("record", "Record", DANGER).on_click(cx.listener(|this, _, _, _| this.record())),
                ),
            })
            .child(
                div()
                    .flex()
                    .gap_1()
                    .when(
                        self.mode == Mode::Video ||
                        self.mode == Mode::Image &&
                            (self.pointer.is_some() ||
                                (self.image_live && self.desktop.can_capture_now)),
                        |row| {
                            row.child(icon_button("pointer", "Show pointer", self.show_pointer).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.show_pointer = !this.show_pointer;
                                    cx.notify();
                                },
                            )))
                        },
                    )
                    .when(self.can_live_preview(), |row| row.child(self.live_picker(cx)))
                    .child(self.place_picker(cx))
                    .child(
                        icon_button("settings", "Settings", false).on_click(|_, _, _| become_command(&["settings"])),
                    ),
            )
    }

    fn paint(&self, bounds: Bounds<Pixels>, window: &mut Window) {
        if let Some(index) = self.other_index() {
            let other = &self.others[index];
            // A preview, so that it is clear which monitor this is.
            window.paint_quad(fill(bounds, rgb(0x1d1d20)));
            if let Some((_, picture)) = &other.picture {
                let desktop = &other.desktop;
                let [_, _, width, height] = desktop.monitor.map(|v| px(v as f32));
                let fit = (bounds.size.width / width).min(bounds.size.height / height) * 0.8;
                let place = Bounds::centered_at(bounds.center(), size(width * fit, height * fit));
                let _ = window.paint_image(place, place, Corners::default(), picture.clone(), 0, false);
                let mut marked = place;
                if let (Pick::Window, Some(i)) = (self.pick, self.window) {
                    let [x, y, w, h] = self.desktop.windows[i].rect;
                    let left = x + (self.desktop.monitor[0] - desktop.monitor[0]) as f32;
                    let top = y + (self.desktop.monitor[1] - desktop.monitor[1]) as f32;
                    marked = Bounds::new(
                        place.origin + point(px(left * fit), px(top * fit)),
                        size(px(w * fit), px(h * fit)),
                    );
                    paint_around(place, marked, window);
                }
                window.paint_quad(outline(marked, rgb(ACCENT), BorderStyle::Solid));
            }
            return;
        }
        if !self.live() {
            let _ = window.paint_image(bounds, bounds, Corners::default(), self.picture.clone(), 0, false);
            if let (true, Some((image, picture)), Some(at)) =
                (self.show_pointer, &self.pointer, &self.desktop.pointer)
            {
                let size = size(px(image.width() as f32), px(image.height() as f32)).map(|v| v / self.desktop.scale);
                let place = Bounds::new(bounds.origin + point(px(at.x), px(at.y)), size);
                let _ = window.paint_image(place, place, Corners::default(), picture.clone(), 0, false);
            }
        }
        let Some(selection) = self.selection() else {
            window.paint_quad(fill(bounds, rgba(0x000000b0)));
            return;
        };
        paint_around(bounds, selection, window);
        let border = if self.pick == Pick::Window { rgb(ACCENT) } else { rgb(TEXT) };
        if !matches!(self.pick, Pick::Screen(_)) {
            window.paint_quad(outline(selection, border, BorderStyle::Solid));
        }
        if self.pick == Pick::Area {
            let (middle, far) = (selection.center(), selection.bottom_right());
            for at in [
                selection.origin,
                point(middle.x, selection.top()),
                selection.top_right(),
                point(far.x, middle.y),
                far,
                point(middle.x, far.y),
                selection.bottom_left(),
                point(selection.left(), middle.y),
            ] {
                let handle = Bounds::centered_at(at, size(px(14.), px(14.)));
                window.paint_quad(fill(handle, rgb(TEXT)).corner_radii(px(7.)));
            }
        }
    }
}

/// The moment on the screen may not come back, so keep the picture and report the error.
fn save_instead(picture: &RgbaImage, error: anyhow::Error) -> Result<()> {
    let path = draw::save_screenshot(picture)?;
    Err(error.context(format!("Saved as {} instead", path.display())))
}

/// A frame around buttons of which one is chosen.
fn group() -> Div {
    div().flex().flex_none().p_1().gap_1().rounded_xl().bg(rgb(0x28282c))
}

/// Like the shutter of a phone camera: a disc inside a ring. The annotating one holds a pen.
fn shutter(id: &'static str, tip: &'static str, color: u32) -> Stateful<Div> {
    let disc = div().size(px(34.)).rounded_full().bg(rgb(color)).flex().items_center().justify_center();
    clickable(id)
        .size(px(46.))
        .p_0()
        .rounded_full()
        .border_3()
        .border_color(rgb(TEXT))
        .hover(|style| style.opacity(0.8))
        .child(disc.when(id == "capture-annotate", |disc| disc.child(icon("pen").text_color(rgb(PANEL)))))
        .aria_label(tip)
        .tooltip(move |_, cx| tip_view(tip, cx))
}

/// The edges (left, top, right, bottom) close enough to `at` to drag. Never two opposite
/// ones: in a small area the nearer one counts.
fn edges_at(area: Bounds<Pixels>, at: Point<Pixels>) -> [bool; 4] {
    let reach = px(12.);
    let across = at.x > area.left() - reach && at.x < area.right() + reach;
    let along = at.y > area.top() - reach && at.y < area.bottom() + reach;
    let [left, top, right, bottom] =
        [at.x - area.left(), at.y - area.top(), at.x - area.right(), at.y - area.bottom()].map(|v| v.abs());
    [
        along && left <= reach && left < right,
        across && top <= reach && top < bottom,
        along && right <= reach && right <= left,
        across && bottom <= reach && bottom <= top,
    ]
}

fn resize_cursor([left, top, right, bottom]: [bool; 4]) -> CursorStyle {
    match (left || right, top || bottom) {
        (true, true) if left == top => CursorStyle::ResizeUpLeftDownRight,
        (true, true) => CursorStyle::ResizeUpRightDownLeft,
        (true, false) => CursorStyle::ResizeLeftRight,
        (false, true) => CursorStyle::ResizeUpDown,
        (false, false) => CursorStyle::Crosshair,
    }
}

/// The area after dragging to `to`, always inside `screen` and never inside out.
fn dragged(drag: Drag, to: Point<Pixels>, screen: Bounds<Pixels>) -> Bounds<Pixels> {
    let start = drag.start;
    let to = to.clamp(&screen.origin, &screen.bottom_right());
    if !drag.edges.contains(&true) {
        let moved = to - drag.from;
        let limit = screen.bottom_right() - point(start.size.width, start.size.height);
        return Bounds::new((start.origin + moved).clamp(&screen.origin, &limit), start.size);
    }
    // The mouse stops within the last pixel, not at the border itself.
    let snap = |at: Pixels, border: Pixels| if at >= border - px(1.) { border } else { at };
    let to = point(snap(to.x, screen.right()), snap(to.y, screen.bottom()));
    let [left, top, right, bottom] = drag.edges;
    // To the mouse, not by its distance: an edge grabbed from outside must reach the screen border.
    let (x1, x2) = (if left { to.x } else { start.left() }, if right { to.x } else { start.right() });
    let (y1, y2) = (if top { to.y } else { start.top() }, if bottom { to.y } else { start.bottom() });
    Bounds::from_corners(point(x1.min(x2), y1.min(y2)), point(x1.max(x2), y1.max(y2))).intersect(&screen)
}

impl Render for Overlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.follow_monitor(window, cx);
        let message = self.other_index().and_then(|index| {
            let other = &self.others[index];
            if other.picture.is_some() {
                return None;
            }
            Some(match &other.error {
                Some(error) => format!("Could not load this screen: {error}"),
                None => "Loading screen…".into(),
            })
        });
        let entity = cx.entity();
        div()
            .id("overlay")
            .size_full()
            .relative()
            .text_color(rgb(TEXT))
            .text_sm()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .cursor(match (self.mode, self.pick) {
                (Mode::Image | Mode::Video, Pick::Area) => resize_cursor(self.hovered),
                _ => CursorStyle::Arrow,
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .child(
                canvas(|_, _, _| (), move |bounds, _, window, cx| entity.read(cx).paint(bounds, window))
                    .absolute()
                    .size_full(),
            )
            .when_some(message, |root, message| {
                root.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().px_4().py_2().rounded_lg().bg(rgb(PANEL)).child(message)),
                )
            })
            // While dragging, the panel would only be in the way.
            .when(self.drag.is_none(), |root| {
                let place = div().absolute().inset_0().p(px(48.)).flex();
                let place = match self.place % 3 {
                    0 => place.justify_start(),
                    1 => place.justify_center(),
                    _ => place.justify_end(),
                };
                let place = match self.place / 3 {
                    0 => place.items_start(),
                    1 => place.items_center(),
                    _ => place.items_end(),
                };
                root.child(place.child(self.panel(cx)))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{Desktop, Drag, Mode, dragged, edges_at, resize_cursor};
    use gpui::{Bounds, CursorStyle, Pixels, point, px, size};

    #[test]
    fn v_cycles_through_all_three_modes() {
        assert!(Mode::Image.next() == Mode::Video);
        assert!(Mode::Video.next() == Mode::Audio);
        assert!(Mode::Audio.next() == Mode::Image);
    }

    #[test]
    fn desktop_messages_keep_old_extensions_working() {
        let old: Desktop = serde_json::from_str(
            r#"{"dir":"capture","monitor":[0,0,100,100],"scale":1,"pointer":null,
                "windows":[],"video":false,"recording":false,"can_copy":true}"#,
        )
        .unwrap();
        assert!(!old.lazy_screens);
        assert!(!old.can_live_video);
        assert!(!old.can_capture_now);

        let new: Desktop = serde_json::from_str(
            r#"{"dir":"capture","monitor":[0,0,100,100],"scale":1,"pointer":null,
                "windows":[],"video":false,"recording":false,"can_copy":true,"can_live_video":true,"can_capture_now":true,"lazy_screens":true,
                "others":[{"monitor":[100,0,100,100],"monitor_scale":1,"file":"screen-1.png"}]}"#,
        )
        .unwrap();
        assert!(new.lazy_screens);
        assert!(new.can_live_video);
        assert!(new.can_capture_now);
        assert_eq!(new.others.len(), 1);

        let target: super::Target = serde_json::from_str(
            r#"{"id":1,"title":"Window","app":"App","rect":[1,2,3,4],
                "buffer":[-5,-6,13,14]}"#,
        )
        .unwrap();
        assert_eq!(target.buffer, Some([-5., -6., 13., 14.]));
    }

    fn bounds(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    #[test]
    fn dragging_stays_on_screen_and_can_flip() {
        let screen = bounds(0., 0., 100., 100.);
        let start = bounds(20., 20., 40., 40.);
        let drag = |edges, x, y| dragged(Drag { edges, from: point(px(60.), px(60.)), start }, point(px(x), px(y)), screen);
        assert_eq!(drag([false; 4], 500., 70.), bounds(60., 30., 40., 40.));
        assert_eq!(drag([false, false, true, true], 90., 500.), bounds(20., 20., 70., 80.));
        assert_eq!(drag([false, false, true, false], 10., 60.), bounds(10., 20., 10., 40.));
        // Grabbed 10 pixels outside the edge.
        let from = point(px(70.), px(40.));
        let drag = Drag { edges: [false, false, true, false], from, start };
        assert_eq!(dragged(drag, point(px(99.), px(40.)), screen), bounds(20., 20., 80., 40.));
    }

    #[test]
    fn edges_and_corners_have_their_own_cursor() {
        let cursor = |area, x, y| resize_cursor(edges_at(area, point(px(x), px(y))));
        let area = bounds(100., 100., 200., 200.);
        for (x, y, expected) in [
            (100., 100., CursorStyle::ResizeUpLeftDownRight),
            (300., 300., CursorStyle::ResizeUpLeftDownRight),
            (300., 100., CursorStyle::ResizeUpRightDownLeft),
            (100., 300., CursorStyle::ResizeUpRightDownLeft),
            (100., 200., CursorStyle::ResizeLeftRight),
            (300., 200., CursorStyle::ResizeLeftRight),
            (200., 100., CursorStyle::ResizeUpDown),
            (200., 300., CursorStyle::ResizeUpDown),
            (200., 200., CursorStyle::Crosshair),
            (50., 100., CursorStyle::Crosshair),
        ] {
            assert_eq!(cursor(area, x, y), expected, "at {x}, {y}");
        }
        // Small enough for both sides to be in reach.
        assert_eq!(edges_at(bounds(0., 0., 10., 10.), point(px(9.), px(9.))), [false, false, true, true]);
    }
}
