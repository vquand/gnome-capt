//! Trim saved video or audio recordings with exact cuts.

use crate::editor::TEMP_FOLDER;
use crate::ui::*;
use crate::{emit, emit_saved, has_extension};
use anyhow::{Context as _, Result, bail, ensure};
use gpui::{prelude::*, *};
use serde_json::{Value, json};
use image::RgbaImage;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
struct Segment {
    start: f64,
    end: f64,
}

impl Segment {
    const MIN: f64 = 0.001;
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Part {
    range: Segment,
    kept: bool,
    segment: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Handle {
    SelectionStart,
    SelectionEnd,
    Boundary(usize),
}

#[derive(Clone, Copy)]
struct SelectionDrag {
    anchor: f64,
    start_x: f32,
    moved: bool,
    part: Option<Part>,
}

#[derive(Clone, Copy)]
struct PartDrag {
    index: usize,
    start_time: f64,
    start_x: f32,
    moved: bool,
    part: Part,
}

#[derive(Clone, Copy)]
struct HandleDrag {
    handle: Handle,
    start_x: f32,
    offset: f64,
    moved: bool,
}

const PART_MIN: f64 = Segment::MIN * 2.;
const DRAG_THRESHOLD: f32 = 2.;

const REMOVED: u32 = 0x3b3237;
const REMOVED_SELECTED: u32 = 0x60404a;
const HANDLE: u32 = 0xd8d8de;
const PLAYHEAD: u32 = 0xffa62b;
const TIMELINE_TOP: f32 = 30.;
const TIMELINE_HEIGHT: f32 = 44.;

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

fn is_modified(segments: &[Segment], duration: f64, muted: bool) -> bool {
    muted || !is_full(segments, duration)
}

fn drag_exceeded(start_x: f32, x: f32) -> bool {
    (x - start_x).abs() > DRAG_THRESHOLD
}

fn nearest_handle(pointer: f32, handles: &[(Handle, f32)]) -> Option<Handle> {
    let mut best: Option<(f32, Handle)> = None;
    for (index, &(handle, x)) in handles.iter().enumerate() {
        let mut radius = 11f32;
        for (other, &(_, other_x)) in handles.iter().enumerate() {
            if other == index {
                continue;
            }
            let gap = (other_x - x).abs();
            if gap > 0.5 {
                radius = radius.min((gap / 2. - 1.).max(0.));
            }
        }
        let distance = (pointer - x).abs();
        if distance <= radius && best.is_none_or(|(best, _)| distance < best) {
            best = Some((distance, handle));
        }
    }
    best.map(|(_, handle)| handle)
}

fn edited_duration(segments: &[Segment]) -> f64 {
    segments.iter().map(|segment| segment.end - segment.start).sum()
}

fn edited_to_source(segments: &[Segment], elapsed: f64) -> f64 {
    let mut left = elapsed.max(0.);
    for segment in segments {
        let length = segment.end - segment.start;
        if left <= length {
            return segment.start + left.min(length);
        }
        left -= length;
    }
    segments.last().map_or(0., |segment| segment.end)
}

fn same_range(a: Segment, b: Segment) -> bool {
    (a.start - b.start).abs() < 1e-6 && (a.end - b.end).abs() < 1e-6
}

fn timeline_parts(segments: &[Segment], duration: f64) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut at = 0.;
    for (index, segment) in segments.iter().enumerate() {
        if segment.start > at + Segment::MIN {
            parts.push(Part {
                range: Segment { start: at, end: segment.start },
                kept: false,
                segment: None,
            });
        }
        let start = segment.start.max(at);
        let end = segment.end.min(duration);
        if end > start + Segment::MIN {
            parts.push(Part {
                range: Segment { start, end },
                kept: true,
                segment: Some(index),
            });
        }
        at = at.max(end);
    }
    if duration > at + Segment::MIN {
        parts.push(Part {
            range: Segment { start: at, end: duration },
            kept: false,
            segment: None,
        });
    }
    parts
}

fn parts_to_segments(parts: &[Part]) -> Vec<Segment> {
    merge(
        parts
            .iter()
            .filter(|part| part.kept)
            .map(|part| part.range)
            .collect(),
    )
}

fn drag_boundary(origin: &[Part], duration: f64, boundary: usize, time: f64) -> Vec<Segment> {
    if origin.is_empty() {
        return Vec::new();
    }
    let len = origin.len();
    let time = time.clamp(0., duration);
    let mut parts = origin.to_vec();
    if boundary == 0 {
        let end = origin[0].range.end;
        let max = (end - PART_MIN).max(0.);
        let at = time.clamp(0., max);
        if at > PART_MIN {
            let kept = !origin[0].kept;
            parts[0].range.start = at;
            parts.insert(
                0,
                Part {
                    range: Segment { start: 0., end: at },
                    kept,
                    segment: None,
                },
            );
        }
    } else if boundary == len {
        let start = origin[len - 1].range.start;
        let min = (start + PART_MIN).min(duration);
        let at = time.clamp(min, duration);
        if at < duration - PART_MIN {
            let kept = !origin[len - 1].kept;
            parts[len - 1].range.end = at;
            parts.push(Part {
                range: Segment { start: at, end: duration },
                kept,
                segment: None,
            });
        }
    } else {
        let left = origin[boundary - 1];
        let right = origin[boundary];
        if boundary == 1 && !left.kept && left.range.start <= PART_MIN && time <= PART_MIN {
            parts.remove(0);
            parts[0].range.start = 0.;
        } else if boundary + 1 == len
            && !right.kept
            && right.range.end >= duration - PART_MIN
            && time >= duration - PART_MIN
        {
            parts.pop();
            parts[boundary - 1].range.end = duration;
        } else {
            let min = left.range.start + PART_MIN;
            let max = (right.range.end - PART_MIN).max(min);
            let at = time.clamp(min, max);
            parts[boundary - 1].range.end = at;
            parts[boundary].range.start = at;
        }
    }
    parts_to_segments(&parts)
}

fn move_part(origin: &[Part], duration: f64, index: usize, delta: f64) -> Vec<Segment> {
    let Some(part) = origin.get(index).copied() else {
        return parts_to_segments(origin);
    };
    let len = origin.len();
    let (a, b) = (part.range.start, part.range.end);
    let min = if index > 0 {
        (origin[index - 1].range.start + PART_MIN - a).max(-a)
    } else {
        -a
    };
    let max = if index + 1 < len {
        (origin[index + 1].range.end - PART_MIN - b).min(duration - b)
    } else {
        duration - b
    };
    let delta = if min <= max { delta.clamp(min, max) } else { 0. };
    let mut parts = origin.to_vec();
    parts[index].range.start = a + delta;
    parts[index].range.end = b + delta;
    if index > 0 {
        parts[index - 1].range.end = a + delta;
    }
    if index + 1 < len {
        parts[index + 1].range.start = b + delta;
    }
    if index == 0 && a + delta > PART_MIN {
        parts.insert(
            0,
            Part {
                range: Segment { start: 0., end: a + delta },
                kept: !part.kept,
                segment: None,
            },
        );
    }
    if index + 1 == len && b + delta < duration - PART_MIN {
        parts.push(Part {
            range: Segment { start: b + delta, end: duration },
            kept: !part.kept,
            segment: None,
        });
    }
    parts_to_segments(&parts)
}

fn probe_streams(file: &Path) -> Result<(bool, bool)> {
    let output = Command::new("ffprobe")
        .args([
            "-v", "error", "-show_entries", "stream=codec_type:stream_disposition=attached_pic",
            "-of", "json",
        ])
        .arg(file)
        .output()
        .context("cannot run ffprobe")?;
    ensure!(
        output.status.success(),
        "cannot read recording: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let value: Value = serde_json::from_slice(&output.stdout).context("cannot read recording streams")?;
    let streams = value["streams"].as_array().context("recording has no streams")?;
    let mut video = false;
    let mut audio = false;
    for stream in streams {
        let attached = stream["disposition"]["attached_pic"].as_i64().unwrap_or(0) != 0;
        match stream["codec_type"].as_str().unwrap_or_default() {
            "video" if !attached => video = true,
            "audio" => audio = true,
            _ => {}
        }
    }
    ensure!(video || audio, "recording has no video or audio");
    Ok((video, audio))
}

const PREVIEW_MAX_WIDTH: u32 = 720;
const PREVIEW_MAX_HEIGHT: u32 = 360;

#[derive(Clone, Copy, Debug, PartialEq)]
enum DisplayOrientation {
    Identity,
    Rotate90,
    Rotate180,
    Rotate270,
    FlipH,
    FlipV,
    DiagonalUrLl,
    DiagonalUlLr,
}

impl DisplayOrientation {
    fn from_matrix(a: i64, b: i64, d: i64, e: i64) -> Option<Self> {
        match (a.signum(), b.signum(), d.signum(), e.signum()) {
            (1, 0, 0, 1) => Some(Self::Identity),
            (0, -1, 1, 0) => Some(Self::Rotate90),
            (-1, 0, 0, -1) => Some(Self::Rotate180),
            (0, 1, -1, 0) => Some(Self::Rotate270),
            (-1, 0, 0, 1) => Some(Self::FlipH),
            (1, 0, 0, -1) => Some(Self::FlipV),
            (0, -1, -1, 0) => Some(Self::DiagonalUrLl),
            (0, 1, 1, 0) => Some(Self::DiagonalUlLr),
            _ => None,
        }
    }

    fn from_rotation(rotation: f64) -> Self {
        match (rotation / 90.).round() as i64 {
            value if value.rem_euclid(4) == 1 => Self::Rotate90,
            value if value.rem_euclid(4) == 2 => Self::Rotate180,
            value if value.rem_euclid(4) == 3 => Self::Rotate270,
            _ => Self::Identity,
        }
    }

    fn is_identity(self) -> bool {
        self == Self::Identity
    }

    fn swaps_dimensions(self) -> bool {
        matches!(
            self,
            Self::Rotate90 | Self::Rotate270 | Self::DiagonalUrLl | Self::DiagonalUlLr
        )
    }

    fn videoflip_direction(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Rotate90 => "90l",
            Self::Rotate180 => "180",
            Self::Rotate270 => "90r",
            Self::FlipH => "horiz",
            Self::FlipV => "vert",
            Self::DiagonalUrLl => "ur-ll",
            Self::DiagonalUlLr => "ul-lr",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct VideoOrientation {
    size: [u32; 2],
    kind: DisplayOrientation,
}

fn parse_display_matrix(text: &str) -> Option<DisplayOrientation> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let Some((_, values)) = line.split_once(':') else {
            continue;
        };
        let numbers: Vec<i64> = values.split_whitespace().filter_map(|value| value.parse().ok()).collect();
        if numbers.len() >= 2 {
            rows.push(numbers);
        }
    }
    if rows.len() < 2 {
        return None;
    }
    DisplayOrientation::from_matrix(rows[0][0], rows[0][1], rows[1][0], rows[1][1])
}

fn probe_video_orientation(file: &Path) -> Result<VideoOrientation> {
    let output = Command::new("ffprobe")
        .args([
            "-v", "error", "-select_streams", "v:0", "-show_entries",
            "stream=width,height:stream_tags=rotate:stream_side_data=displaymatrix,rotation",
            "-of", "json",
        ])
        .arg(file)
        .output()
        .context("cannot run ffprobe")?;
    ensure!(
        output.status.success(),
        "cannot read recording: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let value: Value = serde_json::from_slice(&output.stdout).context("cannot read video size")?;
    let stream = value["streams"].get(0).context("video has no stream")?;
    let width = stream["width"].as_u64().context("video has no width")? as u32;
    let height = stream["height"].as_u64().context("video has no height")? as u32;
    let sides = stream["side_data_list"].as_array();
    let matrix = sides.and_then(|list| {
        list.iter()
            .find_map(|side| side["displaymatrix"].as_str().and_then(parse_display_matrix))
    });
    let kind = matrix
        .or_else(|| {
            let side_rotation = sides.and_then(|list| {
                list.iter().find_map(|side| {
                    side["rotation"]
                        .as_f64()
                        .or_else(|| side["rotation"].as_i64().map(|value| value as f64))
                })
            });
            let tag = &stream["tags"]["rotate"];
            let tag_rotation = tag
                .as_f64()
                .or_else(|| tag.as_str().and_then(|value| value.parse().ok()));
            side_rotation.or(tag_rotation).map(DisplayOrientation::from_rotation)
        })
        .unwrap_or(DisplayOrientation::Identity);
    let size = if kind.swaps_dimensions() { [height, width] } else { [width, height] };
    ensure!(size[0] > 0 && size[1] > 0, "video has no size");
    Ok(VideoOrientation { size, kind })
}

fn preview_size([width, height]: [u32; 2]) -> [u32; 2] {
    let scale = (PREVIEW_MAX_WIDTH as f32 / width as f32)
        .min(PREVIEW_MAX_HEIGHT as f32 / height as f32)
        .min(1.);
    let even = |value: u32| (value.max(1) & !1).max(2);
    [
        even((width as f32 * scale).round() as u32),
        even((height as f32 * scale).round() as u32),
    ]
}

fn playback_link_in(base: &Path, path: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(base).with_context(|| format!("cannot create {}", base.display()))?;
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty() && ext.chars().all(|character| character.is_ascii_alphanumeric()))
        .unwrap_or("media");
    let link = base.join(format!("trim-play-{}.{ext}", std::process::id()));
    match std::fs::remove_file(&link) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("cannot replace {}", link.display())),
    }
    let target = std::fs::canonicalize(path).with_context(|| format!("cannot open {}", path.display()))?;
    std::os::unix::fs::symlink(&target, &link)
        .with_context(|| format!("cannot link {}", link.display()))?;
    Ok(link)
}

