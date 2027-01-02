# AGENTS.md

GNOME 51 Wayland capture, annotation and recording. Rust/GPUI does most; a small Shell extension does what only Shell can.

Before changing startup, the overlay, or recording, read [IMPOSSIBLE.md](IMPOSSIBLE.md).

## Commands

```sh
cargo test                # unit tests, no display needed
cargo build
./install.sh              # release build, installs program and extension for the current user
```

The shell uses the old extension until login but the new program at once. New programs must work with the previous extension: let it announce support for new requests, like `can_copy`.

## Layout

| File | Content |
|---|---|
| `src/main.rs` | Subcommands, messages to the extension, `become_command` |
| `src/overlay.rs` | The full-screen picker: a frozen picture for screenshots, the live desktop for video |
| `src/editor.rs` | Annotation tools, floating controls and copy |
| `src/draw.rs` | Shapes, effects and rendering; preview and saved files share `render` |
| `src/record.rs` | Recording: Mutter ScreenCast, PipeWire, `gst-launch-1.0` |
| `src/trim.rs` | Trim saved video/audio: cut ranges, embedded playback, save |
| `src/standalone.rs` | The extension's job when it is missing |
| `src/apps.rs` | Names and icons of playing apps |
| `src/config.rs`, `src/settings.rs` | Saved settings, settings window |
| `src/ui.rs` | Shared icons, buttons and window options |
| `extension/extension.js` | Print key, frozen screen, window placement, recording controls, notifications, clipboard |

## How the parts talk

- The extension pre-starts one process for the next capture (`gnome-capt capture`) with `GNOME_CAPT_EXTENSION=1`. Without that variable the program works on its own.
- Both sides send one JSON object per line over the program's stdin and stdout. Print nothing else to stdout; use stderr for logs.
- The extension first sends the desktop (`Desktop` in `overlay.rs`). The program sends `event` messages: `window`, `screen`, `capture`, `copy`, `annotating`, `recording`, `saved`, `failed`. Only `window`, `screen`, `capture` and `copy` get an answer. Capabilities such as `lazy_screens`, `can_live_video` and `can_capture_now` gate new requests.
- The extension shows the frozen stage dimmed as soon as it is captured, then lets the overlay window replace that preview. The overlay is transparent in video mode so the live desktop shows through.
- End of file on stdin means: stop recording.
- `become_command` replaces the process to reach the editor, recorder or settings, keeping its pid and pipes. Without copy support, the editor starts with `--no-copy` so it never sends an unanswered `copy` message.
- Temporary files are in a private folder under `$XDG_RUNTIME_DIR/gnome-capt`. The extension deletes it when the process ends.

## Things to know

- GPUI cannot put images on the Wayland clipboard. The extension does it; the editor uses the same `copy` message and waits for the answer.
- A Wayland app cannot place or raise its own windows. The extension does it.
- Never lose a capture: on an error, save the picture or recording anyway and report the error.
- `shortcut:` comments mark known limits and when to fix them.

## Testing by hand

Unit tests do not cover the extension or windows. For an isolated test, put the program in `$HOME/.local/bin` and the extension in `$HOME/.local/share/gnome-shell/extensions` under a separate `HOME` and `XDG_RUNTIME_DIR`, enable it with `gsettings`, then run:

```sh
dbus-run-session gnome-shell --headless --wayland --no-x11 --virtual-monitor 1280x800
```

A second, throwaway extension can drive it with Clutter virtual input devices.

## Style

- Plain English in code, comments, messages and docs. Comments say why, not what.
- Smallest change that works. No new dependency for a few lines.
- No personal data: no user names, home folders or host names in code, tests or docs.
- Keep `README.md` and this file in step with the code.
