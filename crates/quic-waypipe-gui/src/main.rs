use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use quic_waypipe_gui::cli::GuiCli;
use quic_waypipe_gui::ui;

fn main() -> Result<ExitCode> {
    let cli = GuiCli::parse();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(&cli.log_level));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(env_filter)
        .with_target(false)
        .init();

    if cli.show_error_dialog {
        let code = ui::run_error_dialog_mode(cli.config_dir, cli.error_title, cli.error_message)?;
        return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)));
    }

    let code = ui::run_gui(cli.config_dir, cli.applications_dir, cli.client_bin)?;
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}
