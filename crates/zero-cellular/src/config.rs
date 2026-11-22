//! User configuration stored in `$HOME/.config/zero-cellular/config.json`
//! per CardputerZero App Development Spec (CP0_dev.md).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub speaker_volume: u8,
    pub mic_gain: u8,
    pub stop_daemon_on_exit: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            speaker_volume: 75,
            mic_gain: 100,
            stop_daemon_on_exit: false,
        }
    }
}

impl AppConfig {
    pub fn path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/pi".into());
        PathBuf::from(home)
            .join(".config")
            .join("zero-cellular")
            .join("config.json")
    }

    pub fn load() -> Self {
        let p = Self::path();
        if let Ok(raw) = std::fs::read_to_string(&p) {
            if let Ok(mut cfg) = serde_json::from_str::<Self>(&raw) {
                cfg.speaker_volume = cfg.speaker_volume.min(100);
                cfg.mic_gain = cfg.mic_gain.clamp(50, 200);
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        let p = Self::path();
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(&p, json);
        }
    }
}
