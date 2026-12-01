#![recursion_limit = "256"]
//! Link your own WhatsApp and serve it to AI apps on this computer.
//!
//! One process holds the WhatsApp connection. Later processes relay their stdio to it.

mod act;
mod audio;
mod capture;
mod cli;
mod client;
mod config;
mod confirm;
mod db;
mod fetch;
mod gate;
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
mod wa;

#[cfg(unix)]
#[doc(hidden)]
pub use paths::socket_path;

#[cfg(test)]
mod confirm_tests;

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
    let mut config = config::Config::load(&paths.config())?;
    if let Some(mode) = cli.send {
        config.send = mode.mode();
    }
    // The older flag still means allow, including when `--send` is also set.
    if cli.allow_send {
        config.send = config::SendMode::Allow;
    }
    if cli.allow_destructive {
        config.destructive = true;
    }
    let overridden = cli.send.is_some() || cli.allow_send || cli.allow_destructive;
    paths.prepare()?;
    let login = matches!(cli.command, Some(cli::Command::Login { .. }));
    logging::init(&paths, login)?;
    if matches!(cli.command, Some(cli::Command::Config)) {
        config::show(&paths, &config);
        return Ok(0);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("couldn't start the runtime")?;
    runtime.block_on(dispatch(cli, paths, config, overridden))
}

async fn dispatch(
    cli: cli::Cli,
    paths: paths::Paths,
    config: config::Config,
    overridden: bool,
) -> anyhow::Result<i32> {
    match cli.command {
        None => instance::stdio(paths, config, overridden).await,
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
