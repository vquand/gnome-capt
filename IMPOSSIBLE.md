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
- **Trigger:** micro-optimizing the prewarm path without removing PNG encoding
  or moving the UI into Shell.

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
- **Trigger:** restoring the selector but recording the window rectangle, or
  using `RecordArea` for window jobs.

## Headless Shell cannot prove physical display output

- Headless GNOME Shell uses a virtual monitor without real direct scanout, and
  capture tests read back composited frames. A transparent surface can pass all
  headless pixel checks and still be black on the real monitor.
- Use headless tests for input, UI, D-Bus, PipeWire and saved-file checks, but
  verify transparency/scanout on the real display.
- **Trigger:** claiming a transparent-window fix from `Shell.Screenshot` or
  ScreenCast readback alone.
