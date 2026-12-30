use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const IMAGE_FORMATS: &[&str] = &["png", "jpg", "webp"];
pub const VIDEO_FORMATS: &[&str] = &["mp4", "webm", "mkv"];
pub const AUDIO_FORMATS: &[&str] = &["flac", "mp3", "opus", "wav"];

#[derive(Clone, Serialize, Deserialize)]
pub struct Output {
    pub dir: PathBuf,
    pub format: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub image: Output,
    pub video: Output,
    pub audio: Output,
    /// Place of the capture panel in a 3x3 grid, row by row. The centre (4) is not used.
    pub panel: usize,
    /// Mosaic and blur strength, remembered between sessions.
    pub pixelate_level: f32,
    pub blur_level: f32,
}

impl Default for Config {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_default();
        let output = |base: Option<PathBuf>, fallback: &str, sub: &str, format: &str| Output {
            dir: base.unwrap_or_else(|| home.join(fallback)).join(sub),
            format: format.into(),
        };
        Self {
            image: output(dirs::picture_dir(), "Pictures", "Screenshots", "png"),
            video: output(dirs::video_dir(), "Videos", "Screencasts", "mp4"),
            audio: output(dirs::audio_dir(), "Music", "Recordings", "flac"),
            panel: 7,
            pixelate_level: 5.,
            blur_level: 5.,
        }
    }
}

fn file() -> PathBuf {
    dirs::config_dir().unwrap_or_default().join("gnome-capt/config.json")
}

impl Config {
    pub fn load() -> Self {
        let Ok(text) = std::fs::read_to_string(file()) else {
            return Self::default();
        };
        let mut config: Self = serde_json::from_str(&text).unwrap_or_else(|error| {
            eprintln!("gnome-capt: ignoring broken {}: {error}", file().display());
            Self::default()
        });
        let default = Self::default();
        if config.panel > 8 || config.panel == 4 {
            config.panel = default.panel;
        }
        if !config.pixelate_level.is_finite() {
            config.pixelate_level = default.pixelate_level;
        }
        if !config.blur_level.is_finite() {
            config.blur_level = default.blur_level;
        }
        config.pixelate_level = config.pixelate_level.clamp(1., 10.);
        config.blur_level = config.blur_level.clamp(1., 10.);
        for (output, formats, fallback) in [
            (&mut config.image, IMAGE_FORMATS, default.image),
            (&mut config.video, VIDEO_FORMATS, default.video),
            (&mut config.audio, AUDIO_FORMATS, default.audio),
        ] {
            if !formats.contains(&output.format.as_str()) {
                output.format = fallback.format;
            }
        }
        config
    }

    pub fn save(&self) -> Result<()> {
        let file = file();
        std::fs::create_dir_all(file.parent().context("no config folder")?)?;
        std::fs::write(&file, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("cannot write {}", file.display()))
    }
}

impl Output {
    /// A path that does not exist yet, in a folder that does.
    pub fn new_file(&self, prefix: &str) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("cannot create {}", self.dir.display()))?;
        let time = jiff::ZonedDateTime::now().strftime("%Y-%m-%d %H-%M-%S").to_string();
        Ok(free_name(&self.dir, &format!("{prefix} {time}"), &self.format))
    }
}

fn free_name(dir: &Path, stem: &str, extension: &str) -> PathBuf {
    let mut path = dir.join(format!("{stem}.{extension}"));
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}.{extension}"));
        n += 1;
    }
    path
}

#[cfg(test)]
mod tests {
    #[test]
    fn never_reuses_a_name() {
        let dir = std::env::temp_dir().join(format!("gnome-capt-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.png"), "").unwrap();
        assert_eq!(super::free_name(&dir, "a", "png"), dir.join("a-1.png"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
