//! Logs go to the data directory, and to stderr when stdout is a terminal.
//!
//! Stdout is the MCP stream in stdio mode, so a log line there would break the protocol.

use std::{fs::OpenOptions, io::IsTerminal as _, sync::Mutex};

use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use crate::paths::{self, Paths};

/// Opens the log file and installs the process-wide subscriber.
///
/// During `login`, the terminal shows this crate's own messages and errors. The log file still
/// receives library warnings, so a progress line is not split by them.
pub fn init(paths: &Paths, login: bool) -> anyhow::Result<()> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())?;
    paths::owner_only(&paths.log())?;
    // `try_init` also installs the `log` bridge, which is how whatsapp-rust's records arrive.
    let file_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| default_filter());
    let file_layer = fmt::layer()
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .with_filter(file_filter);
    let stderr = std::io::stdout().is_terminal().then(|| {
        let filter = if login {
            EnvFilter::try_new("whatsapp_mcp=info").unwrap_or_else(|_| default_filter())
        } else {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| default_filter())
        };
        fmt::layer()
            .with_ansi(true)
            .with_writer(std::io::stderr)
            .with_filter(filter)
    });
    tracing_subscriber::registry()
        .with(file_layer)
        .with(stderr)
        .try_init()
        .map_err(|error| anyhow::anyhow!("couldn't start logging: {error}"))?;
    Ok(())
}

fn default_filter() -> EnvFilter {
    EnvFilter::try_new("warn,whatsapp_mcp=info").unwrap_or_else(|_| EnvFilter::new("warn"))
}

/// `WHATSAPP_MCP_DEBUG_SHUTDOWN=1` logs, while stopping, who still holds the client.
pub fn debug_shutdown() -> bool {
    std::env::var_os("WHATSAPP_MCP_DEBUG_SHUTDOWN").is_some_and(|value| value == "1")
}
