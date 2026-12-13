use std::path::PathBuf;

use clap::Parser;

/// CLI arguments for `quic-waypipe-gui`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "quic-waypipe-gui",
    version,
    about = "Launch the graphical remote device, certificate, and `.desktop` application manager"
)]
pub struct GuiCli {
    /// Tracing log level filter (e.g., error, warn, info, debug, trace)
    #[arg(long, default_value = "info")]
    pub log_level: String,

    /// Override local configuration and certificate storage directory
    #[arg(long)]
    pub config_dir: Option<PathBuf>,

    /// Override local `.desktop` applications installation directory
    #[arg(long)]
    pub applications_dir: Option<PathBuf>,

    /// Override path to the `quic-waypipe-client` binary used in `.desktop` launchers and test launches
    #[arg(long)]
    pub client_bin: Option<PathBuf>,

    /// Internal mode used by `quic-waypipe-client` to display a standalone fatal error dialog
    #[arg(long, hide = true)]
    pub show_error_dialog: bool,

    /// Title text displayed in `--show-error-dialog` mode
    #[arg(long, hide = true)]
    pub error_title: Option<String>,

    /// Body message displayed in `--show-error-dialog` mode
    #[arg(long, hide = true)]
    pub error_message: Option<String>,
}
