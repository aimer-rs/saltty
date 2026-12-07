//! Persistent user preferences for Saltty stored under the platform application data directory.
//!
//! Uses a small, human-readable `key = value` file (`settings.conf`) inside
//! `aimer::storage::app_data_dir("rs.aimer.saltty")` so startup reads are synchronous,
//! zero-dependency, and tolerant of missing or partially malformed files.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::widget::scroll::{ScrollMode, ScrollSettings};

/// Persistent Saltty preferences shared across launches and windows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SalttySettings {
    /// Scroll mode (`Smooth` vs `Line`) and speed multiplier.
    pub scroll: ScrollSettings,
    /// When `true`, render Windows paths with `/` and translate path `/` input to `\`.
    pub unix_paths: bool,
}

impl SalttySettings {
    /// Application identifier matching `group` in `Aimer.toml`.
    pub const APP_ID: &'static str = "rs.aimer.saltty";
    /// File name inside the platform app data directory.
    pub const FILE_NAME: &'static str = "settings.conf";

    /// Resolves the platform-specific path to Saltty's settings file, if available.
    pub fn default_path() -> Option<PathBuf> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            aimer::storage::app_data_dir(Self::APP_ID)
                .ok()
                .map(|dir| dir.join(Self::FILE_NAME))
        }
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
    }

    /// Loads persisted settings from the default platform path, falling back to [`Self::default`]
    /// when the file does not exist or cannot be read.
    pub fn load() -> Self {
        let Some(path) = Self::default_path() else {
            return Self::default();
        };
        Self::load_from_path(&path)
    }

    /// Loads persisted settings from `path`, falling back to defaults for missing or invalid keys.
    pub fn load_from_path(path: &Path) -> Self {
        let Ok(contents) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&contents)
    }

    /// Persists settings to the default platform path.
    pub fn save(&self) -> io::Result<()> {
        let Some(path) = Self::default_path() else {
            return Ok(());
        };
        self.save_to_path(&path)
    }

    /// Atomically writes settings to `path` via a sibling temporary file.
    pub fn save_to_path(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let encoded = self.encode();
        let tmp_name = format!(
            "{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(Self::FILE_NAME),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        fs::write(&tmp_path, encoded.as_bytes())?;
        if let Err(err) = fs::rename(&tmp_path, path) {
            // On Windows, `fs::rename` fails with `AlreadyExists` when replacing an existing file
            // across some filesystems; write directly and clean up the temporary file.
            let _ = fs::remove_file(&tmp_path);
            fs::write(path, encoded.as_bytes()).map_err(|_| err)?;
        }
        Ok(())
    }

    /// Serializes settings into a stable, human-readable `key = value` format.
    pub fn encode(&self) -> String {
        let mode = match self.scroll.mode {
            ScrollMode::Smooth => "smooth",
            ScrollMode::Line => "line",
        };
        let speed = ScrollSettings::clamp_speed(self.scroll.speed);
        format!(
            "scroll_mode = {mode}\nscroll_speed = {speed:.2}\nunix_paths = {}\n",
            self.unix_paths
        )
    }

    /// Parses settings from `key = value` lines, ignoring unknown keys, comments, and invalid values.
    pub fn parse(input: &str) -> Self {
        let mut settings = Self::default();
        for raw_line in input.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "scroll_mode" => match value.to_ascii_lowercase().as_str() {
                    "smooth" => settings.scroll.mode = ScrollMode::Smooth,
                    "line" => settings.scroll.mode = ScrollMode::Line,
                    _ => {}
                },
                "scroll_speed" => {
                    if let Ok(parsed) = value.parse::<f32>() {
                        if parsed.is_finite() {
                            settings.scroll.speed = ScrollSettings::clamp_speed(parsed);
                        }
                    }
                }
                "unix_paths" => match value.to_ascii_lowercase().as_str() {
                    "true" | "1" => settings.unix_paths = true,
                    "false" | "0" => settings.unix_paths = false,
                    _ => {}
                },
                _ => {}
            }
        }
        settings
    }
}

impl Default for SalttySettings {
    fn default() -> Self {
        Self {
            scroll: ScrollSettings::default(),
            unix_paths: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_settings_through_disk_and_overwrites_cleanly() {
        let dir = std::env::temp_dir().join(format!("saltty-settings-test-{}", std::process::id()));
        let path = dir.join(SalttySettings::FILE_NAME);
        let _ = fs::remove_dir_all(&dir);

        // Missing file loads defaults cleanly.
        assert_eq!(SalttySettings::load_from_path(&path), SalttySettings::default());

        let first = SalttySettings {
            scroll: ScrollSettings::new(ScrollMode::Line, 1.5),
            unix_paths: true,
        };
        first.save_to_path(&path).expect("save first settings");
        assert_eq!(SalttySettings::load_from_path(&path), first);

        // Subsequent save replaces existing file without errors on Windows.
        let second = SalttySettings {
            scroll: ScrollSettings::new(ScrollMode::Smooth, 2.0),
            unix_paths: false,
        };
        second.save_to_path(&path).expect("overwrite settings");
        assert_eq!(SalttySettings::load_from_path(&path), second);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_handles_crlf_comments_unknown_keys_and_invalid_values() {
        let raw = "\r\n# comment\r\nscroll_mode = LINE\r\nscroll_speed = 99.0\r\nunix_paths = true\r\nunknown = 123\r\nmalformed_line\r\n";
        let parsed = SalttySettings::parse(raw);
        assert_eq!(parsed.scroll.mode, ScrollMode::Line);
        assert_eq!(parsed.scroll.speed, ScrollSettings::MAX_SPEED);
        assert!(parsed.unix_paths);

        // NaN / garbage falls back to defaults without panicking.
        let bad = "scroll_mode = bogus\nscroll_speed = NaN\nunix_paths = maybe\n";
        assert_eq!(SalttySettings::parse(bad), SalttySettings::default());
    }
}
