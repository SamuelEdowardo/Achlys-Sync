pub mod backend;
pub mod metrics;
pub mod session;

pub use backend::{
    DeviceBackend, InputEvent, NavAction, SessionError, SessionMetrics, SessionPhase,
    SessionSnapshot, SessionStartRequest, TouchPhase, TransportKind,
};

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
            Self::Any => "Tri-Link (USB + Wi-Fi + BT)",
            Self::UsbOnly => "USB only",
            Self::WifiOnly => "Wireless (Wi-Fi / BT)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    Eco30,
    Balanced60,
    Sharp60,
    Pro120,
    Custom,
}

impl QualityPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Eco30 => "Eco 30 FPS",
            Self::Balanced60 => "Balanced 60",
            Self::Sharp60 => "Sharp 60",
            Self::Pro120 => "Pro 120 FPS",
            Self::Custom => "Custom",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::Eco30 => "720p / 30 FPS / 4 Mbps (Hemat baterai & CPU)",
            Self::Balanced60 => "1080p / 60 FPS / 8 Mbps (Rekomendasi stream)",
            Self::Sharp60 => "Native / 60 FPS / 16 Mbps (Tajam maksimal)",
            Self::Pro120 => "1080p / 120 FPS / 14 Mbps (Panel 120Hz+)",
            Self::Custom => "Konfigurasi manual",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodecMode {
    H264,
    H265,
}

impl VideoCodecMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264 (AVC)",
            Self::H265 => "H.265 (HEVC)",
        }
    }

    pub fn is_hevc(self) -> bool {
        matches!(self, Self::H265)
    }

    pub fn scrcpy_arg_value(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureOrientationMode {
    Unlocked,
    LockCurrent,
    LockLandscape,
    LockPortrait,
}

impl CaptureOrientationMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unlocked => "Auto (Follow Phone)",
            Self::LockCurrent => "Lock Current (@)",
            Self::LockLandscape => "Lock Landscape (@90)",
            Self::LockPortrait => "Lock Portrait (@0)",
        }
    }

    pub fn scrcpy_arg(self) -> Option<&'static str> {
        match self {
            Self::Unlocked => None,
            Self::LockCurrent => Some("@"),
            Self::LockLandscape => Some("@90"),
            Self::LockPortrait => Some("@0"),
        }
    }
}

/// Saved iOS system audio routing preference.
/// `PcOnly` lowers the iPhone speaker to 0 via HID Volume Down (`0x0C/0xEA`, 16 steps) because
/// CoreDevice `audioSystemOutput` is pre-volume on iOS 27.2; Stop/mode-switch restores ~50% via
/// 8 Volume Up steps since iOS does not expose the exact pre-session volume level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum IosAudioRouting {
    #[default]
    PcOnly,
    PcAndPhone,
    PhoneOnly,
}

