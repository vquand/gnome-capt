# gnome-capt
Screen capturing, annotation, recording, compatible with Wayland

Start "Screen Capture" from the app grid. An optional GNOME Shell extension makes it replace GNOME's own tool.
Written in Rust with GPUI.

## Screenshots and annotation

![Capture overlay with area selection and the bottom toolbar](docs/screenshots/capture.webp)

*Pick an area, a screen or a window. Drag any edge or corner to resize the area. Capture saves it, Capture and annotate opens the editor, and Ctrl+C copies it. The live preview button keeps the screen updating and takes the picture when you click Capture.*

![Annotation editor showing the tools, colour controls and an annotated screenshot](docs/screenshots/annotate.webp)

*Annotation editor with a hand tool to select, move, resize and rotate items and edit text; arrow, line, pen, highlighter, rectangle, rounded rectangle, ellipse (transparent, solid, mosaic or blur inside), text (font, size, color), numbered steps and crop. Controls float over the bottom of the picture and show only what fits the chosen tool or selected item. Mosaic and blur fills can drop their border; a single colour button opens the palette above it. Blur and mosaic strength is remembered.*

## Video recording

![Video recording overlay with area selection and recording controls](docs/screenshots/video.webp)

*Record the screen, an area or a window with no sound, system sound, or the sound of one app. Choosing an area shows the live desktop. The sound button shows the icon of the app you picked. A button next to the clock shows the time and stops the recording; over a full-screen app, a small floating island does.*

- **Fast encoding**: mp4 and mkv use the NVIDIA encoder when there is one with memory to spare, otherwise the CPU. webm always uses the CPU.

## Audio recording

![Audio recording overlay with sound source and record controls](docs/screenshots/audio.webp)

*Record sound only, from the system or one app. The live preview button keeps the desktop visible while you choose the source.*

- **Trim recordings**: after saving a video or audio recording, choose **Edit** in the notification. The timeline shows start and end handles on every part: drag handles to trim or cut, drag the middle of a kept or removed part to move it along the recording, and Shift-drag to select a range. Hover parts to see their duration, and click a removed part then **Keep** to restore it. Replay the original or edited version in the same window with an orange playhead and position, original-total and edited-total timers, then save. Untouched GOP-aligned video is stream-copied when the codec matches the container (H.264 in MP4/MKV, VP9 in WebM); only partial GOPs at cut boundaries are re-encoded, with frame-exact boundary checks and full re-encode fallback, while audio is rebuilt exactly. FLAC/WAV stay lossless. **Mute** removes audio from the whole video. Button tooltips show shortcuts.

## Settings

![Settings window with screenshot, video and audio options](docs/screenshots/settings.webp)

*Choose the folder and format for images, video and audio, from the sliders button or by right-clicking the app icon.*

- **Move the panel** with the arrows button: eight places, remembered for next time.

## Install

Needs GNOME 51 on Wayland, Rust, PipeWire with `pipewire-pulse`, GStreamer with its base, good, bad, ugly, libav and PipeWire plugins, and ffmpeg for trimming recordings. The installer checks for `gst-launch-1.0`, `pactl`, `pw-dump`, `pw-link`, `ffmpeg` and `ffprobe`.

```sh
./install.sh
```

The app works at once. Log out and in once to activate the extension, and again after each update.

To go back to GNOME's own tool: `gnome-extensions disable gnome-capt@vquand`.

## With and without the extension

| | With | Without |
|---|---|---|
| Open | Print key, quick settings, app grid | App grid |
| Capture one window | Yes | No |
| Copy with Ctrl+C | Yes | No |
| Pointer in screenshots | Yes | No |
| While recording | Button next to the clock. Over a full-screen app: island in a corner, outside the recorded area if there is room | Small window you can move; GNOME's orange button also stops a video |

## Keys

| Key | Action |
|---|---|
| Enter | Capture or record |
| Ctrl+C | Copy the screenshot to the clipboard, without saving a file (also in the editor, which then closes) |
| S / C / W | Area / this screen / window |
| V | Switch between screenshot, video recording and audio recording |
| P | Show the pointer |
| Esc | Cancel |
| Ctrl+Z, Ctrl+S | Undo, save (editor or trim) |
| Ctrl+Shift+Z | Redo (editor) |
| Space, Shift+Space | Play/stop edited recording, play all (trim) |
| I, O | Cut before, cut after selection (trim) |
| K | Keep the clicked removed part (trim) |
| M | Mute or unmute video audio (trim) |
| Backspace, Delete | Cut selected range (trim) |
| Enter, Esc | Edit selected text, finish text or deselect (editor, hand tool) |

The Print key does nothing while the capture screen or the editor is open.

## Development

`cargo test` runs the tests. [AGENTS.md](AGENTS.md) explains how the program and the extension work together.

## License

MIT
