# IMPOSSIBLE — capture overlay, startup and recording traps

Read this before changing capture startup, the transparent overlay, or recording.
These failures already happened and looked like unrelated bugs at first.

## Transparent video overlay is black on the physical monitor

- **Symptom:** switching to video draws the panel and selection border, but the
  whole background is black on the monitor.
- **Why it looked fixed:** ScreenCast and Shell screenshot readback still showed
  the live desktop behind the overlay. Those paths read the composited scene;
  the physical display can scan out the transparent fullscreen surface directly
  and show black.
- **Cause:** a fullscreen transparent GPUI window can be unredirected/direct
  scanned out. Alpha blending is bypassed on the display path.
- **Fix:** keep Mutter unredirect inhibited while the overlay window exists.
  `Run.sendDesktop` calls `global.compositor.disable_unredirect()` and the
  overlay lock is released on `unmanaging` or process exit. Recording controls
  keep their own disable/enable pair.
- **Fallback:** the extension announces `can_live_video` in the desktop message.
  Only skip painting the frozen picture when that flag is true. Old extensions
  and standalone mode leave it false and keep the frozen overlay.
- **Never:** pair `disable_unredirect`/`enable_unredirect` loosely. Mutter
  refcounts the calls and warns when unbalanced.
- **Trigger:** removing the lock, changing window transparency/decorations, or
  judging the fix only from headless or ScreenCast screenshots.

## Do not pre-create or minimize a warm capture window

- **Symptom:** a warm window restored from minimized showed black/transparent
  content, missed signals, or had stale preview placement.
- **Why:** minimized GPUI windows receive no frame callbacks; Wayland ignores
  `show: false`; early unminimize races Shell's frozen preview and focus.
- **Rule:** prewarm only the process (`gnome-capt capture`) waiting on stdin,
  never a window. Open the overlay window only after the desktop picture is
  ready, as `src/overlay.rs` does now.
- **Trigger:** attempts to make startup "instant" by creating a hidden window,
  minimizing it, or waiting for frame callbacks to mark it ready.

## A separate process cannot match GNOME's native capture speed

- GNOME's native screenshot controls already live in Shell and use GPU textures.
- This tool must start a process, write/read PNGs, and create a GPU window.
  Measured warm startup was about 0.56 s at 1280×800 and 1.1 s at 2560×1440;
  PNG encoding alone was about 0.17 s and 0.67 s. Full parity would require
  moving the UI into Shell.
- Prewarming one process costs about 23 MB RSS (about 20 MB PSS) after nine idle
  minutes on 2027-01-02. Do not multiply it with extra hidden windows.
- **Stale prewarm:** after `install.sh` replaces the executable, an existing
  prewarmed process still runs the old file (and `become_command` keeps using
  `/proc/self/exe`). Record the program path and file signature (size, mtime,
  inode, device) when prewarming; discard and replace the process if they change.
- **Best effort:** spawning the prewarm process must not abort extension enable
  or skip notification/cleanup in `finished()`. Catch and log spawn failures.
- **Trigger:** micro-optimizing the prewarm path without removing PNG encoding
  or moving the UI into Shell, or prewarming without checking for a replaced
  binary.

## Old extension code stays loaded until login

- The Shell loads extension JavaScript at login; the program binary updates
  immediately. `install.sh` says to log out and in for extension changes.
- **Rule:** new programs must work with the previous extension. Announce new
  capabilities first (`can_copy`, `lazy_screens`) instead of requiring them.
  Do not make startup depend on new extension messages.
- **Trigger:** testing an extension change without logout/login and assuming
  the new JavaScript is running.

## Recording a window is not recording a fixed rectangle

- Mutter ScreenCast supports `RecordWindow` with a `window-id` (`t` variant).
  `src/record.rs` passes the window ID in `Area.window`.
- A fixed `RecordArea` stops following a window when it moves or resizes.
- Keep the window/app selector visible in video mode; it is not Image-only.
- **Buffer size:** `get_frame_rect()` excludes client-side shadows, while the
  window stream captures the whole surface buffer (`get_buffer_rect()`). Send
  buffer dimensions for window jobs and use `videoscale add-borders=true` so
  resizing does not stretch the recording.
- **Audio mode:** selecting a window then switching to audio-only must still
  produce `video: None`; never let the window branch create a video job.
- **Trigger:** restoring the selector but recording the window rectangle, using
  `RecordArea` for window jobs, or sizing window video from frame dimensions.

## Headless Shell cannot prove physical display output

- Headless GNOME Shell uses a virtual monitor without real direct scanout, and
  capture tests read back composited frames. A transparent surface can pass all
  headless pixel checks and still be black on the real monitor.