impl IosAudioRouting {
    pub fn label(self) -> &'static str {
        match self {
            Self::PcOnly => "Suara di PC saja",
            Self::PcAndPhone => "Suara di PC dan iPhone",
            Self::PhoneOnly => "Suara di iPhone saja",
        }
    }

    pub fn plays_on_pc(self) -> bool {
        !matches!(self, Self::PhoneOnly)
    }

    pub fn mutes_phone_speaker(self) -> bool {
        matches!(self, Self::PcOnly)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioBufferMode {
    Auto,
    LowLatency,
    Stable,
}

impl AudioBufferMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Balanced (Default)",
            Self::LowLatency => "Low Latency (~10 ms)",
            Self::Stable => "High Stability (Wi-Fi)",
        }
    }

    pub fn ring_buffer_ms(self) -> usize {
        match self {
            Self::LowLatency => 80,
            Self::Auto => 180,
            Self::Stable => 280,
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
    pub quality_preset: QualityPreset,
    pub resolution: ResolutionPreset,
    pub fps: u32,
    pub bitrate: BitrateMode,
    pub video_codec: VideoCodecMode,
    pub capture_orientation: CaptureOrientationMode,
    pub audio_enabled: bool,
    pub audio_dup: bool,
    pub audio_volume: f32,
    pub audio_muted: bool,
    pub audio_output_device: Option<String>,
    pub audio_buffer_mode: AudioBufferMode,
    pub ios_audio_routing: IosAudioRouting,
    pub connection_preference: ConnectionPreference,
    pub transport_priority: crate::adb::PreferredTransport,
    pub multi_link_offload: bool,
    pub hybrid_failover: bool,
    pub hw_decode: HwDecodeMode,
    pub start_on_connect: bool,
    pub show_touches: bool,
    pub always_on_top: bool,
    pub stop_adb_on_exit: bool,
    pub theme: ThemeMode,
}

impl Default for MirrorSettings {
    fn default() -> Self {
        Self {
            config_version: 3,
            quality_preset: QualityPreset::Custom,
            resolution: ResolutionPreset::Native,
            fps: 60,
            bitrate: BitrateMode::Automatic,
            video_codec: VideoCodecMode::H264,
            capture_orientation: CaptureOrientationMode::Unlocked,
            audio_enabled: true,
            audio_dup: false,
            audio_volume: 1.0,
            audio_muted: false,
            audio_output_device: None,
            audio_buffer_mode: AudioBufferMode::Auto,
            ios_audio_routing: IosAudioRouting::default(),
            connection_preference: ConnectionPreference::Any,
            transport_priority: crate::adb::PreferredTransport::AutoFastestFirst,
            multi_link_offload: true,
            hybrid_failover: true,
            hw_decode: HwDecodeMode::Automatic,
            start_on_connect: false,
            show_touches: false,
            always_on_top: false,
            stop_adb_on_exit: false,
            theme: ThemeMode::Dark,
        }
    }
}

impl MirrorSettings {
    pub fn apply_preset(&mut self, preset: QualityPreset) {
        self.quality_preset = preset;
        match preset {
            QualityPreset::Eco30 => {
                self.resolution = ResolutionPreset::Max720p;
                self.fps = 30;
                self.bitrate = BitrateMode::ManualMbps(4);
            }
            QualityPreset::Balanced60 => {
                self.resolution = ResolutionPreset::Max1080p;
                self.fps = 60;
                self.bitrate = BitrateMode::ManualMbps(8);
            }
            QualityPreset::Sharp60 => {
                self.resolution = ResolutionPreset::Native;
                self.fps = 60;
                self.bitrate = BitrateMode::ManualMbps(16);
            }
            QualityPreset::Pro120 => {
                self.resolution = ResolutionPreset::Max1080p;
                self.fps = 120;
                self.bitrate = BitrateMode::ManualMbps(14);
            }
            QualityPreset::Custom => {}
        }
    }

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
        }
        if settings.config_version < 2 {
            settings.multi_link_offload = true;
            settings.transport_priority = crate::adb::PreferredTransport::AutoFastestFirst;
        }
        if settings.config_version < 3 {
            settings.config_version = 3;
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

#[cfg(test)]
mod ios_routing_tests {
    use super::*;

    #[test]
    fn ios_audio_routing_defaults_persists_and_maps_flags() {
        let def: MirrorSettings = serde_json::from_str("{}").expect("backwards compatible");
        assert_eq!(def.ios_audio_routing, IosAudioRouting::PcOnly);
        assert!(def.ios_audio_routing.plays_on_pc());
        assert!(def.ios_audio_routing.mutes_phone_speaker());

        assert!(IosAudioRouting::PcAndPhone.plays_on_pc());
        assert!(!IosAudioRouting::PcAndPhone.mutes_phone_speaker());

        let s = MirrorSettings {
            ios_audio_routing: IosAudioRouting::PhoneOnly,
            ..Default::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: MirrorSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.ios_audio_routing, IosAudioRouting::PhoneOnly);
        assert!(!back.ios_audio_routing.plays_on_pc());
        assert!(!back.ios_audio_routing.mutes_phone_speaker());
    }
}