fn playback_link(path: &Path) -> Result<PathBuf> {
    playback_link_in(&runtime_dir()?, path)
}

fn playback_started_line(line: &str) -> bool {
    line.contains("Setting pipeline to PLAYING") || line.contains("New clock:")
}

fn playback_args(
    path: &Path,
    size: Option<[u32; 2]>,
    has_audio: bool,
    orientation: DisplayOrientation,
) -> Vec<String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut args = Vec::new();
    if size.is_some() {
        args.push("-q".into());
    }
    args.extend([
        "filesrc".into(),
        format!("location={name}"),
        "!".into(),
        "decodebin".into(),
        "name=d".into(),
    ]);
    if let Some([width, height]) = size {
        args.extend([
            "d.".into(),
            "!".into(),
            "queue".into(),
            "!".into(),
            "videoconvert".into(),
            "!".into(),
            "videoflip".into(),
            format!("video-direction={}", orientation.videoflip_direction()),
            "!".into(),
            "videoconvert".into(),
            "!".into(),
            "videoscale".into(),
            "!".into(),
            format!("video/x-raw,format=RGBA,width={width},height={height}"),
            "!".into(),
            "fdsink".into(),
            "fd=1".into(),
            "sync=true".into(),
        ]);
    }
    if has_audio {
        args.extend([
            "d.".into(),
            "!".into(),
            "queue".into(),
            "!".into(),
            "audioconvert".into(),
            "!".into(),
            "audioresample".into(),
            "!".into(),
            "autoaudiosink".into(),
        ]);
    }
    args
}

fn filter_graph(input: usize, segments: &[Segment], has_video: bool, has_audio: bool) -> String {
    let mut graph = String::new();
    for (index, segment) in segments.iter().enumerate() {
        if has_video {
            graph.push_str(&format!(
                "[{input}:v:0]trim=start={:.6}:end={:.6},setpts=PTS-STARTPTS[v{index}];",
                segment.start, segment.end
            ));
        }
        if has_audio {
            graph.push_str(&format!(
                "[{input}:a:0]atrim=start={:.6}:end={:.6},asetpts=PTS-STARTPTS[a{index}];",
                segment.start, segment.end
            ));
        }
    }
    for index in 0..segments.len() {
        if has_video {
            graph.push_str(&format!("[v{index}]"));
        }
        if has_audio {
            graph.push_str(&format!("[a{index}]"));
        }
    }
    let count = segments.len();
    match (has_video, has_audio) {
        (true, true) => graph.push_str(&format!("concat=n={count}:v=1:a=1[v][a]")),
        (true, false) => graph.push_str(&format!("concat=n={count}:v=1:a=0[v]")),
        (false, true) => graph.push_str(&format!("concat=n={count}:v=0:a=1[a]")),
        (false, false) => unreachable!("probe_streams rejects empty recordings"),
    }
    graph
}

fn encoder_args(format: &str, has_video: bool, has_audio: bool) -> Vec<String> {
    let mut args = Vec::new();
    if has_video {
        if format == "webm" {
            args.extend(
                ["-c:v", "libvpx-vp9", "-crf", "24", "-b:v", "0", "-deadline", "good", "-cpu-used", "2", "-pix_fmt", "yuv420p"]
                    .map(String::from),
            );
        } else {
            args.extend(
                ["-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-pix_fmt", "yuv420p"]
                    .map(String::from),
            );
        }
    }
    if has_audio {
        let audio = match format {
            "flac" => vec!["-c:a", "flac"],
            "mp3" => vec!["-c:a", "libmp3lame", "-q:a", "2"],
            "opus" => vec!["-c:a", "libopus", "-b:a", "160k"],
            "wav" => vec!["-c:a", "pcm_s16le"],
            "webm" | "mkv" => vec!["-c:a", "libopus", "-b:a", "160k"],
            _ => vec!["-c:a", "aac", "-b:a", "192k"],
        };
        args.extend(audio.into_iter().map(String::from));
    }
    args
}

const KEY_TOLERANCE: f64 = 0.002;

#[derive(Clone, Copy, Debug, PartialEq)]
struct VideoPiece {
    range: Segment,
    copy: bool,
}

