use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use quic_waypipe_core::config::default_server_config_dir;
use quic_waypipe_core::error_log::{record_error_log_and_stderr, ErrorLogLevel};
use quic_waypipe_server::cli::ServerCli;
use quic_waypipe_server::server::{resolve_server_opts, run_server};

fn main() -> Result<ExitCode> {
    let cli = ServerCli::parse();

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
        .unwrap_or_else(default_server_config_dir);
    let worker_threads = cli.worker_threads.clamp(1, 16);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()?;

    runtime.block_on(async move {
        let opts = match resolve_server_opts(cli) {
            Ok(opts) => opts,
            Err(err) => {
                record_error_log_and_stderr(
                    &cfg_dir,
                    ErrorLogLevel::Error,
                    "server",
                    "startup",
                    "quic-waypipe-server startup error",
                    &format!("{err:#}"),
                    None,
                    None,
                );
                return Err(err);
            }
        };
        if let Err(err) = run_server(opts).await {
            record_error_log_and_stderr(
                &cfg_dir,
                ErrorLogLevel::Error,
                "server",
                "runtime",
                "quic-waypipe-server fatal error",
                &format!("{err:#}"),
                None,
                None,
            );
            return Err(err);
        }
        Ok(ExitCode::SUCCESS)
    })
}
