//! Trim saved video or audio recordings without re-encoding the kept media.

use crate::editor::TEMP_FOLDER;
use crate::ui::*;
use crate::{emit, emit_saved, has_extension};
use anyhow::{Context as _, Result, bail, ensure};
use gpui::{prelude::*, *};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
struct Segment {
    start: f64,
    end: f64,
}

impl Segment {
    const MIN: f64 = 0.001;
}

fn merge(mut segments: Vec<Segment>) -> Vec<Segment> {
    segments.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<Segment> = Vec::new();
    for segment in segments {
        if segment.end - segment.start <= Segment::MIN {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && segment.start <= last.end + Segment::MIN
        {
            last.end = last.end.max(segment.end);
        } else {
            merged.push(segment);
        }
    }
    merged
}

fn cut_before(segments: &[Segment], at: f64) -> Vec<Segment> {
    merge(
        segments
            .iter()
            .filter_map(|s| (s.end > at).then_some(Segment { start: s.start.max(at), end: s.end }))
            .collect(),
    )
}

fn cut_after(segments: &[Segment], at: f64) -> Vec<Segment> {
    merge(
        segments
            .iter()
            .filter_map(|s| (s.start < at).then_some(Segment { start: s.start, end: s.end.min(at) }))
            .collect(),
    )
}

fn cut_range(segments: &[Segment], from: f64, to: f64) -> Vec<Segment> {
    let (from, to) = (from.min(to), from.max(to));
    let mut kept = Vec::new();
    for segment in segments {
        if segment.start < from {
            kept.push(Segment { start: segment.start, end: segment.end.min(from) });
        }
        if segment.end > to {
            kept.push(Segment { start: segment.start.max(to), end: segment.end });
        }
    }
    merge(kept)
}

fn is_full(segments: &[Segment], duration: f64) -> bool {
    segments.len() == 1 && (segments[0].start - 0.).abs() < 1e-4 && (segments[0].end - duration).abs() < 1e-4
}

fn concat_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn playlist(file: &Path, segments: &[Segment]) -> String {
    let mut text = String::new();
    for segment in segments {
        text.push_str(&format!(
            "file {}\ninpoint {:.6}\noutpoint {:.6}\n",
            concat_quote(file),
            segment.start,
            segment.end
        ));
    }
    text
}

fn write_trim(source: &Path, segments: &[Segment], output: &Path) -> Result<()> {
    let list_path = runtime_dir()?.join(format!("trim-{}.txt", std::process::id()));
    std::fs::create_dir_all(runtime_dir()?)?;
    std::fs::write(&list_path, playlist(source, segments))
        .with_context(|| format!("cannot write {}", list_path.display()))?;
    let format = output.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
    let codec = if format == "flac" { vec!["-c:a", "flac"] } else { vec!["-c", "copy"] };
    let result = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list_path)
        .args(["-map", "0"])
        .args(&codec)
        .arg(output)
        .output()
        .context("cannot run ffmpeg");
    let _ = std::fs::remove_file(&list_path);
    let output_result = result?;
    if !output_result.status.success() {
        let message = String::from_utf8_lossy(&output_result.stderr);
        let _ = std::fs::remove_file(output);
        bail!("ffmpeg failed: {}", message.trim());
    }
    Ok(())
}

fn probe_duration(file: &Path) -> Result<f64> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(file)
        .output()
        .context("cannot run ffprobe")?;
    ensure!(
        output.status.success(),
        "cannot read recording: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let duration: f64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .context("cannot read recording duration")?;
    ensure!(duration.is_finite() && duration > 0., "recording is empty");
    Ok(duration)
}

fn runtime_dir() -> Result<PathBuf> {
    Ok(dirs::runtime_dir().context("no runtime folder")?.join(TEMP_FOLDER))
}

fn preview_path(source: &Path) -> Result<PathBuf> {
    let ext = source.extension().and_then(|ext| ext.to_str()).unwrap_or("mp4");
    Ok(runtime_dir()?.join(format!("trim-preview-{}.{}", std::process::id(), ext)))
}

fn unique_output(source: &Path) -> Result<PathBuf> {
    let parent = source.parent().context("recording has no folder")?;
    let stem = source.file_stem().and_then(|stem| stem.to_str()).context("recording has no name")?;
    let ext = source.extension().and_then(|ext| ext.to_str()).context("recording has no format")?;
    let mut path = parent.join(format!("{stem} trimmed.{ext}"));
    let mut n = 1;
    while path.exists() {
        path = parent.join(format!("{stem} trimmed-{n}.{ext}"));
        n += 1;
    }
    Ok(path)
}

