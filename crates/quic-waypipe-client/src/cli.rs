use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

use quic_waypipe_core::control::AudioMode;
use quic_waypipe_core::profile::{CongestionAlgorithm, ProfilePreset};

/// CLI arguments for `quic-waypipe-client`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "quic-waypipe-client",
    version,
    about = "Run the QUIC relay client (spawns local `waypipe client` and requests remote app launch)"
)]
pub struct ClientCli {
    /// Tracing log level filter (e.g., error, warn, info, debug, trace)
    #[arg(long, default_value = "info")]
    pub log_level: String,

    /// Paired device ID or name configured in `config.json`
    #[arg(long)]
    pub device: String,

    /// Optional remote `.desktop` application ID used to associate runtime diagnostics with GUI entries
    #[arg(long)]
    pub app_id: Option<String>,

    /// Override local configuration and certificate storage directory (default: ~/.config/quic-waypipe)
    #[arg(long)]
    pub config_dir: Option<PathBuf>,

    /// Override remote `quic-waypipe-server` UDP address from device config
    #[arg(long)]
    pub connect: Option<SocketAddr>,

    /// Path to the `waypipe` binary
    #[arg(long, default_value = "waypipe")]
    pub waypipe_bin: PathBuf,

    /// Directory where temporary client Unix domain sockets are placed
    #[arg(long, default_value = "/tmp")]
    pub socket_dir: PathBuf,

    /// Network profile preset (`lan`, `wan`, `slow`); overrides device setting
    #[arg(long, value_enum)]
    pub profile: Option<ProfilePreset>,

    /// Compression option passed to `waypipe` (e.g., none, zstd=1, lz4, zstd=5); overrides device/profile default
    #[arg(long)]
    pub compress: Option<String>,

    /// Force disabling DMABUF / GPU protocol forwarding (`waypipe --no-gpu`); overrides device setting
    #[arg(long, conflicts_with = "gpu")]
    pub no_gpu: bool,

    /// Force enabling DMABUF / GPU auto-detection even when device setting disables GPU
    #[arg(long, conflicts_with = "no_gpu")]
    pub gpu: bool,

    /// Video codec options passed to `waypipe --video` (e.g., none, h264,hw,bpf=250000); overrides device/profile default
    #[arg(long)]
    pub video: Option<String>,

    /// Worker thread count passed to `waypipe --threads`; overrides device setting
    #[arg(long)]
    pub threads: Option<u32>,

    /// Optional Wayland display name created on the remote server
    #[arg(long)]
    pub display: Option<String>,

    /// Use Phase 1 single-stream transparent bridge instead of Phase 2 multi-stream bridge
    #[arg(long, conflicts_with = "multi_stream")]
    pub single_stream: bool,

    /// Force Phase 2 multi-stream bridge even when device setting enables single-stream
    #[arg(long, conflicts_with = "single_stream")]
    pub multi_stream: bool,

    /// Threshold in KiB above which BufferFill/BufferDiff offload to Lane 2; overrides profile default
    #[arg(long)]
    pub bulk_threshold_kb: Option<usize>,

    /// Audio forwarding mode: `none`, `pulse` (Method A: UDS proxy), or `opus` (Method B: Opus stream); overrides device default
    #[arg(long, value_enum)]
    pub audio: Option<AudioMode>,

    /// Enable microphone input forwarding (Client -> Server) when using `--audio opus`; overrides device default
    #[arg(long, conflicts_with = "no_audio_mic")]
    pub audio_mic: bool,

    /// Disable microphone input forwarding even when device default enables it
    #[arg(long, conflicts_with = "audio_mic")]
    pub no_audio_mic: bool,

    /// Target Opus bitrate in kbps when using `--audio opus`; overrides device/profile default
    #[arg(long)]
    pub audio_bitrate_kbps: Option<u32>,

    /// Enable remote X11 application forwarding via `waypipe --xwls` (`xwayland-satellite`)
    #[arg(long, conflicts_with = "no_xwayland")]
    pub xwayland: bool,

    /// Disable remote X11 application forwarding even when device setting enables it
    #[arg(long, conflicts_with = "xwayland")]
    pub no_xwayland: bool,

    /// Override QUIC congestion control algorithm (`bbr` or `cubic`)
    #[arg(long, value_enum)]
    pub congestion: Option<CongestionAlgorithm>,

    /// Pass `-d` (debug logging) to both local and remote `waypipe` processes
    #[arg(long)]
    pub waypipe_debug: bool,

    /// Force server QUIC transport reconfiguration and terminate other active sessions without prompting
    #[arg(long)]
    pub force_reconfigure: bool,

    /// Remote command to execute under `waypipe server` (after `--`)
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}
