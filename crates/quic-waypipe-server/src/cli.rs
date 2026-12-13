use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

/// CLI arguments for `quic-waypipe-server`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "quic-waypipe-server",
    version,
    about = "Run the QUIC relay server (spawns `waypipe server` per client session)"
)]
pub struct ServerCli {
    /// Tracing log level filter (e.g., error, warn, info, debug, trace)
    #[arg(long, default_value = "info")]
    pub log_level: String,

    /// Override configuration/certificate directory (default: $QWP_REMOTE_CONFIG_DIR or ~/.config/quic-waypipe)
    #[arg(long)]
    pub config_dir: Option<PathBuf>,

    /// UDP socket address to listen on
    #[arg(long, default_value = "0.0.0.0:4433")]
    pub listen: SocketAddr,

    /// Path to the `waypipe` binary
    #[arg(long, default_value = "waypipe")]
    pub waypipe_bin: PathBuf,

    /// Directory where temporary server Unix domain sockets are placed
    #[arg(long, default_value = "/tmp")]
    pub socket_dir: PathBuf,

    /// Number of Tokio async worker threads (1-16)
    #[arg(long, default_value_t = 2)]
    pub worker_threads: usize,
}
