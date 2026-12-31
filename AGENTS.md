# AGENTS.md

Screen capture, annotation and recording for GNOME 51 on Wayland. A Rust program (GPUI) does almost everything. A small GNOME Shell extension does only what the shell alone can do.

## Commands

```sh
cargo test                # unit tests, no display needed
cargo build
./install.sh              # release build, installs program and extension for the current user
```

The shell keeps the old extension code until the next login, but uses a new program at once. So a new program must cope with the previous extension: for a new message that needs an answer, let the extension announce support first, like `can_copy`.

## Layout

| File | Content |
|---|---|
| `src/main.rs` | Subcommands, messages to the extension, `become_command` |
| `src/overlay.rs` | The full-screen picker over a frozen picture of the desktop |
| `src/editor.rs` | The annotation window: tools, floating controls, selection handles, copy |
| `src/draw.rs` | Shapes, rotation, fills, mosaic and blur, rendering and saving. Preview and saved file share `render` |
| `src/record.rs` | Recording: Mutter ScreenCast, PipeWire, `gst-launch-1.0` |
| `src/standalone.rs` | What the extension would do, for when it is missing |
| `src/apps.rs` | Names and icons of apps that play sound |
| `src/config.rs`, `src/settings.rs` | Saved settings, including mosaic and blur levels, and their window |
| `src/ui.rs` | Shared icons, buttons and window options |
| `extension/extension.js` | Print key, frozen screen, window placement, recording controls, notifications, clipboard |

## How the parts talk

- The extension starts one process per capture (`gnome-capt capture`) with `GNOME_CAPT_EXTENSION=1`. Without that variable the program works on its own.
- Both sides send one JSON object per line over the program's stdin and stdout. Print nothing else to stdout; use stderr for logs.
- The extension first sends the desktop (`Desktop` in `overlay.rs`). The program sends `event` messages: `window`, `screen`, `copy`, `annotating`, `recording`, `saved`, `failed`. Only `window`, `screen` and `copy` get an answer. The extension announces `lazy_screens` before the program asks for another monitor's picture with `screen`.
- The extension shows the frozen stage dimmed as soon as it is captured, then lets the overlay window replace that preview.
- End of file on stdin means: stop recording.
- To go from picker to editor, recorder or settings, the process replaces itself (`become_command`). It keeps its pid and pipes, and the overlay is gone at once. When the extension cannot copy, the picker starts the editor with `--no-copy` so it never sends a `copy` message the extension would not answer.
- Temporary files are in a private folder under `$XDG_RUNTIME_DIR/gnome-capt`. The extension deletes it when the process ends.

## Things to know

- GPUI cannot put images on the Wayland clipboard. The extension does it; the editor uses the same `copy` message and waits for the answer.
- A Wayland app cannot place or raise its own windows. The extension does it.
- Never lose a capture: on an error, save the picture or recording anyway and report the error.
- `shortcut:` comments mark known limits and when to fix them.

## Testing by hand

Unit tests do not cover the extension or the windows. To try them without touching the running session, use a separate `HOME` and `XDG_RUNTIME_DIR` with the program in `$HOME/.local/bin` and the extension in `$HOME/.local/share/gnome-shell/extensions`, enable the extension with `gsettings`, and start:

```sh
dbus-run-session gnome-shell --headless --wayland --no-x11 --virtual-monitor 1280x800
```

A second, throwaway extension can drive it with Clutter virtual input devices.

## Style

- Plain English in code, comments, messages and docs. Comments say why, not what.
- Smallest change that works. No new dependency for a few lines.
- No personal data: no user names, home folders or host names in code, tests or docs.
- Keep `README.md` and this file in step with the code.
