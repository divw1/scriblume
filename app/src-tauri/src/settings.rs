//! User preferences, stored as `settings.json` in the app data folder.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::Tier;
use crate::postprocess::Format;

const FILE: &str = "settings.json";

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Backend {
    /// The bundled llama-server with a downloaded model.
    Managed(Tier),
    /// An existing Ollama install with one of its models.
    Ollama { model: String },
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `None` until first-run setup has picked one.
    pub backend: Option<Backend>,
    /// `None` writes the output next to the source file.
    pub output_dir: Option<PathBuf>,
    /// New and changed files in this folder are converted automatically. Set it with
    /// `App::set_watch_folder`.
    pub watch_dir: Option<PathBuf>,
    /// The `.note` files in the watch folder have been noted. `false` for a folder chosen when the
    /// app only read PDFs.
    pub notes_seen: bool,
    /// The address of the tablet whose notes are copied to the watch folder. Set it with
    /// `App::set_tablet`.
    pub tablet: Option<String>,
    pub format: Format,
    pub frontmatter: bool,
    /// Look for a new version of the app when it starts.
    pub check_updates: bool,
    /// Closing the window keeps the app running, with an icon in the menu bar or tray. `None`
    /// until the user has chosen.
    pub keep_running: Option<bool>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            backend: None,
            output_dir: None,
            watch_dir: None,
            notes_seen: false,
            tablet: None,
            format: Format::Markdown,
            frontmatter: true,
            check_updates: true,
            keep_running: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("could not access {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not valid settings: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
}

impl Settings {
    /// Loads the settings from `dir`, or the defaults if there is no settings file yet.
    pub fn load(dir: &Path) -> Result<Self, SettingsError> {
        let path = dir.join(FILE);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|source| SettingsError::Parse { path, source }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(SettingsError::Io { path, source }),
        }
    }

    /// Saves to `dir`, creating it if needed. Writes a temporary file and renames it, so a
    /// crash mid-write can't leave a half-written settings file.
    pub fn save(&self, dir: &Path) -> Result<(), SettingsError> {
        let path = dir.join(FILE);
        let tmp = dir.join(format!("{FILE}.tmp"));
        let io = |source| SettingsError::Io {
            path: path.clone(),
            source,
        };
        let json = serde_json::to_vec_pretty(self).expect("settings always serialize");
        std::fs::create_dir_all(dir).map_err(io)?;
        std::fs::write(&tmp, json).map_err(io)?;
        std::fs::rename(&tmp, &path).map_err(io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_without_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::load(dir.path()).unwrap();
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.backend, None);
        assert_eq!(settings.format, Format::Markdown);
        assert!(settings.frontmatter);
        assert!(settings.check_updates);
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("not yet created");
        for settings in [
            Settings {
                backend: Some(Backend::Managed(Tier::Light)),
                output_dir: Some(PathBuf::from("/notes/out")),
                watch_dir: Some(PathBuf::from("/notes/in")),
                notes_seen: true,
                tablet: Some("http://192.168.1.20:8089".into()),
                format: Format::Text,
                frontmatter: false,
                check_updates: false,
                keep_running: Some(true),
            },
            Settings {
                backend: Some(Backend::Ollama {
                    model: "qwen3-vl:8b-instruct".into(),
                }),
                ..Settings::default()
            },
        ] {
            settings.save(&app_data).unwrap();
            assert_eq!(Settings::load(&app_data).unwrap(), settings);
        }
    }

    #[test]
    fn missing_fields_get_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), r#"{"frontmatter": false}"#).unwrap();
        let settings = Settings::load(dir.path()).unwrap();
        assert_eq!(
            settings,
            Settings {
                frontmatter: false,
                ..Settings::default()
            }
        );
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{not json").unwrap();
        assert!(matches!(
            Settings::load(dir.path()),
            Err(SettingsError::Parse { .. })
        ));
    }
}