fn format_time(seconds: f64) -> String {
    let seconds = seconds.max(0.);
    let minutes = (seconds / 60.).floor() as u64;
    format!("{minutes}:{:04.1}", seconds - minutes as f64 * 60.)
}

struct Trim {
    focus: FocusHandle,
    source: PathBuf,
    kind: String,
    duration: f64,
    segments: Vec<Segment>,
    history: Vec<Vec<Segment>>,
    selection: Option<(f64, f64)>,
    dragging: Option<f64>,
    timeline: Option<Bounds<Pixels>>,
    playback: Option<Child>,
    playing: Option<&'static str>,
    preview: Option<PathBuf>,
    error: Option<String>,
}

pub fn run(file: PathBuf, kind: String) -> Result<()> {
    ensure!(kind == "video" || kind == "audio", "unknown recording kind {kind}");
    let duration = probe_duration(&file)?;
    if has_extension() {
        emit(json!({"event": "annotating"}));
    }
    let title = if kind == "video" { "Trim video" } else { "Trim audio" };
    gpui_platform::application().with_assets(Assets).run(move |cx| {
        let options = WindowOptions {
            window_min_size: Some(size(px(560.), px(320.))),
            ..window_options(title, size(px(780.), px(430.)), cx)
        };
        let source = file.clone();
        let kind = kind.clone();
        let opened = cx.open_window(options, move |window, cx| {
            let trim = cx.new(|cx| Trim::new(source, kind, duration, cx));
            window.focus(&trim.read(cx).focus.clone(), cx);
            trim
        });
        exit_if_failed(opened, cx);
    });
    Ok(())
}

