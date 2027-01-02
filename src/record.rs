//! Screen and sound recording: Mutter supplies the picture, PipeWire the sound, GStreamer the file.

use crate::apps::Apps;
use crate::config::Config;
use crate::{emit, emit_saved, has_extension, standalone};
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, Value as Variant};

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct App {
    pub name: String,
    pub binary: String,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub enum Sound {
    Off,
    System,
    App(App),
}

/// Part of the desktop, in logical pixels, plus the pixel size of the video.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Area {
    pub rect: [i32; 4],
    pub pixels: [u32; 2],
    pub pointer: bool,
    /// Record this Mutter window instead of the rectangle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub video: Option<Area>,
    pub sound: Sound,
}

pub fn run(job: Job) -> Result<()> {
    ensure!(job.video.is_some() || job.sound != Sound::Off, "nothing to record");
    let (stop, stopped) = channel();
    if has_extension() {
        let stop = stop.clone();
        std::thread::spawn(move || {
            // Ignore late replies from the capture screen; end of file stops recording.
            loop {
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = stop.send(());
        });
    } else {
        return standalone::recording_window(job, stop, stopped);
    }
    run_until(job, stop, stopped)
}

/// Record until something arrives on `stopped`, then report the file.
pub fn run_until(job: Job, stop: Sender<()>, stopped: Receiver<()>) -> Result<()> {
    let kind = if job.video.is_some() { "video" } else { "audio" };
    let (path, result) = record(job, stop, stopped)?;
    // Whatever was recorded is kept, even after an error. Without the extension only one
    // notification is possible, and then the error matters more.
    if result.is_ok() || has_extension() {
        emit_saved(&path, kind);
    }
    result.with_context(|| format!("the recording ended early, {} has what was recorded", path.display()))
}

fn record(job: Job, stop: Sender<()>, stopped: Receiver<()>) -> Result<(PathBuf, Result<()>)> {
    let config = Config::load();
    let output = if job.video.is_some() { &config.video } else { &config.audio };
    let path = output.new_file("Recording From")?;

    let sink = match &job.sound {
        Sound::App(app) => Some(AppSink::new(app.clone())?),
        _ => None,
    };
    let device = match (&job.sound, &sink) {
        (Sound::Off, _) => None,
        (_, Some(sink)) => Some(format!("{}.monitor", sink.name)),
        _ => Some("@DEFAULT_MONITOR@".into()),
    };
    let cast = job.video.as_ref().map(|area| ScreenCast::start(area, has_extension(), stop)).transpose()?;
    let video = cast
        .as_ref()
        .zip(job.video.as_ref())
        .map(|(cast, area)| (cast.node, area.pixels, area.window.is_some()));

    let file_name = path.file_name().context("no file name")?.to_string_lossy();
    let spawn = |nvidia: bool| {
        let mut command = Command::new("gst-launch-1.0");
        command.args(["-e", "-q"]).args(pipeline(&output.format, video, device.as_deref(), nvidia));
        // Running inside the folder keeps odd characters in its name out of the pipeline text.
        command.args(["!", "filesink", &format!("location={file_name}")]).current_dir(&output.dir);
        command.stdin(Stdio::null()).stdout(Stdio::null());
        // If this process dies, GStreamer still finishes the file.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGINT);
                Ok(())
            });
        }
        command.spawn().context("cannot run gst-launch-1.0")
    };
    let mut nvidia = video.is_some() && output.format != "webm";
    let mut gst = spawn(nvidia)?;
    let start = Instant::now();
    let mut linked = start;
    emit(json!({"event": "recording", "rect": job.video.as_ref().map(|area| area.rect)}));

    let result = loop {
        // shortcut: polls once a second, so a new stream of the app loses up to a second.
        // Switch to `pw-dump --monitor` if that is noticeable.
        let starting = nvidia && start.elapsed() < Duration::from_secs(3);
        match stopped.recv_timeout(Duration::from_millis(if starting { 50 } else { 1000 })) {
            Err(RecvTimeoutError::Timeout) => {
                if let Some(status) = gst.try_wait()? {
                    // No NVIDIA card, a size it cannot encode, or a game took all its memory.
                    if starting {
                        eprintln!("gnome-capt: no NVIDIA encoder, using the CPU");
                        nvidia = false;
                        gst = spawn(nvidia)?;
                        continue;
                    }
                    break Err(anyhow::anyhow!("GStreamer stopped early ({status})"));
                }
                if let Some(sink) = &sink
                    && linked.elapsed() >= Duration::from_secs(1)
                {
                    if let Err(error) = sink.connect_app() {
                        eprintln!("gnome-capt: {error:#}");
                    }
                    linked = Instant::now();
                }
            }
            _ => break finish(&mut gst),
        }
    };
    drop(cast);
    let size = path.metadata().map_or(0, |m| m.len());
    if size == 0 {
        let _ = std::fs::remove_file(&path);
        result?;
        bail!("the recording is empty");
    }
    Ok((path, result))
}

