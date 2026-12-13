use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::constants::{
    AUDIO_STREAM_PRIORITY, DEFAULT_AUDIO_BITRATE_KBPS, DEFAULT_BULK_THRESHOLD_KB,
    DEFAULT_LANE_PRIORITIES, DEFAULT_RECEIVE_WINDOW_BYTES, DEFAULT_SEND_WINDOW_BYTES,
};
use crate::control::{AudioMode, RuntimeParams};

/// Client-selectable network profile presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfilePreset {
    /// High-speed, low-latency local or VM-to-host network.
    Lan,
    /// Typical broadband / Wi-Fi WAN link.
    Wan,
    /// Bandwidth-constrained, high-RTT, or lossy mobile/VPN link.
    Slow,
}

/// Congestion control algorithm used by `quinn::TransportConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CongestionAlgorithm {
    Cubic,
    Bbr,
}

/// Startup QUIC transport identity negotiated between client and server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportProfileSpec {
    pub profile: ProfilePreset,
    pub congestion: CongestionAlgorithm,
}

impl Default for TransportProfileSpec {
    fn default() -> Self {
        Self {
            profile: ProfilePreset::Wan,
            congestion: CongestionAlgorithm::Bbr,
        }
    }
}

impl TransportProfileSpec {
    /// Derive the startup transport spec from client CLI/device options (`profile=None` -> `Wan`).
    pub fn from_startup_opts(
        profile: Option<ProfilePreset>,
        congestion: Option<CongestionAlgorithm>,
    ) -> Self {
        let preset = profile.unwrap_or(ProfilePreset::Wan);
        let cc = congestion.unwrap_or_else(|| NetworkProfile::from_preset(preset).quic.congestion);
        Self {
            profile: preset,
            congestion: cc,
        }
    }

    /// Build concrete `QuicSettings` for this startup transport specification.
    pub fn to_quic_settings(self) -> QuicSettings {
        let mut quic = NetworkProfile::from_preset(self.profile).quic;
        quic.congestion = self.congestion;
        quic
    }
}

/// QUIC transport configuration values derived from a network profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuicSettings {
    pub congestion: CongestionAlgorithm,
    pub initial_window_bytes: u64,
    pub initial_rtt_ms: u64,
    pub stream_receive_window_bytes: u32,
    pub receive_window_bytes: u64,
    pub send_window_bytes: u64,
    pub initial_mtu: u16,
    pub mtu_upper_bound: u16,
    pub ack_eliciting_threshold: Option<u32>,
    pub max_ack_delay_ms: Option<u64>,
    pub keep_alive_ms: u64,
    pub max_idle_timeout_ms: u64,
    pub enable_gso: bool,
}

/// `waypipe` process flags derived from a network profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaypipeSettings {
    pub compress: String,
    pub video: Option<String>,
    pub no_gpu: bool,
    pub threads: Option<u32>,
}

/// Phase 2 multi-stream scheduler settings derived from a network profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeSettings {
    pub single_stream: bool,
    pub bulk_threshold_kb: usize,
    pub lane_priorities: [i32; 4],
}

/// Audio forwarding and Opus codec settings derived from a network profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSettings {
    pub mode: AudioMode,
    pub mic: bool,
    pub bitrate_kbps: u32,
    pub fec_loss_perc: i32,
    pub dtx: bool,
    pub priority: i32,
}

/// Complete multi-layer profile covering QUIC, `waypipe`, multi-stream bridge, and audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkProfile {
    pub preset: ProfilePreset,
    pub quic: QuicSettings,
    pub waypipe: WaypipeSettings,
    pub bridge: BridgeSettings,
    pub audio: AudioSettings,
}

/// Explicit CLI overrides layered on top of a resolved profile.
#[derive(Debug, Clone, Default)]
pub struct ProfileOverrides {
    pub congestion: Option<CongestionAlgorithm>,
    pub compress: Option<String>,
    pub video: Option<String>,
    pub no_gpu: bool,
    pub threads: Option<u32>,
    pub single_stream: bool,
    pub bulk_threshold_kb: Option<usize>,
    pub audio: AudioMode,
    pub audio_mic: bool,
    pub audio_bitrate_kbps: Option<u32>,
}

