//! Everything the GNOME extension would do, for when it is missing or disabled.

use crate::become_command;
use crate::editor::TEMP_FOLDER;
use crate::overlay::{self, Desktop};
use crate::record::{self, Area, Job};
use crate::ui::*;
use anyhow::{Context as _, Result};
use gpui::{prelude::*, *};
use image::RgbaImage;
use std::collections::HashMap;
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

type Properties = HashMap<String, OwnedValue>;
type MonitorName = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Properties);
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorName>, Properties);
type DisplayState = (u32, Vec<(MonitorName, Vec<Mode>, Properties)>, Vec<LogicalMonitor>, Properties);

/// Started by the user, for example from the app grid.
pub fn run() -> Result<()> {
    let bus = Connection::session()?;
    wait_for_overview(&bus);
    let extension = Proxy::new(&bus, "org.gnome.Shell", "/io/github/vquand/GnomeCapt", "io.github.vquand.GnomeCapt")?;
    if extension.call::<_, _, ()>("Capture", &()).is_ok() {
        return Ok(());
    }
    overlay::run_with(capture_monitors)
}

/// The app grid must be gone before the picture is taken.
fn wait_for_overview(bus: &Connection) {
    let Ok(shell) = Proxy::new(bus, "org.gnome.Shell", "/org/gnome/Shell", "org.gnome.Shell") else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && shell.get_property::<bool>("OverviewActive").unwrap_or(false) {
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn capture_monitors() -> Result<Vec<(Desktop, RgbaImage)>> {
    let bus = Connection::session()?;
    let name = "org.gnome.Mutter.DisplayConfig";
    let state: DisplayState = Proxy::new(&bus, name, "/org/gnome/Mutter/DisplayConfig", name)?
        .call("GetCurrentState", &())
        .context("cannot list the monitors")?;
    let dir = dirs::runtime_dir().context("no runtime folder")?.join(TEMP_FOLDER);
    let captures: Vec<_> = monitor_areas(&state)
        .into_iter()
        .map(|rect| {
            std::thread::spawn(move || record::still(&Area { rect, pixels: [0, 0], pointer: false, window: None }).map(|png| (rect, png)))
        })
        .collect();
    let screens: Vec<_> = captures
        .into_iter()
        .map(|capture| {
            let (rect, png) = capture.join().map_err(|_| anyhow::anyhow!("capture crashed"))??;
            let image = image::load_from_memory(&png)?.to_rgba8();
            let scale = image.width() as f32 / rect[2] as f32;
            Ok((Desktop::plain(dir.join(std::process::id().to_string()), rect, scale), image))
        })
        .collect::<Result<_>>()?;
    anyhow::ensure!(!screens.is_empty(), "no monitor found");
    Ok(screens)
}

/// `[x, y, width, height]` of each monitor in logical pixels.
fn monitor_areas((_, monitors, logical, _): &DisplayState) -> Vec<[i32; 4]> {
    logical
        .iter()
        .filter_map(|(x, y, scale, transform, _, names, _)| {
            let (_, modes, _) = monitors.iter().find(|(name, ..)| Some(name) == names.first())?;
            let mode = modes.iter().find(|mode| {
                mode.6.get("is-current").is_some_and(|value| bool::try_from(value).unwrap_or(false))
            })?;
            let [width, height] = [mode.1, mode.2].map(|v| (v as f64 / scale).round() as i32);
            // Odd transforms are turned by 90 degrees.
            Some(if transform % 2 == 1 { [*x, *y, height, width] } else { [*x, *y, width, height] })
        })
        .collect()
}

/// Show a notification and wait for its buttons. `text` is a path, or an error if `kind` is "failed".
pub fn notify(kind: &str, text: &str) -> Result<()> {
    let bus = Connection::session()?;
    let name = "org.freedesktop.Notifications";
    let server = Proxy::new(&bus, name, "/org/freedesktop/Notifications", name)?;
    let signals = server.receive_all_signals()?;
    let file_name = std::path::Path::new(text).file_name().unwrap_or_default().to_string_lossy();
    let (title, body, actions): (_, &str, &[&str]) = match kind {
        "failed" => ("Screen capture failed", text, &[]),
        "image" => (
            "Screenshot saved",
            &file_name,
            &["default", "View", "files", "Open in Files", "view", "View", "annotate", "Annotate"],
        ),
        _ => (
            "Recording saved",
            &file_name,
            &["default", "View", "files", "Open in Files", "view", "View", "trim", "Edit"],
        ),
    };
    let hints = HashMap::from([("desktop-entry", Value::from("gnome-capt"))]);
    // The server may read the body as markup.
    let body = body.replace('&', "&amp;").replace('<', "&lt;");
    let id: u32 = server.call(
        "Notify",
        &("Screen Capture", 0u32, "applets-screenshooter", title, body, actions, hints, -1i32),
    )?;
    for signal in signals {
        let header = signal.header();
        let member = header.member().map(|member| member.as_str()).unwrap_or_default();
        match member {
            "ActivationToken" => {
                let (from, token): (u32, String) = signal.body().deserialize()?;
                if from == id {
                    // Lets the next window take the focus. No other thread reads the environment here.
                    unsafe { std::env::set_var("XDG_ACTIVATION_TOKEN", token) };
                }
            }
            "ActionInvoked" => {
                let (from, action): (u32, String) = signal.body().deserialize()?;
                if from != id {
                    continue;
                }
                match action.as_str() {
                    "annotate" => become_command(&["annotate", text]),
                    "trim" => become_command(&["trim", text, kind]),
                    "files" => {
                        let name = "org.freedesktop.FileManager1";
                        let uri = url_of(text);
                        let token = std::env::var("XDG_ACTIVATION_TOKEN").unwrap_or_default();
                        Proxy::new(&bus, name, "/org/freedesktop/FileManager1", name)?
                            .call::<_, _, ()>("ShowItems", &(vec![uri], token))?;
                    }
                    _ => {
                        Command::new("gio").args(["open", text]).status().context("cannot run gio")?;
                    }
                }
                return Ok(());
            }
            "NotificationClosed" => {
                let (from, _): (u32, u32) = signal.body().deserialize()?;
                if from == id {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn url_of(path: &str) -> String {
    let escaped: String = path
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("file://{escaped}")
}

/// The time and a stop button. An app cannot keep its window on top or in a corner
/// on Wayland; the extension draws its own island that can.
struct RecordingWindow {
    start: Instant,
    stop: Sender<()>,
}

pub fn recording_window(job: Job, stop: Sender<()>, stopped: Receiver<()>) -> Result<()> {
    let sender = stop.clone();
    let recording = std::thread::spawn(move || {
        // Let the overlay fade out first.
        std::thread::sleep(Duration::from_millis(400));
        if let Err(error) = record::run_until(job, sender, stopped) {
            crate::emit_failed(&error);
        }
    });
    // Closing the window stops the recording. The process lives on until the file is done.
    let closed = stop.clone();
    gpui_platform::application().with_assets(Assets).run(move |cx| {
        let options = WindowOptions { is_resizable: false, ..window_options("Recording", size(px(130.), px(52.)), cx) };
        // If it fails, the exit makes GStreamer finish the file.
        let opened = cx.open_window(options, move |_, cx| {
            cx.new(|cx| {
                cx.spawn(async move |this: WeakEntity<RecordingWindow>, cx| {
                    while this.update(cx, |_, cx| cx.notify()).is_ok() {
                        cx.background_executor().timer(Duration::from_millis(500)).await;
                    }
                })
                .detach();
                RecordingWindow { start: Instant::now(), stop }
            })
        });
        exit_if_failed(opened, cx);
    });
    let _ = closed.send(());
    let _ = recording.join();
    Ok(())
}

impl Render for RecordingWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let seconds = self.start.elapsed().as_secs();
        header()
            .size_full()
            .justify_between()
            .pl_4()
            .text_color(rgb(TEXT))
            .child(format!("{}:{:02}", seconds / 60, seconds % 60))
            .child(
                no_drag(filled("stop", DANGER))
                    .rounded_full()
                    .size(px(34.))
                    .child(div().size(px(12.)).rounded_sm().bg(rgb(TEXT)))
                    .aria_label("Stop and save")
                    .on_click(cx.listener(|this, _, window, _| {
                        let _ = this.stop.send(());
                        window.remove_window();
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Properties, monitor_areas, url_of};
    use zbus::zvariant::{OwnedValue, Value};

    #[test]
    fn monitor_sizes_are_logical_and_turned() {
        let name = |n: &str| (n.to_owned(), String::new(), String::new(), String::new());
        let current = || Properties::from([("is-current".into(), OwnedValue::try_from(Value::from(true)).unwrap())]);
        let mode = |w, h, properties| (String::new(), w, h, 60., 1., vec![], properties);
        let state = (
            0,
            vec![
                (name("A"), vec![mode(800, 600, Properties::new()), mode(3840, 2160, current())], Properties::new()),
                (name("B"), vec![mode(1920, 1080, current())], Properties::new()),
            ],
            vec![
                (0, 0, 1.5, 0, true, vec![name("A")], Properties::new()),
                (2560, 0, 1., 1, false, vec![name("B")], Properties::new()),
            ],
            Properties::new(),
        );
        assert_eq!(monitor_areas(&state), [[0, 0, 2560, 1440], [2560, 0, 1080, 1920]]);
    }

    #[test]
    fn urls_are_escaped() {
        assert_eq!(url_of("/a b/ế#.png"), "file:///a%20b/%E1%BA%BF%23.png");
    }
}