struct WorkDir(PathBuf);

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cleanup_stale_work_dirs(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(".gnome-capt-trim-") else {
            continue;
        };
        let Some(pid) = rest.split('-').next().and_then(|pid| pid.parse::<u32>().ok()) else {
            continue;
        };
        if pid == std::process::id() || Path::new("/proc").join(pid.to_string()).exists() {
            continue;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn work_dir(output: &Path) -> Result<WorkDir> {
    let base = output.parent().context("output has no folder")?;
    cleanup_stale_work_dirs(base);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for attempt in 0..100 {
        let path = base.join(format!(
            ".gnome-capt-trim-{}-{stamp}-{attempt}",
            std::process::id()
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(WorkDir(path)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("cannot create {}", path.display()));
            }
        }
    }
    bail!("cannot create trim work folder")
}

fn concat_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

struct VideoTiming {
    keyframes: Vec<f64>,
    frames: Vec<f64>,
}

fn video_timing(file: &Path) -> Result<VideoTiming> {
    let output = Command::new("ffprobe")
        .args([
            "-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time,flags",
            "-of", "csv=p=0",
        ])
        .arg(file)
        .output()
        .context("cannot run ffprobe")?;
    ensure!(
        output.status.success(),
        "cannot read video keyframes: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let mut keyframes = Vec::new();
    let mut frames = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.trim().split(',');
        let time = fields.next().and_then(|value| value.parse::<f64>().ok());
        let flags = fields.next().unwrap_or("");
        if let Some(time) = time
            && time.is_finite()
            && time >= -KEY_TOLERANCE
        {
            let time = time.max(0.);
            frames.push(time);
            if flags.contains('K') {
                keyframes.push(time);
            }
        }
    }
    let sort = |values: &mut Vec<f64>| {
        values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    };
    sort(&mut frames);
    sort(&mut keyframes);
    keyframes.dedup_by(|a, b| (*a - *b).abs() <= KEY_TOLERANCE);
    Ok(VideoTiming { keyframes, frames })
}

fn frame_count_between(frames: &[f64], start: f64, end: f64) -> usize {
    frames
        .iter()
        .filter(|&&time| time >= start - KEY_TOLERANCE && time < end - KEY_TOLERANCE)
        .count()
}

fn smart_copy_supported(source: &Path, format: &str) -> Result<bool> {
    let output = Command::new("ffprobe")
        .args([
            "-v", "error", "-select_streams", "v:0", "-show_entries",
            "stream=codec_name,profile,pix_fmt", "-of", "json",
        ])
        .arg(source)
        .output()
        .context("cannot run ffprobe")?;
    ensure!(
        output.status.success(),
        "cannot read video codec: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let value: Value = serde_json::from_slice(&output.stdout).context("cannot read video codec")?;
    let stream = value["streams"].get(0).context("video has no stream")?;
    let codec = stream["codec_name"].as_str().unwrap_or_default();
    let profile = stream["profile"].as_str().unwrap_or_default();
    let pixel = stream["pix_fmt"].as_str().unwrap_or_default();
    Ok(match format {
        "mp4" | "mkv" => codec == "h264" && profile == "High" && pixel == "yuv420p",
        "webm" => codec == "vp9" && profile == "Profile 0" && pixel == "yuv420p",
        _ => false,
    })
}

fn plan_video_pieces(segments: &[Segment], duration: f64, keyframes: &[f64]) -> Vec<VideoPiece> {
    let mut pieces = Vec::new();
    for segment in segments {
        let (start, end) = (segment.start, segment.end);
        if end - start <= Segment::MIN {
            continue;
        }
        let start_key = keyframes
            .iter()
            .copied()
            .find(|&key| (key - start).abs() <= KEY_TOLERANCE)
            .or_else(|| {
                keyframes
                    .iter()
                    .copied()
                    .find(|&key| key > start + KEY_TOLERANCE)
            });
        let end_key = if (duration - end).abs() <= KEY_TOLERANCE {
            Some(duration)
        } else if keyframes.iter().any(|&key| (key - end).abs() <= KEY_TOLERANCE) {
            Some(end)
        } else {
            keyframes
                .iter()
                .rev()
                .copied()
                .find(|&key| key < end - KEY_TOLERANCE)
        };
        match (start_key, end_key) {
            (Some(copy_start), Some(copy_end)) if copy_start < copy_end - KEY_TOLERANCE => {
                if start < copy_start - KEY_TOLERANCE {
                    pieces.push(VideoPiece {
                        range: Segment { start, end: copy_start },
                        copy: false,
                    });
                }
                pieces.push(VideoPiece {
                    range: Segment { start: copy_start, end: copy_end },
                    copy: true,
                });
                if copy_end < end - KEY_TOLERANCE {
                    pieces.push(VideoPiece {
                        range: Segment { start: copy_end, end },
                        copy: false,
                    });
                }
            }
            _ => pieces.push(VideoPiece { range: *segment, copy: false }),
        }
    }
    pieces
}

fn run_ffmpeg(command: &mut Command) -> Result<()> {
    let output = command.output().context("cannot run ffmpeg")?;
    if !output.status.success() {
        bail!("ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

fn write_full(
    source: &Path,
    segments: &[Segment],
    muted: bool,
    has_video: bool,
    has_audio: bool,
    format: &str,
    output: &Path,
) -> Result<()> {
    let keep_audio = has_audio && !(muted && has_video);
    let graph = filter_graph(0, segments, has_video, keep_audio);
    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-y", "-i"])
        .arg(source)
        .args(["-filter_complex", &graph]);
    if has_video {
        command.args(["-map", "[v]"]);
    }
    if keep_audio {
        command.args(["-map", "[a]"]);
    }
    command
        .args(encoder_args(format, has_video, keep_audio))
        .arg(output);
    run_ffmpeg(&mut command)
}

struct SmartCut<'a> {
    pieces: &'a [VideoPiece],
    frames: &'a [f64],
}

fn write_smart_video(
    source: &Path,
    segments: &[Segment],
    muted: bool,
    has_audio: bool,
    format: &str,
    output: &Path,
    plan: SmartCut<'_>,
) -> Result<()> {
    let work = work_dir(output)?;
    let dir = &work.0;
    let mut piece_paths = Vec::with_capacity(plan.pieces.len());
    let mut expected_total = 0;
    for (index, piece) in plan.pieces.iter().enumerate() {
        let expected = frame_count_between(plan.frames, piece.range.start, piece.range.end);
        ensure!(expected > 0, "video piece {:.3}-{:.3} has no frames", piece.range.start, piece.range.end);
        expected_total += expected;
        let path = dir.join(format!("piece-{index}.{format}"));
        let mut command = Command::new("ffmpeg");
        command
            .args(["-v", "error", "-y", "-ss"])
            .arg(format!("{:.6}", piece.range.start))
            .arg("-i")
            .arg(source)
            .arg("-t")
            .arg(format!("{:.6}", piece.range.end - piece.range.start))
            .args(["-map", "0:v:0", "-an"]);
        if piece.copy {
            command.args(["-c:v", "copy"]);
        } else {
            command.args(encoder_args(format, true, false));
        }
        command.args(["-frames:v", &expected.to_string()]).arg(&path);
        run_ffmpeg(&mut command)?;
        let actual = video_timing(&path)?.frames.len();
        ensure!(
            actual == expected,
            "video piece {index} has {actual} frames instead of {expected}"
        );
        piece_paths.push(path);
    }
    let list = dir.join("pieces.txt");
    let mut text = String::new();
    for path in &piece_paths {
        text.push_str(&format!("file {}\n", concat_quote(path)));
    }
    std::fs::write(&list, text).with_context(|| format!("cannot write {}", list.display()))?;
    let video = dir.join(format!("video.{format}"));
    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-map", "0:v:0", "-c:v", "copy", "-an"])
        .arg(&video);
    run_ffmpeg(&mut command)?;
    let actual_total = video_timing(&video)?.frames.len();
    ensure!(
        actual_total == expected_total,
        "concatenated video has {actual_total} frames instead of {expected_total}"
    );
    if has_audio && !muted {
        let graph = filter_graph(1, segments, false, true);
        let mut command = Command::new("ffmpeg");
        command
            .args(["-v", "error", "-y", "-i"])
            .arg(&video)
            .arg("-i")
            .arg(source)
            .args([
                "-filter_complex",
                &graph,
                "-map",
                "0:v:0",
                "-map",
                "[a]",
                "-c:v",
                "copy",
            ])
            .args(encoder_args(format, false, true))
            .arg(output);
        run_ffmpeg(&mut command)
    } else {
        std::fs::copy(&video, output)
            .map(|_| ())
            .with_context(|| format!("cannot write {}", output.display()))
    }
}

fn write_trim(source: &Path, segments: &[Segment], muted: bool, output: &Path) -> Result<()> {
    ensure!(!segments.is_empty(), "nothing to keep");
    let result = (|| -> Result<()> {
        let (has_video, has_audio) = probe_streams(source)?;
        let format = output
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let orientation = if has_video { Some(probe_video_orientation(source)?) } else { None };
        let identity = orientation.is_none_or(|orientation| orientation.kind.is_identity());
        if has_video && identity && smart_copy_supported(source, &format)? {
            let duration = probe_duration(source)?;
            let timing = video_timing(source)?;
            let pieces = plan_video_pieces(segments, duration, &timing.keyframes);
            if pieces.iter().any(|piece| piece.copy) {
                match write_smart_video(
                    source,
                    segments,
                    muted,
                    has_audio,
                    &format,
                    output,
                    SmartCut { pieces: &pieces, frames: &timing.frames },
                ) {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        eprintln!("gnome-capt: smart cut failed, using full re-encode: {error:#}");
                        let _ = std::fs::remove_file(output);
                    }
                }
            }
        }
        write_full(source, segments, muted, has_video, has_audio, &format, output)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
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

fn cleanup_stale_previews(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("trim-preview-") else {
            continue;
        };
        let Some(pid) = rest.split('.').next().and_then(|pid| pid.parse::<u32>().ok()) else {
            continue;
        };
        if pid == std::process::id() || Path::new("/proc").join(pid.to_string()).exists() {
            continue;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_file() || kind.is_symlink()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn preview_path_in(base: &Path, source: &Path) -> Result<PathBuf> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(base)
        .with_context(|| format!("cannot create {}", base.display()))?;
    cleanup_stale_previews(base);
    let ext = source.extension().and_then(|ext| ext.to_str()).unwrap_or("mp4");
    Ok(base.join(format!("trim-preview-{}.{}", std::process::id(), ext)))
}

fn preview_path(source: &Path) -> Result<PathBuf> {
    let base = dirs::cache_dir()
        .map(|dir| dir.join("gnome-capt"))
        .unwrap_or_else(|| {
            source
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(".gnome-capt")
        });
    preview_path_in(&base, source)
}

fn unique_output(source: &Path) -> Result<PathBuf> {
    let parent = source.parent().context("recording has no folder")?;
    let stem = source.file_stem().and_then(|stem| stem.to_str()).context("recording has no name")?;
    let ext = source.extension().and_then(|ext| ext.to_str()).context("recording has no format")?;
    let mut n = 0;
    loop {
        let name = if n == 0 {
            format!("{stem} trimmed.{ext}")
        } else {
            format!("{stem} trimmed-{n}.{ext}")
        };
        let path = parent.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => n += 1,
            Err(error) => return Err(error).with_context(|| format!("cannot create {}", path.display())),
        }
    }
}

fn format_time(seconds: f64) -> String {
    let tenths = (seconds.max(0.) * 10.).round() as u64;
    let minutes = tenths / 600;
    let rest = (tenths % 600) as f64 / 10.;
    format!("{minutes}:{rest:04.1}")
}

struct Trim {
    focus: FocusHandle,
    source: PathBuf,
    kind: String,
    orientation: DisplayOrientation,
    muted: bool,
    duration: f64,
    segments: Vec<Segment>,
    history: Vec<Vec<Segment>>,
    selection: Option<(f64, f64)>,
    selection_drag: Option<SelectionDrag>,
    handle_drag: Option<HandleDrag>,
    part_drag: Option<PartDrag>,
    drag_parts: Option<Vec<Part>>,
    drag_before: Option<Vec<Segment>>,
    drag_changed: bool,
    selected_removed: Option<Segment>,
    hover_handle: Option<Handle>,
    hover_part: Option<Part>,
    hover_tip_x: f32,
    timeline: Option<Bounds<Pixels>>,
    playback: Option<Child>,
    playback_link: Option<PathBuf>,
    frame_reader: Option<JoinHandle<()>>,
    clock_signal: Option<Arc<AtomicBool>>,
    playback_id: u64,
    playing: Option<&'static str>,
    play_started: Option<Instant>,
    play_elapsed: f64,
    play_time: Option<f64>,
    has_audio: bool,
    preview_size: Option<[u32; 2]>,
    picture: Option<Arc<RenderImage>>,
    frame_slot: Option<Arc<Mutex<Option<Vec<u8>>>>>,
    preview: Option<PathBuf>,
    busy: Option<&'static str>,
    error: Option<String>,
}

pub fn run(file: PathBuf, kind: String) -> Result<()> {
    ensure!(kind == "video" || kind == "audio", "unknown recording kind {kind}");
    let file = std::fs::canonicalize(&file)
        .with_context(|| format!("cannot open {}", file.display()))?;
    let duration = probe_duration(&file)?;
    let (has_video, has_audio) = probe_streams(&file)?;
    let orientation = if has_video {
        Some(probe_video_orientation(&file)?)
    } else {
        None
    };
    let preview_size = orientation.map(|orientation| preview_size(orientation.size));
    let orientation = orientation.map_or(DisplayOrientation::Identity, |orientation| orientation.kind);
    if has_extension() {
        emit(json!({"event": "annotating"}));
    }
    let title = if kind == "video" { "Trim video" } else { "Trim audio" };
    gpui_platform::application().with_assets(Assets).run(move |cx| {
        let options = WindowOptions {
            window_min_size: Some(size(px(640.), px(480.))),
            ..window_options(title, size(px(900.), px(680.)), cx)
        };
        let source = file.clone();
        let kind = kind.clone();
        let opened = cx.open_window(options, move |window, cx| {
            let trim = cx.new(|cx| Trim::new(source, kind, duration, has_audio, preview_size, orientation, cx));
            let entity = trim.clone();
            window.on_window_should_close(cx, move |_, cx| entity.read(cx).busy.is_none());
            window.focus(&trim.read(cx).focus.clone(), cx);
            trim
        });
        exit_if_failed(opened, cx);
    });
    Ok(())
}

impl Trim {
    fn new(
        source: PathBuf,
        kind: String,
        duration: f64,
        has_audio: bool,
        preview_size: Option<[u32; 2]>,
        orientation: DisplayOrientation,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus: cx.focus_handle(),
            source,
            kind,
            orientation,
            muted: false,
            duration,
            segments: vec![Segment { start: 0., end: duration }],
            history: Vec::new(),
            selection: None,
            selection_drag: None,
            handle_drag: None,
            part_drag: None,
            drag_parts: None,
            drag_before: None,
            drag_changed: false,
            selected_removed: None,
            hover_handle: None,
            hover_part: None,
            hover_tip_x: 0.,
            timeline: None,
            playback: None,
            playback_link: None,
            frame_reader: None,
            clock_signal: None,
            playback_id: 0,
            playing: None,
            play_started: None,
            play_elapsed: 0.,
            play_time: None,
            has_audio,
            preview_size,
            picture: None,
            frame_slot: None,
            preview: None,
            busy: None,
            error: None,
        }
    }

    fn modified(&self) -> bool {
        is_modified(&self.segments, self.duration, self.muted)
    }

    fn dragging(&self) -> bool {
        self.handle_drag.is_some() || self.part_drag.is_some() || self.selection_drag.is_some()
    }

    fn cancel_drag(&mut self) {
        self.selection_drag = None;
        self.part_drag = None;
        self.handle_drag = None;
        self.drag_parts = None;
        self.drag_before = None;
        self.drag_changed = false;
    }

    fn begin_busy(&mut self, label: &'static str) {
        self.cancel_drag();
        self.busy = Some(label);
    }

    fn stop_playback(&mut self) {
        self.playback_id += 1;
        if let Some(mut child) = self.playback.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.frame_reader.take() {
            let _ = reader.join();
        }
        if let Some(link) = self.playback_link.take() {
            let _ = std::fs::remove_file(link);
        }
        self.clock_signal = None;
        self.playing = None;
        self.play_started = None;
        self.frame_slot = None;
    }

    fn remove_preview(&mut self) {
        if let Some(path) = self.preview.take() {
            let _ = std::fs::remove_file(path);
        }
    }

    fn invalidate_preview(&mut self) {
        self.stop_playback();
        self.play_elapsed = 0.;
        self.play_time = None;
        self.remove_preview();
    }

    fn apply_cut(&mut self, next: Vec<Segment>, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.dragging() {
            return;
        }
        let next = merge(next);
        if next.is_empty() || next == self.segments {
            return;
        }
        self.history.push(self.segments.clone());
        self.segments = next;
        self.selected_removed = None;
        self.invalidate_preview();
        self.error = None;
        cx.notify();
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.dragging() {
            return;
        }
        let Some(previous) = self.history.pop() else {
            return;
        };
        self.segments = previous;
        self.selected_removed = None;
        self.invalidate_preview();
        self.error = None;
        cx.notify();
    }

    fn keep_selected_removed(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.dragging() {
            return;
        }
        let Some(range) = self.selected_removed else {
            return;
        };
        let mut next = self.segments.clone();
        next.push(range);
        let next = merge(next);
        if next == self.segments {
            self.selected_removed = None;
            cx.notify();
            return;
        }
        self.history.push(self.segments.clone());
        self.segments = next;
        self.selected_removed = None;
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

    fn apply_frame(&mut self, bytes: Vec<u8>) {
        let Some([width, height]) = self.preview_size else {
            return;
        };
        if bytes.len() != width as usize * height as usize * 4 {
            return;
        }
        if let Some(image) = RgbaImage::from_raw(width, height, bytes) {
            self.picture = Some(to_gpui(image));
        }
    }

    fn poll_frames(&mut self, id: u64, slot: Arc<Mutex<Option<Vec<u8>>>>, cx: &mut Context<Self>) {
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(16)).await;
                let done = weak
                    .update(cx, |this, cx| {
                        if this.playback_id != id || this.frame_slot.is_none() {
                            return true;
                        }
                        let frame = slot.lock().unwrap_or_else(|error| error.into_inner()).take();
                        if let Some(frame) = frame {
                            if this.play_started.is_none() {
                                this.play_started = Some(Instant::now());
                            }
                            this.apply_frame(frame);
                            this.update_play_clock();
                            cx.notify();
                        }
                        false
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    fn update_play_clock(&mut self) {
        let Some(started) = self.play_started else {
            return;
        };
        let edited = self.playing == Some("edited");
        let total = if edited { edited_duration(&self.segments) } else { self.duration };
        self.play_elapsed = started.elapsed().as_secs_f64().min(total);
        self.play_time = Some(if edited {
            edited_to_source(&self.segments, self.play_elapsed)
        } else {
            self.play_elapsed
        });
    }

    fn poll_playback(&mut self, id: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                let done = weak
                    .update(cx, |this, cx| {
                        if this.playback_id != id {
                            return true;
                        }
                        if this.play_started.is_none()
                            && this.clock_signal.as_ref().is_some_and(|signal| signal.load(Ordering::Relaxed))
                        {
                            this.play_started = Some(Instant::now());
                        }
                        let result = match this.playback.as_mut() {
                            Some(child) => child.try_wait(),
                            None => return true,
                        };
                        match result {
                            Ok(Some(status)) => {
                                this.update_play_clock();
                                if let Some(reader) = this.frame_reader.take() {
                                    let _ = reader.join();
                                }
                                if let Some(slot) = this.frame_slot.take()
                                    && let Some(frame) =
                                        slot.lock().unwrap_or_else(|error| error.into_inner()).take()
                                {
                                    this.apply_frame(frame);
                                }
                                if let Some(link) = this.playback_link.take() {
                                    let _ = std::fs::remove_file(link);
                                }
                                this.playback = None;
                                this.play_started = None;
                                this.clock_signal = None;
                                this.playing = None;
                                if !status.success() {
                                    this.error = Some(format!("playback failed ({status})"));
                                }
                                cx.notify();
                                true
                            }
                            Ok(None) => {
                                this.update_play_clock();
                                cx.notify();
                                false
                            }
                            Err(error) => {
                                if let Some(mut child) = this.playback.take() {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                }
                                if let Some(reader) = this.frame_reader.take() {
                                    let _ = reader.join();
                                }
                                if let Some(link) = this.playback_link.take() {
                                    let _ = std::fs::remove_file(link);
                                }
                                this.play_started = None;
                                this.clock_signal = None;
                                this.playing = None;
                                this.frame_slot = None;
                                this.error = Some(format!("playback failed: {error}"));
                                cx.notify();
                                true
                            }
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

    fn play_path(
        &mut self,
        path: &Path,
        label: &'static str,
        orientation: DisplayOrientation,
        cx: &mut Context<Self>,
    ) {
        self.stop_playback();
        let link = match playback_link(path) {
            Ok(link) => link,
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        let args = playback_args(&link, self.preview_size, self.has_audio && !self.muted, orientation);
        let mut command = Command::new("gst-launch-1.0");
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(parent) = link.parent() {
            command.current_dir(parent);
        }
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        match command.spawn() {
            Ok(mut child) => {
                let mut reader_handle = None;
                let mut clock_signal = None;
                let slot = if let Some([width, height]) = self.preview_size {
                    match child.stdout.take() {
                        Some(mut stdout) => {
                            let slot = Arc::new(Mutex::new(None));
                            let reader_slot = slot.clone();
                            let frame_bytes = width as usize * height as usize * 4;
                            reader_handle = Some(std::thread::spawn(move || {
                                loop {
                                    let mut frame = vec![0; frame_bytes];
                                    if stdout.read_exact(&mut frame).is_err() {
                                        break;
                                    }
                                    *reader_slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(frame);
                                }
                            }));
                            Some(slot)
                        }
                        None => None,
                    }
                } else {
                    if let Some(stdout) = child.stdout.take() {
                        let signal = Arc::new(AtomicBool::new(false));
                        let reader_signal = signal.clone();
                        reader_handle = Some(std::thread::spawn(move || {
                            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                                if playback_started_line(&line) {
                                    reader_signal.store(true, Ordering::Relaxed);
                                }
                            }
                        }));
                        clock_signal = Some(signal);
                    }
                    None
                };
                let video_frames = slot.is_some();
                self.playback_id += 1;
                let id = self.playback_id;
                self.frame_slot = slot.clone();
                self.frame_reader = reader_handle;
                self.clock_signal = clock_signal.clone();
                self.playback_link = Some(link);
                self.playback = Some(child);
                self.playing = Some(label);
                self.play_started = if video_frames || clock_signal.is_some() {
                    None
                } else {
                    Some(Instant::now())
                };
                self.play_elapsed = 0.;
                self.play_time = Some(if label == "edited" {
                    edited_to_source(&self.segments, 0.)
                } else {
                    0.
                });
                self.error = None;
                if let Some(slot) = slot {
                    self.poll_frames(id, slot, cx);
                }
                self.poll_playback(id, cx);
            }
            Err(error) => {
                let _ = std::fs::remove_file(link);
                self.playing = None;
                self.error = Some(format!("cannot start playback: {error}"));
            }
        }
        cx.notify();
    }

    fn play_all(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.dragging() {
            return;
        }
        let source = self.source.clone();
        self.play_path(&source, "original", self.orientation, cx);
    }

    fn play_edited(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.dragging() {
            return;
        }
        if !self.modified() {
            self.play_all(cx);
            return;
        }
        if let Some(preview) = self.preview.clone() {
            self.play_path(&preview, "edited", DisplayOrientation::Identity, cx);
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
        let source = self.source.clone();
        let segments = self.segments.clone();
        let muted = self.muted;
        let target = output.clone();
        self.begin_busy("Preparing preview…");
        self.stop_playback();
        self.error = None;
        cx.notify();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { write_trim(&source, &segments, muted, &target).map(|_| target) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.busy = None;
                match result {
                    Ok(path) => {
                        this.preview = Some(path);
                        this.play_edited(cx);
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.update_play_clock();
        self.stop_playback();
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.dragging() || self.kind != "video" || !self.has_audio {
            return;
        }
        self.muted = !self.muted;
        self.invalidate_preview();
        self.error = None;
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.dragging() || !self.modified() {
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
        let source = self.source.clone();
        let segments = self.segments.clone();
        let muted = self.muted;
        let preview = self.preview.clone();
        let target = output.clone();
        let handle = window.window_handle();
        self.begin_busy("Saving…");
        self.error = None;
        cx.notify();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let result = match preview {
                        Some(preview) => std::fs::copy(&preview, &target)
                            .map(|_| ())
                            .with_context(|| format!("cannot write {}", target.display())),
                        None => write_trim(&source, &segments, muted, &target),
                    };
                    if result.is_err() {
                        let _ = std::fs::remove_file(&target);
                    }
                    result
                })
                .await;
            let saved = weak
                .update(cx, |this, cx| {
                    this.busy = None;
                    match result {
                        Ok(()) => {
                            this.remove_preview();
                            emit_saved(&output, &this.kind);
                            cx.notify();
                            true
                        }
                        Err(error) => {
                            this.error = Some(format!("{error:#}"));
                            cx.notify();
                            false
                        }
                    }
                })
                .unwrap_or(false);
            if saved {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        })
        .detach();
    }

    fn timeline_bar(&self) -> Option<Bounds<Pixels>> {
        let bounds = self.timeline?;
        Some(Bounds::new(
            bounds.origin + point(px(8.), px(TIMELINE_TOP)),
            size((bounds.size.width - px(16.)).max(px(1.)), px(TIMELINE_HEIGHT)),
        ))
    }

    fn timeline_x(&self, time: f64) -> Option<Pixels> {
        let bar = self.timeline_bar()?;
        Some(bar.left() + bar.size.width * (time / self.duration).clamp(0., 1.) as f32)
    }

    fn timeline_hit_area(&self) -> Option<Bounds<Pixels>> {
        let bar = self.timeline_bar()?;
        Some(Bounds::new(
            point(bar.left() - px(4.), bar.top() - px(10.)),
            size(bar.size.width + px(8.), bar.size.height + px(20.)),
        ))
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

    fn part_at(&self, time: f64) -> Option<Part> {
        timeline_parts(&self.segments, self.duration)
            .into_iter()
            .find(|part| time >= part.range.start && time <= part.range.end)
    }

    fn boundary_handles(&self) -> Vec<(Handle, f64)> {
        let parts = timeline_parts(&self.segments, self.duration);
        if parts.is_empty() {
            return Vec::new();
        }
        let len = parts.len();
        (0..=len)
            .filter(|&boundary| {
                (boundary != 0 || parts[0].kept)
                    && (boundary != len || parts[len - 1].kept)
            })
            .map(|boundary| {
                let time = if boundary == 0 {
                    0.
                } else if boundary == len {
                    self.duration
                } else {
                    parts[boundary - 1].range.end
                };
                (Handle::Boundary(boundary), time)
            })
            .collect()
    }

    fn selection_handles(&self) -> Vec<(Handle, f64)> {
        self.selection
            .filter(|(start, end)| end - start > Segment::MIN)
            .map(|(start, end)| {
                vec![
                    (Handle::SelectionStart, start),
                    (Handle::SelectionEnd, end),
                ]
            })
            .unwrap_or_default()
    }

    fn handle_time(&self, handle: Handle) -> Option<f64> {
        match handle {
            Handle::SelectionStart => self.selection.map(|(start, _)| start),
            Handle::SelectionEnd => self.selection.map(|(_, end)| end),
            Handle::Boundary(boundary) => {
                let parts = timeline_parts(&self.segments, self.duration);
                if parts.is_empty() {
                    None
                } else if boundary == 0 {
                    Some(0.)
                } else if boundary == parts.len() {
                    Some(self.duration)
                } else {
                    parts.get(boundary - 1).map(|part| part.range.end)
                }
            }
        }
    }

    fn hit_handle(&self, at: Point<Pixels>) -> Option<Handle> {
        let area = self.timeline_hit_area()?;
        if !area.contains(&at) {
            return None;
        }
        let handles: Vec<(Handle, f32)> = self
            .selection_handles()
            .into_iter()
            .chain(self.boundary_handles())
            .filter_map(|(handle, time)| self.timeline_x(time).map(|x| (handle, f32::from(x))))
            .collect();
        nearest_handle(f32::from(at.x), &handles)
    }

    fn can_keep_removed(&self) -> bool {
        let Some(range) = self.selected_removed else {
            return false;
        };
        timeline_parts(&self.segments, self.duration)
            .iter()
            .any(|part| !part.kept && same_range(part.range, range))
    }

    fn update_hover(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let timeline = self.timeline;
        let inside = self.timeline_hit_area().is_some_and(|area| area.contains(&at));
        let handle = if inside { self.hit_handle(at) } else { None };
        let part = if inside
            && handle.is_none()
            && self.selection_drag.is_none()
            && self.handle_drag.is_none()
            && self.part_drag.is_none()
        {
            self.part_at(self.time_at(at.x))
        } else {
            None
        };
        let mut changed = false;
        if self.hover_handle != handle {
            self.hover_handle = handle;
            changed = true;
        }
        let tip_x = match (timeline, part) {
            (Some(bounds), Some(_)) => {
                let width = f32::from(bounds.size.width);
                (f32::from(at.x - bounds.left()) - 55.).clamp(4., (width - 130.).max(4.))
            }
            _ => 0.,
        };
        if self.hover_part != part || (part.is_some() && (self.hover_tip_x - tip_x).abs() > 0.5) {
            self.hover_part = part;
            self.hover_tip_x = tip_x;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        window.focus(&self.focus, cx);
        if self.timeline_hit_area().is_none_or(|area| !area.contains(&event.position)) {
            return;
        }
        let time = self.time_at(event.position.x);
        let parts = timeline_parts(&self.segments, self.duration);
        if !event.modifiers.shift
            && let Some(handle) = self.hit_handle(event.position)
        {
            let handle_time = self.handle_time(handle).unwrap_or(time);
            self.handle_drag = Some(HandleDrag {
                handle,
                start_x: f32::from(event.position.x),
                offset: handle_time - time,
                moved: false,
            });
            self.drag_parts = matches!(handle, Handle::Boundary(_)).then(|| parts.clone());
            self.drag_before = matches!(handle, Handle::Boundary(_)).then(|| self.segments.clone());
            self.drag_changed = false;
            self.selection_drag = None;
            self.part_drag = None;
            self.hover_part = None;
            self.hover_handle = Some(handle);
            cx.notify();
            return;
        }
        if !event.modifiers.shift
            && parts.len() > 1
            && let Some((index, part)) = parts
                .iter()
                .copied()
                .enumerate()
                .find(|(_, part)| time >= part.range.start && time <= part.range.end)
        {
            self.part_drag = Some(PartDrag {
                index,
                start_time: time,
                start_x: f32::from(event.position.x),
                moved: false,
                part,
            });
            self.drag_parts = Some(parts);
            self.drag_before = Some(self.segments.clone());
            self.drag_changed = false;
            self.selection_drag = None;
            self.handle_drag = None;
            self.selection = None;
            self.selected_removed = None;
            self.hover_part = None;
            self.hover_handle = None;
            cx.notify();
            return;
        }
        self.selection_drag = Some(SelectionDrag {
            anchor: time,
            start_x: f32::from(event.position.x),
            moved: false,
            part: self.part_at(time),
        });
        self.selection = Some((time, time));
        self.selected_removed = None;
        self.part_drag = None;
        self.handle_drag = None;
        self.hover_part = None;
        cx.notify();
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            if self.dragging() {
                self.cancel_drag();
                cx.notify();
            }
            return;
        }
        let x = f32::from(position.x);
        if let Some(mut drag) = self.handle_drag {
            if !drag.moved {
                if !drag_exceeded(drag.start_x, x) {
                    return;
                }
                drag.moved = true;
            }
            let time = (self.time_at(position.x) + drag.offset).clamp(0., self.duration);
            let mut changed = false;
            match drag.handle {
                Handle::Boundary(boundary) => {
                    let origin = self.drag_parts.clone().unwrap_or_default();
                    if origin.is_empty() {
                        self.handle_drag = Some(drag);
                        return;
                    }
                    let next = drag_boundary(&origin, self.duration, boundary, time);
                    if next != self.segments {
                        if !self.drag_changed {
                            if let Some(original) = self.drag_before.take() {
                                self.history.push(original);
                            }
                            self.drag_changed = true;
                        }
                        self.segments = next;
                        self.selected_removed = None;
                        self.invalidate_preview();
                        self.error = None;
                        changed = true;
                    }
                }
                Handle::SelectionStart | Handle::SelectionEnd => {
                    if let Some((start, end)) = self.selection {
                        match drag.handle {
                            Handle::SelectionStart => {
                                if time <= end - Segment::MIN {
                                    self.selection = Some((time, end));
                                } else {
                                    self.selection = Some((end, time.max(end)));
                                    drag.handle = Handle::SelectionEnd;
                                }
                            }
                            Handle::SelectionEnd => {
                                if time >= start + Segment::MIN {
                                    self.selection = Some((start, time));
                                } else {
                                    self.selection = Some((time.min(start), start));
                                    drag.handle = Handle::SelectionStart;
                                }
                            }
                            _ => {}
                        }
                        self.selected_removed = None;
                        changed = true;
                    }
                }
            }
            self.handle_drag = Some(drag);
            if changed {
                cx.notify();
            }
            return;
        }
        if let Some(mut drag) = self.part_drag {
            if !drag.moved && drag_exceeded(drag.start_x, x) {
                drag.moved = true;
            }
            if drag.moved {
                let time = self.time_at(position.x);
                let origin = self.drag_parts.clone().unwrap_or_default();
                let next = move_part(&origin, self.duration, drag.index, time - drag.start_time);
                if next != self.segments {
                    if !self.drag_changed {
                        if let Some(original) = self.drag_before.take() {
                            self.history.push(original);
                        }
                        self.drag_changed = true;
                    }
                    self.segments = next;
                    self.selected_removed = None;
                    self.invalidate_preview();
                    self.error = None;
                    cx.notify();
                }
            }
            self.part_drag = Some(drag);
            return;
        }
        if let Some(mut drag) = self.selection_drag {
            if !drag.moved && drag_exceeded(drag.start_x, x) {
                drag.moved = true;
            }
            if drag.moved {
                let time = self.time_at(position.x);
                self.selection = Some((drag.anchor.min(time), drag.anchor.max(time)));
                self.selected_removed = None;
                cx.notify();
            }
            self.selection_drag = Some(drag);
            return;
        }
        self.update_hover(position, cx);
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            if self.dragging() {
                self.cancel_drag();
                cx.notify();
            }
            return;
        }
        if self.dragging() && event.pressed_button != Some(MouseButton::Left) {
            self.finish_drag(cx);
            return;
        }
        self.drag_to(event.position, cx);
    }

    fn finish_drag(&mut self, cx: &mut Context<Self>) {
        let mut had_drag = false;
        if let Some(drag) = self.part_drag.take() {
            had_drag = true;
            if !drag.moved {
                if !drag.part.kept {
                    self.selected_removed = Some(drag.part.range);
                    self.selection = None;
                } else {
                    self.selected_removed = None;
                    self.selection = Some((drag.start_time, drag.start_time));
                }
            }
        } else if self.handle_drag.take().is_some() {
            had_drag = true;
            if self.drag_changed {
                let segments = std::mem::take(&mut self.segments);
                self.segments = merge(segments);
                self.selected_removed = None;
                self.invalidate_preview();
            }
        } else if let Some(drag) = self.selection_drag.take() {
            had_drag = true;
            if !drag.moved
                && let Some(part) = drag.part
                && !part.kept
            {
                self.selected_removed = Some(part.range);
                self.selection = None;
            }
        }
        self.cancel_drag();
        if had_drag {
            cx.notify();
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            if self.dragging() {
                self.cancel_drag();
                cx.notify();
            }
            return;
        }
        if self.dragging() {
            self.drag_to(event.position, cx);
        }
        self.finish_drag(cx);
    }

    fn close(&mut self, window: &mut Window, _: &mut Context<Self>) {
        if self.busy.is_none() {
            window.remove_window();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.dragging() {
            cx.stop_propagation();
            return;
        }
        if event.keystroke.modifiers.control {
            match event.keystroke.key.as_str() {
                "z" => self.undo(cx),
                "s" => self.save(window, cx),
                _ => return,
            }
        } else if event.keystroke.modifiers.shift && event.keystroke.key.as_str() == "space" {
            self.play_all(cx);
        } else {
            match event.keystroke.key.as_str() {
                "escape" => window.remove_window(),
                "space" if self.playback.is_some() => self.stop(cx),
                "space" => self.play_edited(cx),
                "i" => self.cut_before_selection(cx),
                "o" => self.cut_after_selection(cx),
                "k" => self.keep_selected_removed(cx),
                "m" => self.toggle_mute(cx),
                "delete" | "backspace" => self.cut_selection(cx),
                _ => return,
            }
        }
        cx.stop_propagation();
    }

    fn paint_timeline(&self, bounds: Bounds<Pixels>, window: &mut Window) {
        let bar = Bounds::new(
            bounds.origin + point(px(8.), px(TIMELINE_TOP)),
            size((bounds.size.width - px(16.)).max(px(1.)), px(TIMELINE_HEIGHT)),
        );
        let bar_top = bar.top();
        let bar_height = bar.size.height;
        window.paint_quad(fill(bar, rgb(0x28282c)).corner_radii(px(8.)));
        let map = |time: f64| bar.left() + bar.size.width * (time / self.duration).clamp(0., 1.) as f32;
        let parts = timeline_parts(&self.segments, self.duration);
        let selected_removed = self
            .selected_removed
            .filter(|_| self.can_keep_removed());
        for part in &parts {
            let (left, right) = (map(part.range.start), map(part.range.end));
            if right <= left {
                continue;
            }
            let piece = Bounds::new(
                point(left, bar.top()),
                size((right - left).max(px(1.)), bar.size.height),
            );
            let selected = !part.kept
                && selected_removed.is_some_and(|range| same_range(range, part.range));
            let color = if part.kept {
                ACCENT
            } else if selected {
                REMOVED_SELECTED
            } else {
                REMOVED
            };
            window.paint_quad(fill(piece, rgb(color)).corner_radii(px(3.)));
            if selected {
                window.paint_quad(outline(piece, rgb(TEXT), BorderStyle::Solid));
            }
        }
        if let Some(hover) = self.hover_part {
            let (left, right) = (map(hover.range.start), map(hover.range.end));
            if right > left {
                let piece = Bounds::new(
                    point(left, bar.top()),
                    size((right - left).max(px(1.)), bar.size.height),
                );
                window.paint_quad(fill(piece, rgba(0xffffff18)).corner_radii(px(3.)));
                window.paint_quad(outline(piece, rgba(0xffffff66), BorderStyle::Solid));
            }
        }
        if let Some((start, end)) = self.selection {
            let (left, right) = (map(start), map(end));
            if right - left > px(1.) {
                let selected = Bounds::new(point(left, bar.top()), size(right - left, bar.size.height));
                window.paint_quad(fill(selected, rgba(0xffffff2c)));
                window.paint_quad(outline(selected, rgb(TEXT), BorderStyle::Solid));
            } else {
                let line = Bounds::new(point(left - px(1.), bar.top()), size(px(2.), bar.size.height));
                window.paint_quad(fill(line, rgb(TEXT)));
            }
        }
        let active = self.handle_drag.map(|drag| drag.handle).or(self.hover_handle);
        let draw_handle = |window: &mut Window, x: Pixels, handle: Handle| {
            let selection = matches!(handle, Handle::SelectionStart | Handle::SelectionEnd);
            let is_active = active == Some(handle);
            let width = if selection {
                if is_active { 10. } else { 7. }
            } else if is_active {
                9.
            } else {
                6.
            };
            let height = if selection { 54. } else { 46. };
            let offset = if selection { 5. } else { 1. };
            let grip = Bounds::new(
                point(x - px(width / 2.), bar_top - px(offset)),
                size(px(width), px(height)),
            );
            let fill_color = if is_active {
                TEXT
            } else if selection {
                0xf2f2f4
            } else {
                HANDLE
            };
            let outline_color = if selection || is_active { ACCENT } else { 0x18181a };
            window.paint_quad(fill(grip, rgb(fill_color)).corner_radii(px(3.5)));
            window.paint_quad(outline(grip, rgb(outline_color), BorderStyle::Solid));
            let mark = Bounds::new(
                point(x - px(0.5), bar_top - px(offset) + px(height / 2. - 6.)),
                size(px(1.), px(12.)),
            );
            window.paint_quad(fill(mark, rgb(if is_active { 0x242428 } else { 0x5a5a62 })));
        };
        for (handle, time) in self.boundary_handles() {
            if let Some(x) = self.timeline_x(time) {
                draw_handle(window, x, handle);
            }
        }
        for (handle, time) in self.selection_handles() {
            if let Some(x) = self.timeline_x(time) {
                draw_handle(window, x, handle);
            }
        }
        if self.playback.is_some()
            && let Some(time) = self.play_time
        {
            let x = map(time);
            let line = Bounds::new(
                point(x - px(1.5), bar_top - px(10.)),
                size(px(3.), bar_height + px(20.)),
            );
            window.paint_quad(fill(line, rgb(PLAYHEAD)).corner_radii(px(1.5)));
            let knob = Bounds::new(
                point(x - px(5.), bar_top - px(15.)),
                size(px(10.), px(10.)),
            );
            window.paint_quad(fill(knob, rgb(PLAYHEAD)).corner_radii(px(5.)));
            window.paint_quad(outline(knob, rgb(0x1d1d20), BorderStyle::Solid));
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
        let editable = self.busy.is_none();
        let selection = self.selection;
        let has_selection = selection.is_some() && editable;
        let has_range = selection.is_some_and(|(start, end)| end - start > Segment::MIN) && editable;
        let file_name = self.source.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let playing = self.playback.is_some();
        let edited_total = edited_duration(&self.segments);
        let can_move_parts = timeline_parts(&self.segments, self.duration).len() > 1;
        let info = match selection {
            Some((start, end)) => format!(
                "Selected {} – {}",
                format_time(start),
                format_time(end)
            ),
            None if can_move_parts => {
                "Drag a part to move it · Shift-drag to select a range · drag handles to trim".into()
            }
            None => "Drag to select a range · drag the start and end handles to trim".into(),
        };
        let status = self
            .busy
            .map(str::to_string)
            .or_else(|| self.error.clone())
            .or_else(|| self.playing.map(|label| format!("Playing {label}…")));
        let cursor = if !editable {
            CursorStyle::Arrow
        } else if self.part_drag.is_some() {
            CursorStyle::ClosedHand
        } else if self.hover_handle.is_some() {
            CursorStyle::ResizeLeftRight
        } else if let Some(part) = self.hover_part {
            if can_move_parts {
                CursorStyle::OpenHand
            } else if !part.kept {
                CursorStyle::PointingHand
            } else {
                CursorStyle::Crosshair
            }
        } else {
            CursorStyle::Crosshair
        };
        let hover_tooltip = self.hover_part.map(|part| {
            let kind = if part.kept { "Kept" } else { "Removed" };
            let label = format!("{} part · {}", kind, format_time(part.range.end - part.range.start));
            (label, self.hover_tip_x)
        });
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
        let play_all = {
            let mut b = icon_button("play-all", "Play all [Shift+Space]", false);
            if editable {
                b = b.on_click(cx.listener(|this, _, _, cx| this.play_all(cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        };
        let stop = playing.then(|| {
            icon_button("stop", "Stop [Space]", true)
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        });
        let play_edited = (!playing).then(|| {
            let mut b = icon_button("play", "Play edited [Space]", false);
            if editable {
                b = b.on_click(cx.listener(|this, _, _, cx| this.play_edited(cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        });
        let cut_before = {
            let mut b = icon_button("cut-before", "Cut before [I]", false);
            if has_selection {
                b = b.on_click(cx.listener(|this, _, _, cx| this.cut_before_selection(cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        };
        let cut_selection = {
            let mut b = icon_button("cut-selection", "Cut selected [Delete]", false);
            if has_range {
                b = b.on_click(cx.listener(|this, _, _, cx| this.cut_selection(cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        };
        let cut_after = {
            let mut b = icon_button("cut-after", "Cut after [O]", false);
            if has_selection {
                b = b.on_click(cx.listener(|this, _, _, cx| this.cut_after_selection(cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        };
        let keep = self.can_keep_removed().then(|| {
            icon_button("keep", "Keep removed part [K]", true)
                .on_click(cx.listener(|this, _, _, cx| this.keep_selected_removed(cx)))
        });
        let mute = (self.kind == "video" && self.has_audio).then(|| {
            let (icon, tip) = if self.muted {
                ("mute", "Unmute audio [M]")
            } else {
                ("sound", "Mute audio [M]")
            };
            icon_button(icon, tip, self.muted)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx)))
        });
        let undo = {
            let mut b = icon_button("undo", "Undo [Ctrl+Z]", false);
            if self.history.is_empty() || !editable {
                b = b.opacity(0.4);
            } else {
                b = b.on_click(cx.listener(|this, _, _, cx| this.undo(cx)));
            }
            b
        };
        let save = {
            let mut b = icon_button("save", "Save [Ctrl+S]", modified && editable);
            if modified && editable {
                b = b.on_click(cx.listener(|this, _, window, cx| this.save(window, cx)));
            } else {
                b = b.opacity(0.4);
            }
            b
        };
        let close = icon_button("close", "Close [Esc]", false)
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let preview_picture = self.picture.clone();
        let has_picture = preview_picture.is_some();
        let preview = div()
            .w_full()
            .flex_1()
            .min_h(px(180.))
            .rounded_lg()
            .bg(rgb(0x111113))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .when_some(preview_picture, |area, picture| {
                area.child(img(picture).size_full().object_fit(ObjectFit::Contain))
            })
            .when(!has_picture, |area| {
                area.child(
                    icon(if self.kind == "audio" { "wave" } else { "video" })
                        .size(px(44.))
                        .opacity(0.35),
                )
            });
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
                    .child(div().min_w_0().truncate().px_2().child(file_name))
                    .child(div().flex_1())
                    .child(no_drag(undo))
                    .child(no_drag(save))
                    .child(no_drag(close)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .child(preview)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            .child(
                                div()
                                    .text_color(if playing { rgb(PLAYHEAD) } else { rgb(TEXT) })
                                    .child(format_time(self.play_elapsed)),
                            )
                            .child(
                                div()
                                    .text_color(rgb(0xc0bfbc))
                                    .child(format!("Original {}", format_time(self.duration))),
                            )
                            .child(
                                div()
                                    .text_color(rgb(0xc0bfbc))
                                    .child(format!("Edited {}", format_time(edited_total))),
                            ),
                    )
                    .child(div().text_color(rgb(0xc0bfbc)).child(info))
                    .child(
                        div()
                            .id("trim-timeline")
                            .relative()
                            .h(px(100.))
                            .w_full()
                            .cursor(cursor)
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                            .child(timeline)
                            .when_some(hover_tooltip, |root, (label, left)| {
                                root.child(
                                    div()
                                        .absolute()
                                        .top(px(0.))
                                        .left(px(left))
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(0x111113))
                                        .border_1()
                                        .border_color(rgb(RAISED))
                                        .text_color(rgb(TEXT))
                                        .text_xs()
                                        .child(label),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(play_all)
                            .when_some(play_edited, |row, button| row.child(button))
                            .when_some(stop, |row, stop| row.child(stop))
                            .when_some(mute, |row, mute| row.child(mute))
                            .child(div().flex_1())
                            .child(cut_before)
                            .child(cut_selection)
                            .child(cut_after)
                            .when_some(keep, |row, keep| row.child(keep)),
                    )
                    .when_some(status, |root, status| {
                        root.child(div().text_color(rgb(0xc0bfbc)).child(status))
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DisplayOrientation, Handle, PREVIEW_MAX_HEIGHT, PREVIEW_MAX_WIDTH, Segment, VideoPiece,
        cut_after, cut_before,
        cut_range, drag_boundary, drag_exceeded, edited_duration, edited_to_source, format_time,
        is_full, is_modified, move_part, nearest_handle, plan_video_pieces, playback_args,
        playback_link_in, playback_started_line, preview_path_in, preview_size, probe_duration,
        probe_streams, probe_video_orientation, smart_copy_supported,
        timeline_parts, unique_output, work_dir, write_trim,
    };
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::Path;
    use std::process::Command;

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
    fn output_names_are_reserved() {
        let dir = std::env::temp_dir().join(format!("trim-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("clip.mp4");
        std::fs::write(&source, b"").unwrap();
        let first = unique_output(&source).unwrap();
        let second = unique_output(&source).unwrap();
        assert_eq!(first, dir.join("clip trimmed.mp4"));
        assert_eq!(second, dir.join("clip trimmed-1.mp4"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_recording_is_unchanged_only_for_one_complete_segment() {
        assert!(is_full(&[seg(0., 12.)], 12.));
        assert!(!is_full(&[seg(0., 6.), seg(8., 12.)], 12.));
        assert!(!is_full(&[seg(1., 12.)], 12.));
    }

    #[test]
    fn time_rounds_to_tenths_before_splitting_minutes() {
        assert_eq!(format_time(59.96), "1:00.0");
        assert_eq!(format_time(9.94), "0:09.9");
    }

    #[test]
    fn timeline_parts_cover_kept_and_removed_regions() {
        let parts = timeline_parts(&[seg(1., 4.), seg(8., 12.)], 12.);
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0].range, seg(0., 1.));
        assert!(!parts[0].kept);
        assert_eq!(parts[1].range, seg(1., 4.));
        assert!(parts[1].kept);
        assert_eq!(parts[1].segment, Some(0));
        assert_eq!(parts[2].range, seg(4., 8.));
        assert!(!parts[2].kept);
        assert_eq!(parts[3].range, seg(8., 12.));
        assert!(parts[3].kept);
        assert_eq!(parts[3].segment, Some(1));
    }

    #[test]
    fn edited_time_maps_to_kept_source_segments() {
        let segments = [seg(1., 3.), seg(5., 8.)];
        assert_eq!(edited_duration(&segments), 5.);
        assert_eq!(edited_to_source(&segments, 0.), 1.);
        assert_eq!(edited_to_source(&segments, 2.), 3.);
        assert_eq!(edited_to_source(&segments, 2.5), 5.5);
        assert_eq!(edited_to_source(&segments, 5.), 8.);
        assert_eq!(edited_to_source(&segments, 99.), 8.);
    }

    #[test]
    fn default_part_has_start_and_end_boundaries() {
        let parts = timeline_parts(&[seg(0., 10.)], 10.);
        assert_eq!(parts.len(), 1);
        assert_eq!(drag_boundary(&parts, 10., 0, 2.), vec![seg(2., 10.)]);
        assert_eq!(drag_boundary(&parts, 10., 1, 7.), vec![seg(0., 7.)]);
        assert_eq!(drag_boundary(&parts, 10., 0, 0.), vec![seg(0., 10.)]);
        assert_eq!(drag_boundary(&parts, 10., 1, 10.), vec![seg(0., 10.)]);
        let trimmed_start = timeline_parts(&[seg(2., 10.)], 10.);
        assert_eq!(drag_boundary(&trimmed_start, 10., 1, 0.), vec![seg(0., 10.)]);
        let trimmed_end = timeline_parts(&[seg(0., 7.)], 10.);
        assert_eq!(drag_boundary(&trimmed_end, 10., 1, 10.), vec![seg(0., 10.)]);
    }

    #[test]
    fn dragging_parts_moves_them_without_overlap() {
        let parts = timeline_parts(&[seg(0., 4.), seg(8., 12.)], 12.);
        assert_eq!(move_part(&parts, 12., 1, 1.), vec![seg(0., 5.), seg(9., 12.)]);
        assert_eq!(move_part(&parts, 12., 0, 1.), vec![seg(1., 5.), seg(8., 12.)]);
        assert_eq!(move_part(&parts, 12., 2, -1.), vec![seg(0., 4.), seg(7., 11.)]);
        assert_eq!(drag_boundary(&parts, 12., 1, 5.), vec![seg(0., 5.), seg(8., 12.)]);
        assert_eq!(drag_boundary(&parts, 12., 2, 6.), vec![seg(0., 4.), seg(6., 12.)]);
    }

    #[test]
    fn preview_size_fits_inside_bounds_with_even_dimensions() {
        assert_eq!(preview_size([1920, 1080]), [640, 360]);
        assert_eq!(preview_size([160, 120]), [160, 120]);
        let [width, height] = preview_size([1001, 777]);
        assert!(width <= PREVIEW_MAX_WIDTH && height <= PREVIEW_MAX_HEIGHT);
        assert_eq!((width % 2, height % 2), (0, 0));
    }

    #[test]
    fn playback_args_embed_video_and_play_audio() {
        let video = playback_args(Path::new("/tmp/a b'c.mp4"), Some([640, 360]), true, DisplayOrientation::Identity);
        assert!(video.contains(&"location=a b'c.mp4".to_string()));
        let flip = video.iter().position(|arg| arg == "videoflip").unwrap();
        assert_eq!(video[flip + 1], "video-direction=identity");
        assert_eq!(video[flip - 2], "videoconvert");
        assert_eq!(video[flip + 3], "videoconvert");
        assert!(video.contains(&"video/x-raw,format=RGBA,width=640,height=360".to_string()));
        assert!(video.contains(&"fdsink".to_string()));
        assert!(video.contains(&"sync=true".to_string()));
        assert!(video.contains(&"autoaudiosink".to_string()));
        assert!(video.contains(&"-q".to_string()));
        let audio = playback_args(Path::new("/tmp/a.flac"), None, true, DisplayOrientation::Identity);
        assert!(!audio.contains(&"fdsink".to_string()));
        assert!(!audio.contains(&"-q".to_string()));
        assert!(audio.contains(&"autoaudiosink".to_string()));
        assert!(playback_started_line("Setting pipeline to PLAYING ..."));
        assert!(playback_started_line("New clock: GstPulseSinkClock"));
        assert!(!playback_started_line("Setting pipeline to PAUSED ..."));
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("trim-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_video(path: &Path, format: &str) {
        make_video_duration(path, format, 4.);
    }

    fn make_video_duration(path: &Path, format: &str, seconds: f64) {
        let seconds = seconds.to_string();
        let mut command = Command::new("ffmpeg");
        command.args([
            "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=30",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-ac", "2", "-t",
            &seconds,
        ]);
        if format == "webm" {
            command.args([
                "-c:v", "libvpx-vp9", "-pix_fmt", "yuv420p", "-g", "60", "-b:v", "200k",
                "-deadline", "realtime", "-cpu-used", "8", "-c:a", "libopus", "-b:a", "96k",
            ]);
        } else {
            command.args([
                "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "60", "-keyint_min", "60",
                "-sc_threshold", "0", "-c:a", "aac", "-b:a", "128k",
            ]);
        }
        assert!(command.arg(path).status().unwrap().success());
    }

    fn video_frames(path: &Path) -> usize {
        let output = Command::new("ffprobe")
            .args([
                "-v", "error", "-select_streams", "v:0", "-count_frames",
                "-show_entries", "stream=nb_read_frames", "-of", "default=nw=1:nk=1",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().parse().unwrap()
    }

    fn audio_seconds(path: &Path) -> f64 {
        let output = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "s16le", "-"])
            .output()
            .unwrap();
        assert!(output.status.success());
        output.stdout.len() as f64 / (2. * 48000.)
    }

    #[test]
    fn mp4_cuts_have_exact_video_and_audio() {
        let dir = temp_dir("mp4");
        let source = dir.join("source clip.mp4");
        make_video(&source, "mp4");
        for (index, segments) in [
            vec![seg(1., 3.)],
            vec![seg(2., 4.)],
            vec![seg(0., 1.), seg(3., 4.)],
        ]
        .into_iter()
        .enumerate()
        {
            let output = dir.join(format!("trimmed-{index}.mp4"));
            write_trim(&source, &segments, false, &output).unwrap();
            assert!((58..=62).contains(&video_frames(&output)), "video frames for {segments:?}");
            let audio = audio_seconds(&output);
            assert!((1.9..=2.1).contains(&audio), "audio {audio}s for {segments:?}");
        }
        let mixed = dir.join("mixed.mp4");
        write_trim(&source, &[seg(1., 4.)], false, &mixed).unwrap();
        assert_eq!(video_frames(&mixed), 90);
        assert!((2.9..=3.1).contains(&audio_seconds(&mixed)));
        let muted = dir.join("muted.mp4");
        write_trim(&source, &[seg(0., 4.)], true, &muted).unwrap();
        assert_eq!(video_frames(&muted), 120);
        assert_eq!(probe_streams(&muted).unwrap(), (true, false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn webm_cuts_have_exact_video_and_audio() {
        let dir = temp_dir("webm");
        let source = dir.join("source clip.webm");
        make_video(&source, "webm");
        let output = dir.join("trimmed.webm");
        write_trim(&source, &[seg(0., 1.), seg(3., 4.)], false, &output).unwrap();
        let frames = video_frames(&output);
        assert!((58..=62).contains(&frames), "video frames {frames}");
        let audio = audio_seconds(&output);
        assert!((1.85..=2.15).contains(&audio), "audio {audio}s");
        let mixed = dir.join("mixed.webm");
        write_trim(&source, &[seg(1., 4.)], false, &mixed).unwrap();
        assert_eq!(video_frames(&mixed), 90);
        assert!((2.85..=3.15).contains(&audio_seconds(&mixed)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flac_cuts_are_sample_exact() {
        let dir = temp_dir("flac");
        let source = dir.join("source.flac");
        let status = Command::new("ffmpeg")
            .args([
                "-v", "error", "-y", "-f", "lavfi", "-i",
                "sine=frequency=440:sample_rate=48000", "-ac", "2", "-t", "4", "-c:a", "flac",
            ])
            .arg(&source)
            .status()
            .unwrap();
        assert!(status.success());
        for (index, segments) in [
            vec![seg(1., 3.)],
            vec![seg(0., 1.), seg(3., 4.)],
        ]
        .into_iter()
        .enumerate()
        {
            let output = dir.join(format!("trimmed-{index}.flac"));
            write_trim(&source, &segments, false, &output).unwrap();
            let duration = probe_duration(&output).unwrap();
            assert!((duration - 2.).abs() < 0.01, "duration {duration} for {segments:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_cut_plans_copy_interior_gops() {
        let keys = [0., 2., 4., 6., 8.];
        assert_eq!(
            plan_video_pieces(&[seg(1., 7.)], 8., &keys),
            vec![
                VideoPiece { range: seg(1., 2.), copy: false },
                VideoPiece { range: seg(2., 6.), copy: true },
                VideoPiece { range: seg(6., 7.), copy: false },
            ]
        );
        assert_eq!(
            plan_video_pieces(&[seg(0., 2.), seg(6., 8.)], 8., &keys),
            vec![
                VideoPiece { range: seg(0., 2.), copy: true },
                VideoPiece { range: seg(6., 8.), copy: true },
            ]
        );
        assert_eq!(
            plan_video_pieces(&[seg(1., 2.), seg(6., 7.)], 8., &keys),
            vec![
                VideoPiece { range: seg(1., 2.), copy: false },
                VideoPiece { range: seg(6., 7.), copy: false },
            ]
        );
    }

    #[test]
    fn smart_cut_stops_at_exact_boundary_for_each_container() {
        let dir = temp_dir("boundary");
        for format in ["mp4", "webm", "mkv"] {
            let source = dir.join(format!("source.{format}"));
            make_video_duration(&source, format, 6.);
            assert!(smart_copy_supported(&source, format).unwrap(), "{format} should use smart cut");
            let output = dir.join(format!("trimmed.{format}"));
            write_trim(&source, &[seg(1., 5.)], false, &output).unwrap();
            let frames = video_frames(&output);
            assert_eq!(frames, 120, "{format} frames");
            let audio = audio_seconds(&output);
            assert!((3.9..=4.1).contains(&audio), "{format} audio {audio}s");
            let duration = probe_duration(&output).unwrap();
            assert!((duration - 4.).abs() < 0.08, "{format} duration {duration}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_cut_falls_back_for_incompatible_codec() {
        let dir = temp_dir("fallback");
        let webm = dir.join("source.webm");
        make_video(&webm, "webm");
        let source = dir.join("source.mkv");
        std::fs::rename(&webm, &source).unwrap();
        assert!(!smart_copy_supported(&source, "mkv").unwrap());
        let output = dir.join("trimmed.mkv");
        write_trim(&source, &[seg(1., 3.)], false, &output).unwrap();
        assert!((58..=62).contains(&video_frames(&output)));
        let codec = Command::new("ffprobe")
            .args([
                "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name",
                "-of", "default=nw=1:nk=1",
            ])
            .arg(&output)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&codec.stdout).trim(), "h264");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotated_video_reports_display_size() {
        let dir = temp_dir("rotation");
        let source = dir.join("source.mp4");
        make_video_duration(&source, "mp4", 1.);
        let rotated = dir.join("rotated.mp4");
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-display_rotation", "90", "-i"])
            .arg(&source)
            .args(["-c", "copy"])
            .arg(&rotated)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(probe_video_orientation(&source).unwrap().size, [160, 120]);
        let orientation = probe_video_orientation(&rotated).unwrap();
        assert_eq!(orientation.kind, DisplayOrientation::Rotate90);
        assert_eq!(orientation.size, [120, 160]);
        let [width, height] = preview_size(orientation.size);
        assert_eq!(orientation.kind.videoflip_direction(), "90l");
        assert_eq!(DisplayOrientation::Rotate180.videoflip_direction(), "180");
        assert_eq!(DisplayOrientation::Rotate270.videoflip_direction(), "90r");
        assert_eq!(DisplayOrientation::FlipH.videoflip_direction(), "horiz");
        assert_eq!(DisplayOrientation::FlipV.videoflip_direction(), "vert");
        assert_eq!(DisplayOrientation::DiagonalUrLl.videoflip_direction(), "ur-ll");
        assert_eq!(DisplayOrientation::DiagonalUlLr.videoflip_direction(), "ul-lr");
        let args = playback_args(
            Path::new("rotated.mp4"),
            Some([width, height]),
            false,
            DisplayOrientation::Rotate90,
        );
        assert!(args.contains(&"videoflip".to_string()));
        assert!(args.contains(&"video-direction=90l".to_string()));
        assert!(args.contains(&format!("video/x-raw,format=RGBA,width={width},height={height}")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cover_art_is_treated_as_audio() {
        let dir = temp_dir("cover");
        let audio = dir.join("audio.flac");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v", "error", "-y", "-f", "lavfi", "-i",
                    "sine=frequency=440:sample_rate=48000", "-t", "2", "-c:a", "flac",
                ])
                .arg(&audio)
                .status()
                .unwrap()
                .success()
        );
        let cover = dir.join("cover.png");
        assert!(
            Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=red:size=32x32", "-frames:v", "1"])
                .arg(&cover)
                .status()
                .unwrap()
                .success()
        );
        let source = dir.join("source.flac");
        assert!(
            Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-i"])
                .arg(&audio)
                .arg("-i")
                .arg(&cover)
                .args([
                    "-map", "0:a", "-map", "1:v", "-c", "copy", "-disposition:v", "attached_pic",
                ])
                .arg(&source)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(probe_streams(&source).unwrap(), (false, true));
        let output = dir.join("trimmed.flac");
        write_trim(&source, &[seg(0., 1.)], false, &output).unwrap();
        assert_eq!(probe_streams(&output).unwrap(), (false, true));
        let duration = probe_duration(&output).unwrap();
        assert!((duration - 1.).abs() < 0.01);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playback_uses_safe_symlink_name() {
        let dir = temp_dir("playback-link");
        let source = dir.join(OsString::from_vec(b"a\\b'\" \xff.webm".to_vec()));
        std::fs::write(&source, b"media").unwrap();
        let link = playback_link_in(&dir, &source).unwrap();
        assert_eq!(std::fs::canonicalize(&link).unwrap(), std::fs::canonicalize(&source).unwrap());
        let args = playback_args(&link, None, true, DisplayOrientation::Identity);
        let location = args.iter().find(|arg| arg.starts_with("location=")).unwrap();
        assert!(location.contains("trim-play-"));
        assert!(!location.contains('\\') && !location.contains('\'') && !location.contains('"'));
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nearest_handle_leaves_middle_clickable() {
        let nearby = [(Handle::Boundary(1), 100.), (Handle::Boundary(2), 108.)];
        assert_eq!(nearest_handle(100.5, &nearby), Some(Handle::Boundary(1)));
        assert_eq!(nearest_handle(107.5, &nearby), Some(Handle::Boundary(2)));
        assert_eq!(nearest_handle(104., &nearby), None);
        let narrow = [(Handle::Boundary(1), 100.), (Handle::Boundary(2), 104.)];
        assert_eq!(nearest_handle(102., &narrow), None);
        assert_eq!(nearest_handle(101., &narrow), Some(Handle::Boundary(1)));
        assert!(!drag_exceeded(100., 101.5));
        assert!(drag_exceeded(100., 102.5));
    }

    #[test]
    fn muting_alone_counts_as_modified() {
        let full = [seg(0., 12.)];
        assert!(!is_modified(&full, 12., false));
        assert!(is_modified(&full, 12., true));
    }

    #[test]
    fn trim_work_folder_sits_next_to_output() {
        let dir = temp_dir("workdir");
        let output = dir.join("out.mp4");
        let work = work_dir(&output).unwrap();
        assert_eq!(work.0.parent(), Some(dir.as_path()));
        assert!(work.0.is_dir());
        let path = work.0.clone();
        drop(work);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_path_is_a_private_cache_folder() {
        let dir = temp_dir("preview-cache");
        let source = dir.join("recording.mp4");
        let path = preview_path_in(&dir, &source).unwrap();
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert_eq!(path.file_name().unwrap().to_string_lossy().rsplit('.').next(), Some("mp4"));
        assert!(dir.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_work_folders_are_cleaned() {
        let dir = temp_dir("stale-work");
        let stale = dir.join(".gnome-capt-trim-4294967295-1-0");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("piece.mp4"), b"x").unwrap();
        let live = dir.join(format!(".gnome-capt-trim-{}-1-0", std::process::id()));
        std::fs::create_dir_all(&live).unwrap();
        let output = dir.join("out.mp4");
        let work = work_dir(&output).unwrap();
        assert!(!stale.exists());
        assert!(live.exists());
        drop(work);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_colored_video(path: &Path, format: &str) {
        let mut command = Command::new("ffmpeg");
        command.args([
            "-v", "error", "-y", "-f", "lavfi", "-i",
            "color=red:size=160x120:rate=30:duration=4",
            "-vf",
            "drawbox=x=80:y=0:w=80:h=60:color=green:t=fill,drawbox=x=0:y=60:w=80:h=60:color=blue:t=fill,drawbox=x=80:y=60:w=80:h=60:color=yellow:t=fill",
        ]);
        if format == "webm" {
            command.args([
                "-c:v", "libvpx-vp9", "-pix_fmt", "yuv420p", "-g", "30", "-b:v", "150k",
                "-deadline", "realtime", "-cpu-used", "8",
            ]);
        } else {
            command.args([
                "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "30", "-keyint_min", "30",
                "-sc_threshold", "0",
            ]);
        }
        assert!(command.arg(path).status().unwrap().success());
    }

    fn corner_colors(data: &[u8], width: usize, height: usize) -> [char; 4] {
        [
            (width / 4, height / 4),
            (3 * width / 4, height / 4),
            (width / 4, 3 * height / 4),
            (3 * width / 4, 3 * height / 4),
        ]
        .map(|(x, y)| {
            let offset = (y * width + x) * 3;
            let (r, g, b) = (data[offset], data[offset + 1], data[offset + 2]);
            if r > 180 && g < 100 && b < 100 {
                'R'
            } else if g > 100 && r < 100 && b < 100 {
                'G'
            } else if b > 180 && r < 100 && g < 100 {
                'B'
            } else if r > 180 && g > 180 && b < 100 {
                'Y'
            } else {
                '?'
            }
        })
    }

    #[test]
    fn rotated_video_trim_has_consistent_orientation() {
        let dir = temp_dir("rotated-trim");
        for format in ["mp4", "webm", "mkv"] {
            let base = dir.join(format!("base.{format}"));
            make_colored_video(&base, format);
            let source = dir.join(format!("rotated.{format}"));
            assert!(
                Command::new("ffmpeg")
                    .args(["-v", "error", "-y", "-display_rotation", "90", "-i"])
                    .arg(&base)
                    .args(["-c", "copy"])
                    .arg(&source)
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(
                probe_video_orientation(&source).unwrap().kind,
                DisplayOrientation::Rotate90,
                "{format}"
            );
            let output = dir.join(format!("trimmed.{format}"));
            write_trim(&source, &[seg(0.5, 3.5)], false, &output).unwrap();
            let orientation = probe_video_orientation(&output).unwrap();
            assert_eq!(
                orientation.kind,
                DisplayOrientation::Identity,
                "{format} output keeps rotation metadata"
            );
            assert_eq!(orientation.size, [120, 160], "{format} output display size");
            let frames = video_frames(&output);
            assert!((89..=91).contains(&frames), "{format} frames {frames}");
            let raw = Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                .output()
                .unwrap();
            assert!(raw.status.success(), "{format} decode failed");
            let [width, height] = orientation.size;
            let frame_bytes = width as usize * height as usize * 3;
            assert_eq!(raw.stdout.len(), frames * frame_bytes, "{format} frame size");
            for frame in [0, frames / 2, frames - 1] {
                let data = &raw.stdout[frame * frame_bytes..(frame + 1) * frame_bytes];
                let colors = corner_colors(data, width as usize, height as usize);
                assert_eq!(colors, ['G', 'Y', 'R', 'B'], "{format} frame {frame}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirrored_display_matrices_are_detected_and_reencoded() {
        let dir = temp_dir("mirrored");
        let webm = dir.join("base.webm");
        make_colored_video(&webm, "webm");
        let base = dir.join("base.mp4");
        assert!(
            Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-i"])
                .arg(&webm)
                .args(["-c", "copy"])
                .arg(&base)
                .status()
                .unwrap()
                .success()
        );
        let cases = [
            ("hflip", vec!["-display_hflip"], DisplayOrientation::FlipH, "horiz", [160, 120]),
            ("vflip", vec!["-display_vflip"], DisplayOrientation::FlipV, "vert", [160, 120]),
            (
                "r90h",
                vec!["-display_rotation", "90", "-display_hflip"],
                DisplayOrientation::DiagonalUrLl,
                "ur-ll",
                [120, 160],
            ),
            (
                "r90v",
                vec!["-display_rotation", "90", "-display_vflip"],
                DisplayOrientation::DiagonalUlLr,
                "ul-lr",
                [120, 160],
            ),
        ];
        for (name, options, kind, direction, size) in cases {
            let source = dir.join(format!("{name}.mp4"));
            assert!(
                Command::new("ffmpeg")
                    .args(["-v", "error", "-y"])
                    .args(&options)
                    .arg("-i")
                    .arg(&base)
                    .args(["-c", "copy"])
                    .arg(&source)
                    .status()
                    .unwrap()
                    .success()
            );
            let orientation = probe_video_orientation(&source).unwrap();
            assert_eq!(orientation.kind, kind, "{name}");
            assert_eq!(orientation.size, size, "{name}");
            assert_eq!(orientation.kind.videoflip_direction(), direction, "{name}");
        }
        let flipped = dir.join("vflip.mp4");
        let output = dir.join("trimmed-vflip.mp4");
        write_trim(&flipped, &[seg(0.5, 3.5)], false, &output).unwrap();
        assert_eq!(probe_video_orientation(&output).unwrap().kind, DisplayOrientation::Identity);
        let raw = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&output)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap();
        assert!(raw.status.success());
        assert_eq!(corner_colors(&raw.stdout, 160, 120), ['B', 'Y', 'R', 'G']);

        let flipped_webm = dir.join("vflip.webm");
        assert!(
            Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-display_vflip", "-i"])
                .arg(&webm)
                .args(["-c", "copy"])
                .arg(&flipped_webm)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            probe_video_orientation(&flipped_webm).unwrap().kind,
            DisplayOrientation::FlipV
        );
        let output_webm = dir.join("trimmed-vflip.webm");
        write_trim(&flipped_webm, &[seg(0.5, 3.5)], false, &output_webm).unwrap();
        let orientation = probe_video_orientation(&output_webm).unwrap();
        assert_eq!(orientation.kind, DisplayOrientation::Identity);
        assert_eq!(orientation.size, [160, 120]);
        let frames = video_frames(&output_webm);
        assert!((89..=91).contains(&frames), "webm frames {frames}");
        let raw = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&output_webm)
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap();
        assert!(raw.status.success());
        let frame_bytes = 160 * 120 * 3;
        assert_eq!(raw.stdout.len(), frames * frame_bytes);
        for frame in [0, frames / 2, frames - 1] {
            let data = &raw.stdout[frame * frame_bytes..(frame + 1) * frame_bytes];
            assert_eq!(corner_colors(data, 160, 120), ['B', 'Y', 'R', 'G'], "frame {frame}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_previews_are_cleaned() {
        let dir = temp_dir("stale-preview");
        let stale = dir.join("trim-preview-4294967295.mp4");
        std::fs::write(&stale, b"screen").unwrap();
        let source = dir.join("recording.mp4");
        let preview = preview_path_in(&dir, &source).unwrap();
        assert!(!stale.exists());
        assert!(preview.starts_with(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
