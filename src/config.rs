use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const DEFAULT_PORT: u16 = 29876;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    UltraLowLatency,
    BalancedGaming,
    HighQuality,
    Custom,
}

impl QualityPreset {
    pub const fn label(self) -> &'static str {
        match self {
            Self::UltraLowLatency => "720p 60 FPS (Минимальная задержка)",
            Self::BalancedGaming => "1080p 60 FPS (Игровой баланс)",
            Self::HighQuality => "Нативное 60 FPS (Макс. качество)",
            Self::Custom => "Свои настройки",
        }
    }

    pub const fn to_settings(self, audio_enabled: bool) -> StreamSettings {
        match self {
            Self::UltraLowLatency => StreamSettings {
                max_width: 1280,
                max_height: 720,
                fps: 60,
                bitrate_kbps: 7_000,
                audio_enabled,
                fec_group_size: 5,
            },
            Self::BalancedGaming => StreamSettings {
                max_width: 1920,
                max_height: 1080,
                fps: 60,
                bitrate_kbps: 14_000,
                audio_enabled,
                fec_group_size: 6,
            },
            Self::HighQuality => StreamSettings {
                max_width: 2560,
                max_height: 1440,
                fps: 60,
                bitrate_kbps: 24_000,
                audio_enabled,
                fec_group_size: 6,
            },
            Self::Custom => StreamSettings {
                max_width: 1920,
                max_height: 1080,
                fps: 60,
                bitrate_kbps: 14_000,
                audio_enabled,
                fec_group_size: 6,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSettings {
    pub max_width: u16,
    pub max_height: u16,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub audio_enabled: bool,
    pub fec_group_size: u8,
}

impl Default for StreamSettings {
    fn default() -> Self {
        QualityPreset::BalancedGaming.to_settings(true)
    }
}

impl StreamSettings {
    pub fn sanitized(mut self) -> Self {
        self.max_width = self.max_width.clamp(320, 3840) & !1;
        self.max_height = self.max_height.clamp(240, 2160) & !1;
        self.fps = self.fps.clamp(15, 144);
        self.bitrate_kbps = self.bitrate_kbps.clamp(1000, 60_000);
        self.fec_group_size = self.fec_group_size.clamp(2, 16);
        self
    }
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub bind_ip: String,
    pub port: u16,
    pub password: String,
    pub monitor_index: usize,
    pub use_mock_capture: bool,
    pub settings: StreamSettings,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            bind_ip: "0.0.0.0".to_string(),
            port: DEFAULT_PORT,
            password: generate_password(10),
            monitor_index: 0,
            use_mock_capture: false,
            settings: StreamSettings::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub remote_addr: String,
    pub password: String,
    pub settings: StreamSettings,
    pub audio_playback: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            remote_addr: format!("127.0.0.1:{DEFAULT_PORT}"),
            password: String::new(),
            settings: StreamSettings::default(),
            audio_playback: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecentHost {
    pub addr: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppStatePersist {
    pub recent_hosts: Vec<RecentHost>,
    pub last_host_port: Option<u16>,
}

pub fn generate_password(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut bytes = vec![0u8; len];
    let _ = crate::crypto::fill_random(&mut bytes);
    bytes
        .into_iter()
        .map(|b| ALPHABET[(b as usize) % ALPHABET.len()] as char)
        .collect()
}

fn config_file_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));

    base.map(|dir| dir.join("distancegaming").join("state.json"))
}

pub fn load_persisted_state() -> AppStatePersist {
    let Some(path) = config_file_path() else {
        return AppStatePersist::default();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return AppStatePersist::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_persisted_state(state: &AppStatePersist) {
    let Some(path) = config_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(state) {
        let _ = std::fs::write(path, json);
    }
}

