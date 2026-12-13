mod buffer;
mod cli;
mod font;
mod gbm;
mod hud;
mod metrics;
mod patterns;
mod wayland;

use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::cli::BenchCli;

fn main() -> Result<ExitCode> {
    let cli = BenchCli::parse();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(&cli.log_level));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    if let Err(err) = wayland::run(cli) {
        let clean: String = format!("{err:#}").split_whitespace().collect::<Vec<_>>().join(" ");
        if !clean.is_empty() {
            eprintln!("QWP_BENCH_ERROR: {clean}");
        }
        return Err(err);
    }
    Ok(ExitCode::SUCCESS)
}
