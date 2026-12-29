//! Configuration. Reads the same `application.yml` layout that Lavalink v4
//! uses. Keys this port does not implement are ignored.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub lavalink: LavalinkConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub port: u16,
    pub address: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: 2333,
            address: "0.0.0.0".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LavalinkConfig {
    pub server: NodeConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NodeConfig {
    pub password: String,
    pub sources: Sources,
    /// Per-filter switches, keyed by the Lavalink filter name. Missing keys are enabled.
    pub filters: HashMap<String, bool>,
    /// Seconds between playerUpdate messages.
    pub player_update_interval: u64,
    /// Path to the yt-dlp binary used for YouTube and SoundCloud.
    pub yt_dlp_path: String,
    /// Path to the ffmpeg binary used to decode audio.
    pub ffmpeg_path: String,
    /// Path to the ffprobe binary used to read direct HTTP audio durations.
    pub ffprobe_path: String,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            password: "youshallnotpass".to_string(),
            sources: Sources::default(),
            filters: HashMap::new(),
            player_update_interval: 5,
            yt_dlp_path: "yt-dlp".to_string(),
            ffmpeg_path: "ffmpeg".to_string(),
            ffprobe_path: "ffprobe".to_string(),
        }
    }
}

impl NodeConfig {
    pub fn filter_enabled(&self, name: &str) -> bool {
        self.filters.get(name).copied().unwrap_or(true)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Sources {
    pub youtube: bool,
    pub soundcloud: bool,
    pub http: bool,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            youtube: true,
            soundcloud: true,
            http: true,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        serde_yaml::from_str(&text).map_err(|e| format!("invalid {}: {e}", path.display()))
    }
}
