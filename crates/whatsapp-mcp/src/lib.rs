//! Link your own WhatsApp and serve it to AI apps on this computer.
//!
//! One process holds the WhatsApp connection. Later processes relay their stdio to it.

mod capture;
mod cli;
mod client;
mod config;
mod db;
mod instance;
mod lockfile;
mod logging;
mod login;
mod logout;
mod mcp;
mod paths;
mod qr;
mod service;
mod sessions;
mod socket;
mod state;
mod status;
mod store;
mod tools;

use anyhow::Context as _;
use clap::Parser as _;

/// What another command prints when this process already holds the connection.
pub(crate) const BUSY: &str =
    "whatsapp-mcp is running for an AI app or as `serve`; quit it and try again";

/// Runs the CLI and returns the process exit code.
#[must_use]
pub fn run() -> i32 {
    match execute() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("whatsapp-mcp: {error:#}");
            1
        }
    }
}

fn execute() -> anyhow::Result<i32> {
    let cli = cli::Cli::parse();
    let mut paths = paths::Paths::from_env()?;
    let config = config::Config::load(&paths.config())?;
    paths.prepare()?;
    logging::init(&paths)?;
    if matches!(cli.command, Some(cli::Command::Config)) {
        config::show(&paths, &config);
        return Ok(0);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("couldn't start the runtime")?;
    runtime.block_on(dispatch(cli, paths, config))
}

async fn dispatch(
    cli: cli::Cli,
    paths: paths::Paths,
    config: config::Config,
) -> anyhow::Result<i32> {
    match cli.command {
        None => instance::stdio(paths, config).await,
        Some(cli::Command::Serve) => instance::serve(paths, config).await,
        Some(cli::Command::Login {
            pair_code,
            history_days,
        }) => login::run(paths, config, pair_code, history_days).await,
        Some(cli::Command::Logout { yes }) => logout::run(paths, config, yes).await,
        Some(cli::Command::Status) => status::run(&paths, &config).await,
        Some(cli::Command::Config) => Ok(0),
    }
}