/// One still picture of `area`, as PNG.
pub fn still(area: &Area) -> Result<Vec<u8>> {
    let cast = ScreenCast::start(area, true, channel().0)?;
    let node = format!("path={}", cast.node);
    let mut command = Command::new("timeout");
    command.args(["10", "gst-launch-1.0", "-q", "pipewiresrc", &node, "num-buffers=1"]);
    command.args("! videoconvert ! video/x-raw,format=RGB ! pngenc compression-level=1 ! fdsink".split(' '));
    let output = command.stdin(Stdio::null()).output().context("cannot run gst-launch-1.0")?;
    ensure!(
        output.status.success() && !output.stdout.is_empty(),
        "cannot capture the screen: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn finish(gst: &mut Child) -> Result<()> {
    unsafe { libc::kill(gst.id() as i32, libc::SIGINT) };
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(status) = gst.try_wait()? {
            ensure!(status.success(), "GStreamer failed ({status})");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    gst.kill()?;
    gst.wait()?;
    bail!("GStreamer did not finish the file")
}

fn pipeline(
    format: &str,
    video: Option<(u32, [u32; 2], bool)>,
    device: Option<&str>,
    nvidia: bool,
) -> Vec<String> {
    let mut text = String::new();
    let mux = match format {
        // Fragments keep the file playable if the stream ends without warning, which is
        // how GNOME's own stop button works. A normal stop turns it into a plain mp4.
        "mp4" => "mp4mux name=mux fragment-duration=500 fragment-mode=first-moov-then-finalise",
        "webm" => "webmmux name=mux",
        "mkv" => "matroskamux name=mux",
        _ => "",
    };
    if let Some((node, [width, height], window)) = video {
        // The NVIDIA encoder takes the screen's own pixels and converts them on the card.
        let convert = if nvidia { "" } else { "videoconvert !" };
        let scale = if window { "videoscale add-borders=true" } else { "videoscale" };
        let pixels = if nvidia { "" } else { "format=I420," };
        let encoder = if nvidia {
            "nvh264enc preset=p1 tune=low-latency rc-mode=vbr const-quality=21 gop-size=120 ! video/x-h264,profile=high ! h264parse"
        } else if format == "webm" {
            "vp9enc deadline=1 cpu-used=8 row-mt=true threads=8 end-usage=cq cq-level=24 target-bitrate=20000000 keyframe-max-dist=120"
        } else {
            "x264enc tune=zerolatency speed-preset=superfast pass=qual quantizer=21 bitrate=60000 key-int-max=120 ! h264parse"
        };
        text += &format!(
            "pipewiresrc path={node} do-timestamp=true keepalive-time=100 resend-last=true ! queue ! \
             {convert} {scale} ! videorate ! \
             video/x-raw,{pixels}framerate=30/1,width={},height={},pixel-aspect-ratio=1/1 ! \
             queue ! {encoder} ! queue ! mux. ",
            // 4:2:0 video needs even sizes.
            (width & !1).max(2), (height & !1).max(2)
        );
    }
    if let Some(device) = device {
        text += &format!(
            "pulsesrc device={device} ! queue ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! "
        );
        text += match format {
            "mp4" => "avenc_aac bitrate=192000 ! aacparse ! queue ! mux. ",
            "webm" | "mkv" => "opusenc bitrate=160000 ! queue ! mux. ",
            "mp3" => "lamemp3enc target=quality quality=2 ! xingmux",
            "opus" => "opusenc bitrate=160000 ! oggmux",
            "wav" => "wavenc",
            _ => "flacenc",
        };
    }
    text += mux;
    text.split_whitespace().map(Into::into).collect()
}

struct ScreenCast {
    node: u32,
    session: Proxy<'static>,
}

impl ScreenCast {
    /// `quiet` hides GNOME's own sharing indicator, which is also a stop button.
    fn start(area: &Area, quiet: bool, stop: Sender<()>) -> Result<Self> {
        const NAME: &str = "org.gnome.Mutter.ScreenCast";
        let connection = Connection::session()?;
        let proxy = |path: OwnedObjectPath, interface: &'static str| {
            Proxy::new(&connection, NAME, path, interface)
        };
        let root = proxy("/org/gnome/Mutter/ScreenCast".try_into()?, NAME)?;
        let session: OwnedObjectPath = root
            .call("CreateSession", &(HashMap::<&str, Variant>::new(),))
            .context("GNOME refused to record the screen")?;
        let session = proxy(session, "org.gnome.Mutter.ScreenCast.Session")?;

        let [x, y, w, h] = area.rect;
        let cursor = ("cursor-mode", Variant::from(area.pointer as u32));
        let recording = ("is-recording", Variant::from(quiet));
        let stream: OwnedObjectPath = if let Some(window) = area.window {
            let options = HashMap::from([
                ("window-id", Variant::from(window)),
                cursor,
                recording,
            ]);
            session.call("RecordWindow", &(options,))?
        } else {
            let options = HashMap::from([cursor, recording]);
            session.call("RecordArea", &(x, y, w, h, options))?
        };
        let stream = proxy(stream, "org.gnome.Mutter.ScreenCast.Stream")?;
        let mut added = stream.receive_signal("PipeWireStreamAdded")?;
        let mut closed = session.receive_signal("Closed")?;
        session.call::<_, _, ()>("Start", &())?;
        let node = added.next().context("GNOME sent no video stream")?.body().deserialize()?;
        std::thread::spawn(move || {
            if closed.next().is_some() {
                let _ = stop.send(());
            }
        });
        Ok(Self { node, session })
    }
}

impl Drop for ScreenCast {
    fn drop(&mut self) {
        let _ = self.session.call::<_, _, ()>("Stop", &());
    }
}

/// A private sink that gets a copy of one app's sound. The app stays audible,
/// and a pause or a new stream of the app cannot break the recording.
struct AppSink {
    app: App,
    name: String,
    module: String,
}

const SINK_PREFIX: &str = "gnome_capt_";

impl AppSink {
    fn new(app: App) -> Result<Self> {
        remove_stale_sinks()?;
        let name = format!("{SINK_PREFIX}{}", std::process::id());
        let module = output("pactl", &[
            "load-module",
            "module-null-sink",
            &format!("sink_name={name}"),
            "sink_properties=node.description=Recording",
        ])?;
        let sink = Self { app, name, module: module.trim().into() };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !sink.connect_app()? {
            ensure!(Instant::now() < deadline, "{} is no longer playing sound", sink.app.name);
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(sink)
    }

    /// Link streams that are not linked yet. True if the app has any stream.
    fn connect_app(&self) -> Result<bool> {
        let links = missing_links(&dump()?, &self.app, &self.name);
        for (from, to) in links.iter().flatten() {
            // The stream may have ended since the dump.
            let _ = output("pw-link", &[&from.to_string(), &to.to_string()]);
        }
        Ok(links.is_some())
    }
}

impl Drop for AppSink {
    fn drop(&mut self) {
        let _ = output("pactl", &["unload-module", &self.module]);
    }
}

/// Sinks outlive a killed recorder. Remove those whose process is gone.
fn remove_stale_sinks() -> Result<()> {
    for line in output("pactl", &["list", "short", "modules"])?.lines() {
        if let Some((module, pid)) = line.split_once('\t').and_then(|(module, rest)| {
            let (_, name) = rest.split_once(&format!("sink_name={SINK_PREFIX}"))?;
            Some((module, name.split_whitespace().next()?))
        }) && !std::path::Path::new("/proc").join(pid).exists()
        {
            output("pactl", &["unload-module", module])?;
        }
    }
    Ok(())
}

fn output(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    ensure!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn dump() -> Result<Vec<Value>> {
    serde_json::from_str(&output("pw-dump", &[])?).context("cannot read pw-dump output")
}

fn app_of(object: &Value) -> Option<App> {
    let props = &object["info"]["props"];
    let text = |key: &str| props[key].as_str().unwrap_or_default().to_owned();
    if props["media.class"] != "Stream/Output/Audio" {
        return None;
    }
    let name = [text("application.name"), text("node.name")].into_iter().find(|n| !n.is_empty())?;
    Some(App { name, binary: text("application.process.binary") })
}

/// Each app once, with the properties of its first stream.
fn running_apps(dump: &[Value]) -> Vec<(App, &Value)> {
    let mut apps: Vec<(App, &Value)> = Vec::new();
    for object in dump.iter().filter(|o| o["info"]["state"] == "running") {
        if let Some(app) = app_of(object)
            && !apps.iter().any(|(known, _)| *known == app)
        {
            apps.push((app, &object["info"]["props"]));
        }
    }
    apps
}

#[derive(Clone)]
pub struct PlayingApp {
    pub app: App,
    pub label: String,
    pub icon: Option<PathBuf>,
}

/// Apps that output sound right now.
pub fn apps() -> Result<Vec<PlayingApp>> {
    let known = Apps::load();
    Ok(running_apps(&dump()?)
        .into_iter()
        .map(|(app, props)| {
            let (name, icon) = known.look_up(props);
            PlayingApp { label: name.unwrap_or_else(|| app.name.clone()), icon, app }
        })
        .collect())
}

/// Port pairs to link, or `None` if the app or the sink has no ports.
fn missing_links(dump: &[Value], app: &App, sink: &str) -> Option<Vec<(u64, u64)>> {
    let ports = |node: u64, direction: &'static str| {
        dump.iter().filter_map(move |object| {
            let props = &object["info"]["props"];
            (props["node.id"] == node && props["port.direction"] == direction)
                .then(|| Some((object["id"].as_u64()?, props["audio.channel"].as_str().unwrap_or(""))))?
        })
    };
    let sink = dump.iter().find(|o| o["info"]["props"]["node.name"] == sink)?["id"].as_u64()?;
    let inputs: Vec<_> = ports(sink, "in").collect();
    let outputs: Vec<_> = dump
        .iter()
        .filter(|object| app_of(object).as_ref() == Some(app))
        .filter_map(|object| object["id"].as_u64())
        .flat_map(|node| ports(node, "out"))
        .collect();
    if inputs.is_empty() || outputs.is_empty() {
        return None;
    }
    let linked = |from: u64, to: u64| {
        dump.iter().any(|o| o["info"]["output-port-id"] == from && o["info"]["input-port-id"] == to)
    };
    let mut links = Vec::new();
    for (from, channel) in outputs {
        for &(to, side) in &inputs {
            // Left goes left, right goes right, mono and centre go to both.
            let fits = match channel.as_bytes() {
                [.., b'L'] => side == "FL",
                [.., b'R'] => side == "FR",
                _ => true,
            };
            if fits && !linked(from, to) {
                links.push((from, to));
            }
        }
    }
    Some(links)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph() -> Vec<Value> {
        let port = |id: u32, node: u32, direction: &str, channel: &str| {
            json!({"id": id, "info": {"props": {"node.id": node, "port.direction": direction, "audio.channel": channel}}})
        };
        let stream = |id: u32, name: &str, state: &str| {
            json!({"id": id, "info": {"state": state, "props": {
                "media.class": "Stream/Output/Audio", "application.name": name, "application.process.binary": "bin"}}})
        };
        vec![
            json!({"id": 1, "info": {"props": {"node.name": "sink", "media.class": "Audio/Sink"}}}),
            port(10, 1, "in", "FL"),
            port(11, 1, "in", "FR"),
            stream(2, "Music", "running"),
            port(20, 2, "out", "FL"),
            port(21, 2, "out", "FR"),
            stream(3, "Music", "running"),
            port(30, 3, "out", "MONO"),
            stream(4, "Paused", "idle"),
            port(40, 4, "out", "FL"),
            json!({"id": 50, "info": {"output-port-id": 20, "input-port-id": 10}}),
        ]
    }

    #[test]
    fn links_only_the_chosen_app_and_only_once() {
        let app = App { name: "Music".into(), binary: "bin".into() };
        assert_eq!(missing_links(&graph(), &app, "sink"), Some(vec![(21, 11), (30, 10), (30, 11)]));
        let other = App { name: "Gone".into(), ..app };
        assert_eq!(missing_links(&graph(), &other, "sink"), None);
    }

    #[test]
    fn lists_each_playing_app_once() {
        let names: Vec<_> = running_apps(&graph()).into_iter().map(|(app, _)| app.name).collect();
        assert_eq!(names, ["Music"]);
    }

    #[test]
    fn area_window_is_optional() {
        let plain: Area = serde_json::from_str(
            r#"{"rect":[0,0,100,100],"pixels":[100,100],"pointer":false}"#,
        )
        .unwrap();
        assert_eq!(plain.window, None);
        let job = Job {
            video: Some(Area { window: Some(42), ..plain }),
            sound: Sound::Off,
        };
        let back: Job = serde_json::from_str(&serde_json::to_string(&job).unwrap()).unwrap();
        assert_eq!(back.video.unwrap().window, Some(42));
    }

    #[test]
    fn window_recording_preserves_aspect() {
        let window = pipeline("mp4", Some((1, [640, 400], true)), None, false).join(" ");
        assert!(window.contains("videoscale add-borders=true"));
        let area = pipeline("mp4", Some((1, [640, 400], false)), None, false).join(" ");
        assert!(!area.contains("add-borders"));
    }
}
