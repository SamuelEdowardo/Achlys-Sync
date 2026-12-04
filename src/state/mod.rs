pub mod session;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("ADB binary not found in resources/adb/ or PATH")]
    AdbMissing,

    #[error("ADB command failed: {0}")]
    AdbFailed(String),

    #[error("No authorized Android device detected")]
    DeviceNotFound,

    #[error("Android device requires USB debugging authorization")]
    DeviceUnauthorized,

    #[error("Invalid input: {0}")]
    InvalidInput(String),

    #[error("scrcpy-server binary not found at resources/scrcpy-server")]
    ServerMissing,

    #[error("Failed to start scrcpy-server: {0}")]
    ServerStartFailed(String),

    #[error("Stream connection error: {0}")]
    StreamError(String),

    #[error("Video decoder error: {0}")]
    DecoderError(String),

    #[error("Audio unavailable: {0}")]
    AudioError(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type AppResult<T> = Result<T, AppError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolutionPreset {
    Native,
    Max1080p,
    Max720p,
}

impl ResolutionPreset {
    pub fn max_size(self) -> u16 {
        match self {
            Self::Native => 0,
            Self::Max1080p => 1920,
            Self::Max720p => 1280,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Max1080p => "1080p max",
            Self::Max720p => "720p max",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BitrateMode {
    Automatic,
    ManualMbps(u32),
}

impl BitrateMode {
    pub fn bits_per_sec(self) -> u32 {
        match self {
            Self::Automatic => 8_000_000,
            Self::ManualMbps(mbps) => mbps.clamp(2, 50) * 1_000_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionPreference {
    Any,
    UsbOnly,
    WifiOnly,
}

impl ConnectionPreference {
    pub fn label(self) -> &'static str {
        match self {
            Self::Any => "Hybrid (USB + Wi-Fi)",
            Self::UsbOnly => "USB only",
            Self::WifiOnly => "Wi-Fi only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HwDecodeMode {
    Automatic,
    SoftwareOnly,
}

impl HwDecodeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic",
            Self::SoftwareOnly => "Software",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    Dark,
    Light,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MirrorSettings {
    pub config_version: u32,
    pub resolution: ResolutionPreset,
    pub fps: u32,
    pub bitrate: BitrateMode,
    pub audio_enabled: bool,
    pub audio_dup: bool,
    pub audio_volume: f32,
    pub audio_muted: bool,
    pub connection_preference: ConnectionPreference,
    pub hybrid_failover: bool,
    pub hw_decode: HwDecodeMode,
    pub start_on_connect: bool,
    pub theme: ThemeMode,
}

impl Default for MirrorSettings {
    fn default() -> Self {
        Self {
            config_version: 1,
            resolution: ResolutionPreset::Native,
            fps: 60,
            bitrate: BitrateMode::Automatic,
            audio_enabled: true,
            audio_dup: false,
            audio_volume: 1.0,
            audio_muted: false,
            connection_preference: ConnectionPreference::Any,
            hybrid_failover: true,
            hw_decode: HwDecodeMode::Automatic,
            start_on_connect: false,
            theme: ThemeMode::Dark,
        }
    }
}

impl MirrorSettings {
    pub fn validate(&mut self) -> AppResult<()> {
        if !(1..=240).contains(&self.fps) {
            return Err(AppError::InvalidInput(
                "Target FPS must be between 1 and 240".into(),
            ));
        }
        if let BitrateMode::ManualMbps(mbps) = self.bitrate {
            if !(2..=50).contains(&mbps) {
                return Err(AppError::InvalidInput(
                    "Manual bitrate must be between 2 and 50 Mbps".into(),
                ));
            }
        }
        self.audio_volume = self.audio_volume.clamp(0.0, 1.0);
        Ok(())
    }

    pub fn config_file_path() -> Option<PathBuf> {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|dir| dir.join("AchlysSync").join("settings.json"))
    }

    /// Loads non-sensitive user preferences from disk. Pairing credentials are never stored.
    pub fn load() -> Self {
        let Some(path) = Self::config_file_path() else {
            return Self::default();
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => {
                // Migrate legacy config path if present.
                let legacy = std::env::var_os("APPDATA")
                    .map(PathBuf::from)
                    .map(|d| d.join("RustMirrorLite").join("settings.json"));
                match legacy.and_then(|p| std::fs::read_to_string(p).ok()) {
                    Some(s) => s,
                    None => return Self::default(),
                }
            }
        };
        let mut settings: Self = serde_json::from_str(&raw).unwrap_or_default();
        if settings.config_version == 0 {
            // Earlier v0.1 build defaulted audio_enabled=false; enable audio by default on upgrade.
            settings.audio_enabled = true;
            settings.audio_muted = false;
            if settings.audio_volume <= 0.0 {
                settings.audio_volume = 1.0;
            }
            settings.config_version = 1;
            settings.save();
        }
        if settings.validate().is_err() {
            settings = Self::default();
        }
        settings
    }

    pub fn save(&self) {
        let Some(path) = Self::config_file_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}
