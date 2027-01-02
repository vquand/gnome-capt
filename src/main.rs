mod apps;
mod config;
mod draw;
mod editor;
mod overlay;
mod record;
mod settings;
mod standalone;
mod trim;
mod ui;

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::os::unix::process::CommandExt;

/// True if the GNOME extension started this process and listens to it.
/// Without it the app does everything itself, see `standalone`.
pub fn has_extension() -> bool {
    std::env::var_os("GNOME_CAPT_EXTENSION").is_some()
}

/// Tell the GNOME extension something: one JSON object per line on stdout.
pub fn emit(event: Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    // The extension may be gone (disabled, or run from a terminal). Nothing to do then.
    let _ = writeln!(out, "{event}").and_then(|_| out.flush());
}

/// The last thing a process does: without the extension this does not return.
pub fn emit_saved(path: &std::path::Path, kind: &str) {
    if !has_extension() {
        become_command(&["notify", kind, &path.to_string_lossy()]);
    }
    emit(json!({"event": "saved", "path": path, "kind": kind}));
}

pub fn emit_failed(error: &anyhow::Error) {
    eprintln!("gnome-capt: {error:#}");
    if !has_extension() {
        become_command(&["notify", "failed", &format!("{error:#}")]);
    }
    emit(json!({"event": "failed", "message": format!("{error:#}")}));
}

/// Replace this process, keeping its pid and its pipes to the extension.
/// The Wayland connection closes, so the overlay is gone at once.
pub fn become_command(args: &[&str]) -> ! {
    // An update replaces the file. The running one stays reachable through /proc.
    let program = std::env::current_exe().ok().filter(|path| path.exists()).unwrap_or("/proc/self/exe".into());
    let error = std::process::Command::new(program).args(args).exec();
    eprintln!("gnome-capt: cannot restart: {error}");
    std::process::exit(1)
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => standalone::run(),
        ["settings"] => settings::run(),
        ["capture"] => overlay::run(),
        ["notify", kind, text] => {
            // Reporting this error with another notification would never end.
            if let Err(error) = standalone::notify(kind, text) {
                eprintln!("gnome-capt: {error:#}");
            }
            Ok(())
        }
        ["annotate", file, "--no-copy"] => editor::run(file.into(), false),
        ["annotate", file] => editor::run(file.into(), has_extension()),
        ["trim", file, kind] => trim::run(file.into(), kind.into()),
        ["record", job] => record::run(serde_json::from_str(job).context("bad record job")?),
        _ => bail!("usage: gnome-capt [settings | annotate FILE | trim FILE KIND]\nWithout arguments it opens the capture screen."),
    }
}

fn main() {
    if let Err(error) = run() {
        emit_failed(&error);
        std::process::exit(1);
    }
    // A GPUI thread may still be freeing the graphics device, and crashes if the exit handlers
    // of the driver run at the same time. Everything of ours is finished, so skip them.
    unsafe { libc::_exit(0) }
}
