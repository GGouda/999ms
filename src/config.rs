use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PresetId {
    WeakWifi,
    CongestedCafe,
    #[default]
    HotelLobby,
    DyingRouter,
    Tunnel3G,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DspSettings {
    pub packet_loss_pct: f32,
    pub burstiness_pct: f32,
    pub jitter_ms: f32,
    pub bitrate_kbps: f32,
    pub buzz_pct: f32,
}

impl Default for DspSettings {
    fn default() -> Self {
        PRESETS[2].settings
    }
}

impl DspSettings {
    pub fn clamped(self) -> Self {
        Self {
            packet_loss_pct: self.packet_loss_pct.clamp(0.0, 65.0),
            burstiness_pct: self.burstiness_pct.clamp(0.0, 100.0),
            jitter_ms: self.jitter_ms.clamp(0.0, 250.0),
            bitrate_kbps: self.bitrate_kbps.clamp(6.0, 32.0),
            buzz_pct: self.buzz_pct.clamp(0.0, 100.0),
        }
    }

    pub fn severity_score(&self) -> f32 {
        let loss = (self.packet_loss_pct / 50.0).clamp(0.0, 1.0);
        let jitter = (self.jitter_ms / 180.0).clamp(0.0, 1.0);
        let crush = ((24.0 - self.bitrate_kbps) / 18.0).clamp(0.0, 1.0);
        let buzz = (self.buzz_pct / 100.0).clamp(0.0, 1.0);
        (loss * 0.45 + jitter * 0.25 + crush * 0.18 + buzz * 0.12).clamp(0.0, 1.0)
    }

    pub fn signal_bars(&self, enabled: bool) -> u8 {
        if !enabled {
            return 4;
        }
        let s = self.severity_score();
        if s < 0.25 {
            3
        } else if s < 0.45 {
            2
        } else if s < 0.85 {
            1
        } else {
            0
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PresetSpec {
    pub id: PresetId,
    pub name: &'static str,
    pub detail: &'static str,
    pub settings: DspSettings,
}

pub const PRESETS: &[PresetSpec] = &[
    PresetSpec {
        id: PresetId::WeakWifi,
        name: "Weak Wi-Fi",
        detail: "Occasional hiccups, wideband voice",
        settings: DspSettings {
            packet_loss_pct: 8.0,
            burstiness_pct: 35.0,
            jitter_ms: 25.0,
            bitrate_kbps: 20.0,
            buzz_pct: 0.0,
        },
    },
    PresetSpec {
        id: PresetId::CongestedCafe,
        name: "Congested Café",
        detail: "Muffled syllables, faint ground-loop hum",
        settings: DspSettings {
            packet_loss_pct: 14.0,
            burstiness_pct: 55.0,
            jitter_ms: 55.0,
            bitrate_kbps: 13.0,
            buzz_pct: 16.0,
        },
    },
    PresetSpec {
        id: PresetId::HotelLobby,
        name: "Hotel Lobby",
        detail: "Choppy VoIP, stretched vowels & cheap-mic buzz",
        settings: DspSettings {
            packet_loss_pct: 22.0,
            burstiness_pct: 65.0,
            jitter_ms: 90.0,
            bitrate_kbps: 9.0,
            buzz_pct: 32.0,
        },
    },
    PresetSpec {
        id: PresetId::DyingRouter,
        name: "Dying Router",
        detail: "Burst dropouts, narrowband crush & preamp hiss",
        settings: DspSettings {
            packet_loss_pct: 32.0,
            burstiness_pct: 82.0,
            jitter_ms: 135.0,
            bitrate_kbps: 7.0,
            buzz_pct: 54.0,
        },
    },
    PresetSpec {
        id: PresetId::Tunnel3G,
        name: "3G Tunnel",
        detail: "Unbearable stutter, crushing drops & raw buzz",
        settings: DspSettings {
            packet_loss_pct: 42.0,
            burstiness_pct: 90.0,
            jitter_ms: 180.0,
            bitrate_kbps: 6.0,
            buzz_pct: 78.0,
        },
    },
];

impl PresetId {
    pub fn spec(self) -> &'static PresetSpec {
        PRESETS
            .iter()
            .find(|p| p.id == self)
            .unwrap_or(&PRESETS[2])
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub monitor_device: Option<String>,
    pub live_monitor: bool,
    pub active_preset: PresetId,
    pub dsp: DspSettings,
}

impl Default for AppConfig {
    fn default() -> Self {
        let default_preset = PresetId::HotelLobby;
        Self {
            input_device: None,
            output_device: None,
            monitor_device: None,
            live_monitor: false,
            active_preset: default_preset,
            dsp: default_preset.spec().settings,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> Option<PathBuf> {
        ProjectDirs::from("io", "999ms", "999ms")
            .map(|dirs| dirs.config_dir().join("config.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut cfg: Self = serde_json::from_str(&raw).unwrap_or_default();
        cfg.dsp = cfg.dsp.clamped();
        cfg
    }

    pub fn save(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}
