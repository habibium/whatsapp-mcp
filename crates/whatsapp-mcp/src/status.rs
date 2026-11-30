//! `whatsapp-mcp status`. Works while another process holds the connection.

use crate::{
    client::UNLINKED_MESSAGE,
    config::{self, Config},
    db::{self, Registration},
    history, lockfile,
    paths::Paths,
    state::{self, Snapshot},
};

/// Prints the link, the data directory, and the settings in force.
pub async fn run(paths: &Paths, config: &Config) -> anyhow::Result<i32> {
    let held = lockfile::try_acquire(&paths.lock())?;
    let holder_running = held.is_none();
    drop(held);
    let registration = if paths.database().exists() {
        let database = db::open(paths).await?;
        db::registration(&database).await?
    } else {
        Registration {
            linked: false,
            number: None,
        }
    };
    // A free lock means the writer of connection.json has exited, so that file is stale.
    let snapshot = if holder_running {
        state::read(paths)
    } else {
        None
    };
    let connected = registration.linked && snapshot.as_ref().is_some_and(|snap| snap.connected);
    let message = message(
        registration.linked,
        connected,
        holder_running,
        snapshot.as_ref(),
    );
    let number = registration
        .number
        .or_else(|| snapshot.and_then(|snap| snap.number));
    println!("Data directory: {}", paths.root().display());
    println!("Linked: {}", yes_no(registration.linked));
    println!("Connected: {}", yes_no(connected));
    println!("Number: {}", number.as_deref().unwrap_or("none"));
    println!("History kept: {}", history::KEPT);
    config::print_settings(config);
    println!("{message}");
    Ok(0)
}

fn message(
    linked: bool,
    connected: bool,
    holder_running: bool,
    snapshot: Option<&Snapshot>,
) -> String {
    if !linked {
        return UNLINKED_MESSAGE.to_owned();
    }
    if holder_running {
        if let Some(detail) = snapshot
            .map(|snap| snap.detail.as_str())
            .filter(|detail| !detail.is_empty())
        {
            return detail.to_owned();
        }
        if connected {
            return "WhatsApp is connected.".to_owned();
        }
        return "Connecting to WhatsApp.".to_owned();
    }
    "Not connected.".to_owned()
}

const fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}