impl Trim {
    fn new(source: PathBuf, kind: String, duration: f64, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            source,
            kind,
            duration,
            segments: vec![Segment { start: 0., end: duration }],
            history: Vec::new(),
            selection: None,
            dragging: None,
            timeline: None,
            playback: None,
            playing: None,
            preview: None,
            error: None,
        }
    }

    fn modified(&self) -> bool {
        !is_full(&self.segments, self.duration)
    }

    fn stop_playback(&mut self) {
        if let Some(mut child) = self.playback.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.playing = None;
    }

    fn remove_preview(&mut self) {
        if let Some(path) = self.preview.take() {
            let _ = std::fs::remove_file(path);
        }
    }

    fn invalidate_preview(&mut self) {
        self.stop_playback();
        self.remove_preview();
    }

    fn apply_cut(&mut self, next: Vec<Segment>, cx: &mut Context<Self>) {
        let next = merge(next);
        if next.is_empty() || next == self.segments {
            return;
        }
        self.history.push(self.segments.clone());
        self.segments = next;
        self.invalidate_preview();
        self.error = None;
        cx.notify();
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let Some(previous) = self.history.pop() else {
            return;
        };
        self.segments = previous;
        self.invalidate_preview();
        self.error = None;
        cx.notify();
    }

    fn cut_before_selection(&mut self, cx: &mut Context<Self>) {
        if let Some((start, _)) = self.selection {
            let next = cut_before(&self.segments, start);
            self.apply_cut(next, cx);
        }
    }

    fn cut_selection(&mut self, cx: &mut Context<Self>) {
        if let Some((start, end)) = self.selection
            && end - start > Segment::MIN
        {
            let next = cut_range(&self.segments, start, end);
            self.apply_cut(next, cx);
        }
    }

    fn cut_after_selection(&mut self, cx: &mut Context<Self>) {
        if let Some((_, end)) = self.selection {
            let next = cut_after(&self.segments, end);
            self.apply_cut(next, cx);
        }
    }

    fn play_path(&mut self, path: &Path, label: &'static str, cx: &mut Context<Self>) {
        self.stop_playback();
        match Command::new("gst-play-1.0")
            .args(["--no-interactive", "--quiet"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                self.playback = Some(child);
                self.playing = Some(label);
                self.error = None;
                cx.spawn(async move |weak, cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_millis(250)).await;
                        let done = weak
                            .update(cx, |this, cx| {
                                if let Some(child) = &mut this.playback {
                                    if child.try_wait().ok().flatten().is_some() {
                                        this.playback = None;
                                        this.playing = None;
                                        cx.notify();
                                        return true;
                                    }
                                    false
                                } else {
                                    true
                                }
                            })
                            .unwrap_or(true);
                        if done {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(error) => {
                self.playing = None;
                self.error = Some(format!("cannot start playback: {error}"));
            }
        }
        cx.notify();
    }

    fn play_all(&mut self, cx: &mut Context<Self>) {
        let source = self.source.clone();
        self.play_path(&source, "original", cx);
    }

    fn play_edited(&mut self, cx: &mut Context<Self>) {
        if !self.modified() {
            self.play_all(cx);
            return;
        }
        if let Some(preview) = self.preview.clone() {
            self.play_path(&preview, "edited", cx);
            return;
        }
        let output = match preview_path(&self.source) {
            Ok(path) => path,
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        if let Err(error) = write_trim(&self.source, &self.segments, &output) {
            self.error = Some(format!("{error:#}"));
            cx.notify();
            return;
        }
        self.preview = Some(output);
        self.play_edited(cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.stop_playback();
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.modified() {
            return;
        }
        let output = match unique_output(&self.source) {
            Ok(path) => path,
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        self.stop_playback();
        let result = match &self.preview {
            Some(preview) => std::fs::copy(preview, &output).map(|_| ()).with_context(|| format!("cannot write {}", output.display())),
            None => write_trim(&self.source, &self.segments, &output),
        };
        match result {
            Ok(()) => {
                self.remove_preview();
                emit_saved(&output, &self.kind);
                window.remove_window();
            }
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                cx.notify();
            }
        }
    }

    fn time_at(&self, x: Pixels) -> f64 {
        let Some(bounds) = self.timeline else {
            return 0.;
        };
        let left = bounds.left() + px(8.);
        let width = (bounds.size.width - px(16.)).max(px(1.));
        let fraction = (f32::from(x - left) / f32::from(width)).clamp(0., 1.);
        fraction as f64 * self.duration
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if self.timeline.is_none_or(|bounds| !bounds.contains(&event.position)) {
            return;
        }
        let time = self.time_at(event.position.x);
        self.selection = Some((time, time));
        self.dragging = Some(time);
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let Some(anchor) = self.dragging else {
            return;
        };
        let time = self.time_at(event.position.x);
        self.selection = Some((anchor.min(time), anchor.max(time)));
        cx.notify();
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.dragging.take().is_some() {
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.control {
            match event.keystroke.key.as_str() {
                "z" => self.undo(cx),
                "s" => self.save(window, cx),
                _ => return,
            }
        } else {
            match event.keystroke.key.as_str() {
                "escape" => window.remove_window(),
                "space" => self.play_edited(cx),
                "delete" | "backspace" => self.cut_selection(cx),
                _ => return,
            }
        }
        cx.stop_propagation();
    }

    fn paint_timeline(&self, bounds: Bounds<Pixels>, window: &mut Window) {
        let bar = Bounds::new(
            bounds.origin + point(px(8.), px(20.)),
            size((bounds.size.width - px(16.)).max(px(1.)), px(44.)),
        );
        window.paint_quad(fill(bar, rgb(0x28282c)).corner_radii(px(8.)));
        let map = |time: f64| bar.left() + bar.size.width * (time / self.duration).clamp(0., 1.) as f32;
        for segment in &self.segments {
            let (left, right) = (map(segment.start), map(segment.end));
            if right > left {
                let piece = Bounds::new(point(left, bar.top()), size((right - left).max(px(1.)), bar.size.height));
                window.paint_quad(fill(piece, rgb(ACCENT)).corner_radii(px(4.)));
            }
        }
        if let Some((start, end)) = self.selection {
            let (left, right) = (map(start), map(end));
            if right - left > px(1.) {
                let selected = Bounds::new(point(left, bar.top()), size(right - left, bar.size.height));
                window.paint_quad(fill(selected, rgba(0xffffff40)));
                window.paint_quad(outline(selected, rgb(TEXT), BorderStyle::Solid));
            } else {
                let line = Bounds::new(point(left - px(1.), bar.top()), size(px(2.), bar.size.height));
                window.paint_quad(fill(line, rgb(TEXT)));
            }
        }
        window.paint_quad(outline(bar, rgb(RAISED), BorderStyle::Solid));
    }
}

impl Drop for Trim {
    fn drop(&mut self) {
        self.stop_playback();
        self.remove_preview();
    }
}

impl Render for Trim {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let modified = self.modified();
        let selection = self.selection;
        let has_selection = selection.is_some();
        let has_range = selection.is_some_and(|(start, end)| end - start > Segment::MIN);
        let file_name = self.source.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let info = match selection {
            Some((start, end)) => format!(
                "Duration {} · selected {} – {}",
                format_time(self.duration),
                format_time(start),
                format_time(end)
            ),
            None => format!("Duration {} · drag on the timeline to choose a cut", format_time(self.duration)),
        };
        let status = self
            .error
            .clone()
            .or_else(|| self.playing.map(|label| format!("Playing {label}…")));
        let entity = cx.entity();
        let timeline = canvas(
            {
                let entity = entity.clone();
                move |bounds, _, cx| {
                    entity.update(cx, |this, _| this.timeline = Some(bounds));
                }
            },
            move |bounds, _, window, cx| {
                entity.read(cx).paint_timeline(bounds, window);
            },
        )
        .size_full();
        let cut_before = {
            let mut b = button("cut-before", false).px_3().child("Cut before");
            if has_selection {
                b = b.on_click(cx.listener(|this, _, _, cx| this.cut_before_selection(cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        };
        let cut_selection = {
            let mut b = button("cut-selection", false).px_3().child("Cut selected");
            if has_range {
                b = b.on_click(cx.listener(|this, _, _, cx| this.cut_selection(cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        };
        let cut_after = {
            let mut b = button("cut-after", false).px_3().child("Cut after");
            if has_selection {
                b = b.on_click(cx.listener(|this, _, _, cx| this.cut_after_selection(cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        };
        let undo = {
            let mut b = icon_button("undo", "Undo cut", false);
            if self.history.is_empty() {
                b = b.opacity(0.4);
            } else {
                b = b.on_click(cx.listener(|this, _, _, cx| this.undo(cx)));
            }
            b
        };
        let save = button("trim-save", modified)
            .px_4()
            .child("Save")
            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx)));
        let playing = self.playback.is_some();
        let stop = if playing {
            Some(
                button("stop-playback", false)
                    .px_3()
                    .child("Stop")
                    .aria_label("Stop playback")
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
            )
        } else {
            None
        };
        div()
            .id("trim")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(0x1d1d20))
            .text_color(rgb(TEXT))
            .text_sm()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .child(
                header()
                    .child(icon(if self.kind == "audio" { "wave" } else { "video" }))
                    .child(div().min_w_0().truncate().px_1().child(file_name))
                    .child(div().flex_1())
                    .child(no_drag(undo))
                    .child(no_drag(save))
                    .child(no_drag(icon_button("close", "Close", false)).on_click(|_, window, _| window.remove_window())),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .child(div().text_color(rgb(0xc0bfbc)).child(info))
                    .child(
                        div()
                            .id("trim-timeline")
                            .h(px(84.))
                            .w_full()
                            .cursor(CursorStyle::Crosshair)
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                            .child(timeline),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                button("play-all", false)
                                    .px_3()
                                    .child("Play all")
                                    .on_click(cx.listener(|this, _, _, cx| this.play_all(cx))),
                            )
                            .child(
                                button("play-edited", false)
                                    .px_3()
                                    .child("Play edited")
                                    .on_click(cx.listener(|this, _, _, cx| this.play_edited(cx))),
                            )
                            .when_some(stop, |row, stop| row.child(no_drag(stop))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(cut_before)
                            .child(cut_selection)
                            .child(cut_after),
                    )
                    .when_some(status, |root, status| {
                        root.child(div().text_color(rgb(0xc0bfbc)).child(status))
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Segment, cut_after, cut_before, cut_range, is_full, playlist};
    use std::path::Path;

    fn seg(start: f64, end: f64) -> Segment {
        Segment { start, end }
    }

    #[test]
    fn cuts_remove_only_the_selected_seconds() {
        let full = [seg(0., 12.)];
        assert_eq!(cut_range(&full, 4., 8.), vec![seg(0., 4.), seg(8., 12.)]);
        assert_eq!(cut_before(&full, 4.), vec![seg(4., 12.)]);
        assert_eq!(cut_after(&full, 8.), vec![seg(0., 8.)]);
        let cut = cut_range(&full, 4., 8.);
        assert_eq!(cut_range(&cut, 1., 2.), vec![seg(0., 1.), seg(2., 4.), seg(8., 12.)]);
        assert_eq!(cut_range(&cut, 3., 9.), vec![seg(0., 3.), seg(9., 12.)]);
    }

    #[test]
    fn playlist_quotes_paths_and_orders_segments() {
        let text = playlist(Path::new("/tmp/a'b.mp4"), &[seg(0., 2.), seg(4., 6.)]);
        assert!(text.contains("file '/tmp/a'\\''b.mp4'"));
        assert_eq!(text.matches("inpoint").count(), 2);
        assert!(text.contains("inpoint 4.000000\noutpoint 6.000000"));
    }

    #[test]
    fn full_recording_is_unchanged_only_for_one_complete_segment() {
        assert!(is_full(&[seg(0., 12.)], 12.));
        assert!(!is_full(&[seg(0., 6.), seg(8., 12.)], 12.));
        assert!(!is_full(&[seg(1., 12.)], 12.));
    }
}
