//! The name and icon of an app that plays sound, from its desktop entry.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Entry {
    /// File name without `.desktop`.
    id: String,
    name: String,
    icon: String,
    class: String,
    program: String,
}

pub struct Apps {
    entries: Vec<Entry>,
    icon_folders: Vec<PathBuf>,
}

/// "Space Golf" and "SpaceGolf.exe" are the same app.
fn simplify(text: &str) -> String {
    let text = text.to_lowercase();
    text.strip_suffix(".exe").unwrap_or(&text).chars().filter(|c| c.is_alphanumeric()).collect()
}

fn parse(id: &str, text: &str) -> Entry {
    let main = text.split("\n[").find(|group| group.trim_start_matches('[').starts_with("Desktop Entry]")).unwrap_or("");
    let value = |key: &str| {
        main.lines()
            .find_map(|line| line.strip_prefix(key)?.trim_start().strip_prefix('='))
            .map(|value| value.trim().to_owned())
            .unwrap_or_default()
    };
    let exec = value("Exec");
    let program = exec.split_whitespace().next().unwrap_or_default().trim_matches('"');
    Entry {
        id: id.into(),
        name: value("Name"),
        icon: value("Icon"),
        class: value("StartupWMClass"),
        program: program.rsplit('/').next().unwrap_or_default().into(),
    }
}

/// The first key that matches wins, so put the most exact one first.
fn find<'a>(entries: &'a [Entry], keys: &[String]) -> Option<&'a Entry> {
    keys.iter().map(|key| simplify(key)).filter(|key| !key.is_empty()).find_map(|key| {
        let by = |field: fn(&Entry) -> &str| entries.iter().find(|entry| simplify(field(entry)) == key);
        by(|entry| &entry.id)
            .or_else(|| by(|entry| &entry.class))
            .or_else(|| by(|entry| &entry.name))
            .or_else(|| by(|entry| entry.id.rsplit('.').next().unwrap_or_default()))
            .or_else(|| by(|entry| &entry.program))
    })
}

/// Steam gives its games a window class made of this number.
fn steam_class(environment: &[u8]) -> Option<String> {
    environment.split(|b| *b == 0).find_map(|variable| {
        let id = std::str::from_utf8(variable).ok()?.strip_prefix("STEAM_COMPAT_APP_ID=")?;
        (id != "0" && !id.is_empty()).then(|| format!("steam_app_{id}"))
    })
}

impl Apps {
    pub fn load() -> Self {
        let mut data = vec![dirs::data_dir().unwrap_or_default()];
        let system = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        data.extend(system.split(':').map(PathBuf::from));

        let mut entries = Vec::new();
        for file in data.iter().filter_map(|dir| dir.join("applications").read_dir().ok()).flatten().flatten() {
            let path = file.path();
            if path.extension().is_some_and(|e| e == "desktop")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                entries.push(parse(&path.file_stem().unwrap_or_default().to_string_lossy(), &text));
            }
        }

        let theme = Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "icon-theme"])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().trim_matches('\'').to_owned())
            .unwrap_or_default();
        let mut icon_folders = Vec::new();
        for theme in [theme.as_str(), "hicolor", "Adwaita"].into_iter().filter(|theme| !theme.is_empty()) {
            for dir in &data {
                for size in ["scalable", "256x256", "128x128", "96x96", "64x64", "48x48", "32x32"] {
                    icon_folders.push(dir.join("icons").join(theme).join(size).join("apps"));
                }
            }
        }
        icon_folders.extend(data.iter().map(|dir| dir.join("pixmaps")));
        Self { entries, icon_folders }
    }

    /// The desktop name and the icon file for a PipeWire stream, as far as known.
    pub fn look_up(&self, props: &Value) -> (Option<String>, Option<PathBuf>) {
        let text = |key: &str| props[key].as_str().unwrap_or_default().to_owned();
        // The id is a string or a number, depending on the client.
        let pid = props["application.process.id"].to_string();
        let steam = std::fs::read(Path::new("/proc").join(pid.trim_matches('"')).join("environ"))
            .ok()
            .and_then(|environment| steam_class(&environment));
        let keys = [
            steam.unwrap_or_default(),
            text("pipewire.access.portal.app_id"),
            text("application.id"),
            text("application.icon-name"),
            text("application.name"),
            text("application.process.binary"),
        ];
        let entry = find(&self.entries, &keys);
        let icon = entry
            .and_then(|entry| self.icon_file(&entry.icon))
            .or_else(|| self.icon_file(&text("application.icon-name")));
        (entry.map(|entry| entry.name.clone()).filter(|name| !name.is_empty()), icon)
    }

    fn icon_file(&self, icon: &str) -> Option<PathBuf> {
        if icon.is_empty() {
            return None;
        }
        if icon.starts_with('/') {
            return Some(PathBuf::from(icon)).filter(|path| path.is_file());
        }
        self.icon_folders
            .iter()
            .flat_map(|folder| ["svg", "png"].map(|kind| folder.join(format!("{icon}.{kind}"))))
            .find(|path| path.is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_apps_by_steam_id_name_and_id() {
        let entries = [
            parse("steam", "[Desktop Entry]\nName=Steam\nExec=/usr/bin/steam %U\nIcon=steam\n"),
            parse(
                "steam-proton-23",
                "[Desktop Entry]\nName=Space Golf\nExec=/usr/bin/steam steam://rungameid/23\nIcon=/x/a.png\n\
                 StartupWMClass=steam_app_23\n[Desktop Action a]\nName=Other\nIcon=no\n",
            ),
            parse("org.mozilla.firefox", "[Desktop Entry]\nName=Web\nName[vi]=Lưới\nExec=firefox\nIcon=firefox\n"),
        ];
        let icon = |keys: &[&str]| {
            find(&entries, &keys.iter().map(|key| key.to_string()).collect::<Vec<_>>()).map(|entry| entry.icon.as_str())
        };
        let steam = steam_class(b"A=1\0STEAM_COMPAT_APP_ID=23\0B=2").unwrap();
        assert_eq!(icon(&[&steam, "wine64-preloader"]), Some("/x/a.png"));
        assert_eq!(icon(&["", "SpaceGolf.exe"]), Some("/x/a.png"));
        assert_eq!(icon(&["Firefox"]), Some("firefox"));
        assert_eq!(icon(&["steam"]), Some("steam"));
        assert_eq!(icon(&["unknown", ""]), None);
        assert_eq!(steam_class(b"STEAM_COMPAT_APP_ID=0\0"), None);
    }
}
