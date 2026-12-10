//! Persisted user settings at `~/.config/suisho/config.json`.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// The identifying metadata of a track, without any playback state. Stored in
/// favourites and in the “last played” slot so the player can come back to a
/// song without a fresh search.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedTrack {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub duration: f64,
}

/// What the app was playing when it last closed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaybackState {
    pub track: SavedTrack,
    #[serde(default)]
    pub position: f64,
    #[serde(default)]
    pub playing: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub youtube_api_key: Option<String>,
    #[serde(default = "default_volume")]
    pub volume: f32,
    #[serde(default)]
    pub favorites: Vec<SavedTrack>,
    #[serde(default)]
    pub last: Option<PlaybackState>,
}

fn default_volume() -> f32 {
    // The Figma volume bar sits at 233/376.
    0.62
}

impl Default for Config {
    fn default() -> Self {
        Self {
            youtube_api_key: std::env::var("YOUTUBE_API_KEY")
                .ok()
                .filter(|s| !s.is_empty()),
            volume: default_volume(),
            favorites: Vec::new(),
            last: None,
        }
    }
}

pub fn path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("suisho")
        .join("config.json")
}

impl Config {
    pub fn load() -> Self {
        let mut cfg = match fs::read_to_string(path()) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Config::default(),
        };
        if cfg.volume.is_nan() {
            cfg.volume = default_volume();
        }
        cfg.volume = cfg.volume.clamp(0.0, 1.0);
        cfg
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let p = path();
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)?;
        }
        let bytes = serde_json::to_string_pretty(self)?;
        let tmp = p.with_extension("json.tmp");
        {
            use std::io::Write;
            #[cfg(unix)]
            let mut file = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)?
            };
            #[cfg(not(unix))]
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(bytes.as_bytes())?;
            file.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &p)?;
        Ok(())
    }

    pub fn key(&self) -> Option<&str> {
        self.youtube_api_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn is_favorite(&self, id: &str) -> bool {
        self.favorites.iter().any(|t| t.id == id)
    }

    /// Add or remove `track` from favourites. Returns the new liked state.
    pub fn toggle_favorite(&mut self, track: &SavedTrack) -> bool {
        if let Some(i) = self.favorites.iter().position(|t| t.id == track.id) {
            self.favorites.remove(i);
            false
        } else {
            self.favorites.push(track.clone());
            true
        }
    }
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("suisho")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favourites_toggle_and_persist_state() {
        let mut cfg = Config::default();
        let track = SavedTrack {
            id: "abc".into(),
            title: "Song".into(),
            artist: "Artist".into(),
            ..Default::default()
        };
        assert!(!cfg.is_favorite("abc"));
        assert!(cfg.toggle_favorite(&track));
        assert!(cfg.is_favorite("abc"));
        assert!(!cfg.toggle_favorite(&track));
        assert!(!cfg.is_favorite("abc"));
    }

    #[test]
    fn old_config_without_new_fields_still_loads() {
        let cfg: Config = serde_json::from_str(r#"{"volume":0.5}"#).unwrap();
        assert_eq!(cfg.volume, 0.5);
        assert!(cfg.favorites.is_empty());
        assert!(cfg.last.is_none());
    }
}
