use std::io::IsTerminal;
use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use quic_waypipe_client::cli::ClientCli;
use quic_waypipe_client::client::{resolve_client_opts, run_client};
use quic_waypipe_client::notify::{should_use_japanese, show_fatal_error_dialog};
use quic_waypipe_core::config::default_config_dir;
use quic_waypipe_core::error_log::{record_error_log_and_stderr, ErrorLogLevel};

fn report_fatal_launch_error(
    cfg_dir: &std::path::Path,
    device: &str,
    app_id: Option<&str>,
    detail: &str,
) {
    let japanese = should_use_japanese(cfg_dir);
    let title = if japanese {
        format!("quic-waypipe 起動エラー ({device})")
    } else {
        format!("quic-waypipe launch error ({device})")
    };
    let clean: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if !clean.is_empty() {
        eprintln!("[QWP_LOG:ERROR][client] {clean}");
    }
    record_error_log_and_stderr(
        cfg_dir,
        ErrorLogLevel::Error,
        "client",
        "launch",
        &title,
        detail,
        Some(device),
        app_id,
    );
    if !std::io::stderr().is_terminal() && !std::io::stdin().is_terminal() {
        show_fatal_error_dialog(cfg_dir, &title, detail, None);
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<ExitCode> {
    let cli = ClientCli::parse();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(&cli.log_level));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(env_filter)
        .with_target(false)
        .init();

    let cfg_dir = cli
        .config_dir
        .clone()
        .unwrap_or_else(default_config_dir);
    let device_label = cli.device.clone();
    let app_id_label = cli.app_id.clone();

    let opts = match resolve_client_opts(cli) {
        Ok(opts) => opts,
        Err(err) => {
            report_fatal_launch_error(
                &cfg_dir,
                &device_label,
                app_id_label.as_deref(),
                &format!("{err:#}"),
            );
            return Ok(ExitCode::FAILURE);
        }
    };

    match run_client(opts).await {
        Ok(code) => Ok(ExitCode::from(u8::try_from(code).unwrap_or(1))),
        Err(err) => {
            report_fatal_launch_error(
                &cfg_dir,
                &device_label,
                app_id_label.as_deref(),
                &format!("{err:#}"),
            );
            Ok(ExitCode::FAILURE)
        }
    }
}