- Use headless tests for input, UI, D-Bus, PipeWire and saved-file checks, but
  verify transparency/scanout on the real display.
- **Trigger:** claiming a transparent-window fix from `Shell.Screenshot` or
  ScreenCast readback alone.

## Live screenshot and audio preview need fresh capture

- The screenshot/audio live toggle is not just a visual change: in Image mode a
  live capture must request a new frame at click time (`capture` event), and a
  live window capture must recapture the window actor. Audio live mode only
  needs the transparent desktop background.
- The extension announces `can_capture_now`; Image live preview requires both
  `can_live_video` and `can_capture_now`. Audio live preview requires
  `can_live_video`. Old extensions keep the frozen overlay and hide the toggle.
- Hide the overlay window actor only around `screenshot_stage_to_content`,
  then restore it before writing the PNG. Leaving it visible puts the panel and
  selection in the saved screenshot; leaving it hidden flashes the overlay away
  for the whole encode.

## Trimming recordings must cut exactly

- Do not trim with ffmpeg's concat demuxer `inpoint`/`outpoint`. Stream-copy
  snaps to keyframes and keeps removed media; re-encoding that concat output
  still keeps removed audio and video (keeping 2–8 s of 8 s produced all 8 s).
  For video, split each kept segment into GOP-aligned interior pieces copied
  with `-c:v copy` and partial boundary GOPs re-encoded locally (H.264 CRF 18
  or VP9 CRF 24). Probe keyframes with packet flags (`K`); `-skip_frame nokey`
  misreports VP9. Restrict copying to matching codec/profile/pixel format
  (H.264 High yuv420p in MP4/MKV, VP9 Profile 0 yuv420p in WebM). Stream copy
  can include the next keyframe or shift B-frame timestamps, so cap each piece
  with `-frames:v` from source packet PTS and verify copied pieces and the
  concat output are frame-exact; otherwise fall back to full `trim`/`atrim` +
  `concat` re-encode. Sources with any non-identity display matrix (rotation
  or mirror) always use full re-encode because copied pieces retain metadata
  while re-encoded pieces bake it into pixels. Rebuild audio with `-filter_complex`
  `atrim`/`asetpts` + `concat` so audio cuts stay exact. FLAC and WAV stay
  lossless. Muted video omits audio from output and playback. Keep trim work
  files in a private folder on the output filesystem, not tmpfs, and remove
  stale `.gnome-capt-trim-<dead-pid>-*` folders before starting work.
- **Playback stays in the trim window:** do not spawn `gst-play-1.0`, which
  opens a separate player window. `gst-launch-1.0` decodes video to raw RGBA
  through `fdsink fd=1 sync=true`; the Rust thread reads fixed-size frames and
  GPUI paints them in the same window, while `autoaudiosink` plays sound. Keep
  `sync=true` so video follows the audio clock, and use `video/x-raw` caps so
  `decodebin` links the video branch rather than the audio branch. Put
  `videoconvert ! videoflip ! videoconvert` before scaling, with explicit
  direction from the full ffprobe display matrix (`90l`, `90r`, `180`, `horiz`,
  `vert`, `ul-lr`, `ur-ll`), because Matroska/WebM demuxing drops
  `image-orientation` metadata and `videoflip` rejects some decoder pixel
  formats before conversion. Edited previews are already oriented, so play
  them with `identity`. Play through a safe symlink
  in the private runtime folder because `gst-launch` parses file names; ignore
  `attached_pic` cover art when probing video. The video playback clock starts
  at the first frame; audio-only playback omits `-q` and starts the clock when
  `gst-launch` reports PLAYING or a new clock.
- `ffmpeg` and `ffprobe` are required for trimming; `gst-launch-1.0` and the
  GStreamer base/good plugins are required for embedded playback. Keep the
  preview file and its work folder in a private cache folder on disk, not
  tmpfs, and remove the preview when edits change or the editor closes. Remove
  stale `trim-preview-<dead-pid>.*` files when creating a new preview. Reserve
  output names with `create_new` so two trim windows cannot overwrite each
  other.
- Background preview and save work must block closing the window; otherwise the
  process exits while ffmpeg keeps writing an orphaned preview or partial file.
- **Trim tests need real ffmpeg:** the integration tests spawn `ffmpeg` and
  `ffprobe` to test exact cuts across MP4, WebM and FLAC; they cannot be pure
  Rust tests. The CI workflow must install the `ffmpeg` package, or the tests
  fail with `NotFound` before testing anything.
- Trigger: replacing selective GOP copying with full re-encode or concat
  demuxer `inpoint`, removing the busy close guard, choosing output names with
  a plain `exists()` check, or dropping `ffmpeg` from the CI system packages.