impl NetworkProfile {
    /// Construct a concrete built-in preset.
    pub fn from_preset(preset: ProfilePreset) -> Self {
        match preset {
            ProfilePreset::Lan => Self {
                preset: ProfilePreset::Lan,
                quic: QuicSettings {
                    congestion: CongestionAlgorithm::Bbr,
                    initial_window_bytes: 256 * 1024,
                    initial_rtt_ms: 2,
                    stream_receive_window_bytes: 4 * 1024 * 1024,
                    receive_window_bytes: DEFAULT_RECEIVE_WINDOW_BYTES,
                    send_window_bytes: 4 * 1024 * 1024,
                    initial_mtu: 1452,
                    mtu_upper_bound: 1452,
                    ack_eliciting_threshold: Some(2),
                    max_ack_delay_ms: Some(1),
                    keep_alive_ms: 15_000,
                    max_idle_timeout_ms: 60_000,
                    enable_gso: true,
                },
                waypipe: WaypipeSettings {
                    compress: "lz4".to_string(),
                    video: Some("h264,hw,bpf=400000".to_string()),
                    no_gpu: false,
                    threads: None,
                },
                bridge: BridgeSettings {
                    single_stream: false,
                    bulk_threshold_kb: 512,
                    lane_priorities: DEFAULT_LANE_PRIORITIES,
                },
                audio: AudioSettings {
                    mode: AudioMode::None,
                    mic: false,
                    bitrate_kbps: 128,
                    fec_loss_perc: 0,
                    dtx: false,
                    priority: AUDIO_STREAM_PRIORITY,
                },
            },
            ProfilePreset::Wan => Self {
                preset: ProfilePreset::Wan,
                quic: QuicSettings {
                    congestion: CongestionAlgorithm::Bbr,
                    initial_window_bytes: 48 * 1024,
                    initial_rtt_ms: 50,
                    // Keep per-stream RWND <= 1/3 of connection RWND so a single heavy stream
                    // cannot exhaust connection-level flow control for input/control/audio.
                    stream_receive_window_bytes: 4 * 1024 * 1024,
                    receive_window_bytes: DEFAULT_RECEIVE_WINDOW_BYTES,
                    send_window_bytes: DEFAULT_SEND_WINDOW_BYTES,
                    initial_mtu: 1200,
                    mtu_upper_bound: 1452,
                    ack_eliciting_threshold: Some(1),
                    max_ack_delay_ms: Some(3),
                    keep_alive_ms: 10_000,
                    max_idle_timeout_ms: 60_000,
                    enable_gso: true,
                },
                waypipe: WaypipeSettings {
                    compress: "lz4".to_string(),
                    video: Some("h264,hw,bpf=250000".to_string()),
                    no_gpu: false,
                    threads: Some(3),
                },
                bridge: BridgeSettings {
                    single_stream: false,
                    bulk_threshold_kb: DEFAULT_BULK_THRESHOLD_KB,
                    lane_priorities: DEFAULT_LANE_PRIORITIES,
                },
                audio: AudioSettings {
                    mode: AudioMode::None,
                    mic: false,
                    bitrate_kbps: DEFAULT_AUDIO_BITRATE_KBPS,
                    fec_loss_perc: 2,
                    dtx: false,
                    priority: AUDIO_STREAM_PRIORITY,
                },
            },
            ProfilePreset::Slow => Self {
                preset: ProfilePreset::Slow,
                quic: QuicSettings {
                    congestion: CongestionAlgorithm::Bbr,
                    initial_window_bytes: 16 * 1024,
                    initial_rtt_ms: 150,
                    stream_receive_window_bytes: 512 * 1024,
                    receive_window_bytes: 2 * 1024 * 1024,
                    send_window_bytes: 512 * 1024,
                    initial_mtu: 1200,
                    mtu_upper_bound: 1380,
                    ack_eliciting_threshold: Some(1),
                    max_ack_delay_ms: Some(10),
                    keep_alive_ms: 15_000,
                    max_idle_timeout_ms: 90_000,
                    enable_gso: true,
                },
                waypipe: WaypipeSettings {
                    compress: "zstd=3".to_string(),
                    video: Some("h264,sw,bpf=100000".to_string()),
                    no_gpu: false,
                    threads: Some(3),
                },
                bridge: BridgeSettings {
                    single_stream: false,
                    bulk_threshold_kb: 48,
                    // On constrained links prioritize compressed video (60) over raw SHM buffer fills (35).
                    lane_priorities: [100, 35, 5, 60],
                },
                audio: AudioSettings {
                    mode: AudioMode::None,
                    mic: false,
                    bitrate_kbps: 36,
                    fec_loss_perc: 15,
                    dtx: true,
                    priority: 95,
                },
            },
        }
    }

