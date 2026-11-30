//! Logs go to the data directory, and to stderr when stdout is a terminal.
//!
//! Stdout is the MCP stream in stdio mode, so a log line there would break the protocol.

use std::{fs::OpenOptions, io::IsTerminal as _, sync::Mutex};

use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use crate::paths::{self, Paths};

/// Opens the log file and installs the process-wide subscriber.
pub fn init(paths: &Paths) -> anyhow::Result<()> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())?;
    paths::owner_only(&paths.log())?;
    // `try_init` also installs the `log` bridge, which is how whatsapp-rust's records arrive.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| default_filter());
    let file_layer = fmt::layer().with_ansi(false).with_writer(Mutex::new(file));
    let stderr = std::io::stdout()
        .is_terminal()
        .then(|| fmt::layer().with_ansi(true).with_writer(std::io::stderr));
    tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr)
        .try_init()
        .map_err(|error| anyhow::anyhow!("couldn't start logging: {error}"))?;
    Ok(())
}

fn default_filter() -> EnvFilter {
    EnvFilter::try_new("warn,whatsapp_mcp=info").unwrap_or_else(|_| EnvFilter::new("warn"))
}