    /// Backward-compatible baseline used when `--profile` is omitted on CLI.
    pub fn legacy_default() -> Self {
        let mut p = Self::from_preset(ProfilePreset::Wan);
        p.waypipe.video = None;
        p.audio.fec_loss_perc = 0;
        p.audio.dtx = false;
        p
    }

    /// Resolve a concrete profile from requested preset (or legacy default) and explicit CLI overrides.
    pub fn resolve(requested: Option<ProfilePreset>, overrides: &ProfileOverrides) -> Self {
        let mut profile = match requested {
            None => Self::legacy_default(),
            Some(concrete) => Self::from_preset(concrete),
        };

        if let Some(cc) = overrides.congestion {
            profile.quic.congestion = cc;
        }
        if let Some(ref compress) = overrides.compress {
            profile.waypipe.compress = compress.clone();
        }
        if let Some(ref video) = overrides.video {
            let trimmed = video.trim();
            profile.waypipe.video = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if overrides.no_gpu {
            profile.waypipe.no_gpu = true;
        }
        if overrides.threads.is_some() {
            profile.waypipe.threads = overrides.threads;
        }
        if overrides.single_stream {
            profile.bridge.single_stream = true;
        }
        if let Some(kb) = overrides.bulk_threshold_kb {
            profile.bridge.bulk_threshold_kb = kb;
        }
        profile.audio.mode = overrides.audio;
        profile.audio.mic = overrides.audio_mic;
        if let Some(kbps) = overrides.audio_bitrate_kbps {
            profile.audio.bitrate_kbps = kbps;
        }

        profile
    }

    /// Extract the hot-swappable runtime parameter subset for live sync and adaptation.
    pub fn to_runtime_params(&self) -> RuntimeParams {
        RuntimeParams {
            bulk_threshold_kb: self.bridge.bulk_threshold_kb,
            lane_priorities: self.bridge.lane_priorities,
            send_window_bytes: self.quic.send_window_bytes,
            receive_window_bytes: self.quic.receive_window_bytes,
            audio_bitrate_kbps: self.audio.bitrate_kbps,
            audio_fec_loss_perc: self.audio.fec_loss_perc,
            audio_dtx: self.audio.dtx,
            audio_priority: self.audio.priority,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preset_differentiation_and_overrides() {
        let lan = NetworkProfile::from_preset(ProfilePreset::Lan);
        let wan = NetworkProfile::from_preset(ProfilePreset::Wan);
        let slow = NetworkProfile::from_preset(ProfilePreset::Slow);

        assert_eq!(lan.quic.congestion, CongestionAlgorithm::Bbr);
        assert_eq!(wan.quic.congestion, CongestionAlgorithm::Bbr);
        assert_eq!(slow.quic.congestion, CongestionAlgorithm::Bbr);
        assert_eq!(lan.quic.send_window_bytes, 4 * 1024 * 1024);
        assert_eq!(wan.quic.send_window_bytes, 2 * 1024 * 1024);
        assert_eq!(slow.quic.send_window_bytes, 512 * 1024);
        assert_eq!(lan.quic.max_ack_delay_ms, Some(1));
        assert_eq!(wan.quic.max_ack_delay_ms, Some(3));
        assert_eq!(slow.quic.max_ack_delay_ms, Some(10));
        assert_eq!(lan.quic.ack_eliciting_threshold, Some(2));
        assert_eq!(wan.quic.ack_eliciting_threshold, Some(1));
        assert_eq!(slow.quic.ack_eliciting_threshold, Some(1));
        assert_eq!(lan.quic.initial_mtu, 1452);
        assert!(wan.quic.send_window_bytes > slow.quic.send_window_bytes);
        assert!(lan.bridge.bulk_threshold_kb > wan.bridge.bulk_threshold_kb);
        assert!(wan.bridge.bulk_threshold_kb > slow.bridge.bulk_threshold_kb);
        assert_eq!(lan.waypipe.compress, "lz4");
        assert_eq!(lan.waypipe.video.as_deref(), Some("h264,hw,bpf=400000"));
        assert_eq!(lan.waypipe.threads, None);
        assert_eq!(wan.waypipe.compress, "lz4");
        assert_eq!(wan.waypipe.video.as_deref(), Some("h264,hw,bpf=250000"));
        assert_eq!(wan.waypipe.threads, Some(3));
        assert_eq!(slow.waypipe.compress, "zstd=3");
        assert_eq!(slow.waypipe.video.as_deref(), Some("h264,sw,bpf=100000"));
        assert_eq!(slow.waypipe.threads, Some(3));
        assert!(slow.audio.dtx);

        // Legacy omitted `--profile` keeps video=None unless explicitly overridden.
        let legacy = NetworkProfile::resolve(None, &ProfileOverrides::default());
        assert_eq!(legacy.waypipe.video, None);
        assert_eq!(legacy.waypipe.compress, "lz4");
        assert_eq!(legacy.waypipe.threads, Some(3));
        assert_eq!(legacy.bridge.bulk_threshold_kb, 256);
        assert_eq!(legacy.audio.bitrate_kbps, 96);

        // Explicit CLI flags override preset profile values.
        let overrides = ProfileOverrides {
            congestion: Some(CongestionAlgorithm::Cubic),
            compress: Some("none".to_string()),
            video: Some("av1".to_string()),
            bulk_threshold_kb: Some(128),
            audio: AudioMode::Opus,
            audio_bitrate_kbps: Some(64),
            threads: Some(4),
            ..Default::default()
        };
        let resolved = NetworkProfile::resolve(Some(ProfilePreset::Slow), &overrides);
        assert_eq!(resolved.preset, ProfilePreset::Slow);
        assert_eq!(resolved.quic.congestion, CongestionAlgorithm::Cubic);
        assert_eq!(resolved.waypipe.compress, "none");
        assert_eq!(resolved.waypipe.video.as_deref(), Some("av1"));
        assert_eq!(resolved.waypipe.threads, Some(4));
        assert_eq!(resolved.bridge.bulk_threshold_kb, 128);
        assert_eq!(resolved.audio.bitrate_kbps, 64);
        assert!(resolved.audio.dtx);

        // Overriding with `--video none` disables video encoding (normalized to None).
        let wan_no_video = NetworkProfile::resolve(
            Some(ProfilePreset::Wan),
            &ProfileOverrides {
                video: Some("none".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(wan_no_video.waypipe.video, None);
    }

    #[test]
    fn test_transport_profile_spec_defaults_and_overrides() {
        let def = TransportProfileSpec::default();
        assert_eq!(def.profile, ProfilePreset::Wan);
        assert_eq!(def.congestion, CongestionAlgorithm::Bbr);

        let omitted = TransportProfileSpec::from_startup_opts(None, None);
        assert_eq!(omitted, def);

        let lan_cubic = TransportProfileSpec::from_startup_opts(
            Some(ProfilePreset::Lan),
            Some(CongestionAlgorithm::Cubic),
        );
        let quic = lan_cubic.to_quic_settings();
        let lan_base = NetworkProfile::from_preset(ProfilePreset::Lan).quic;
        assert_eq!(quic.congestion, CongestionAlgorithm::Cubic);
        assert_eq!(quic.initial_window_bytes, lan_base.initial_window_bytes);
        assert_eq!(quic.initial_mtu, lan_base.initial_mtu);
        assert_eq!(quic.max_ack_delay_ms, lan_base.max_ack_delay_ms);
    }
}
