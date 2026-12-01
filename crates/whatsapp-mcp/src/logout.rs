//! Unlink the device, when WhatsApp can be reached, and delete the local database.

use std::{
    io::{IsTerminal as _, Write as _},
    path::Path,
    time::Duration,
};

use tokio::time::timeout;
use whatsapp_core::device::HistoryRequest;
use whatsapp_rust::prelude::{DeregistrationOutcome, DeregistrationSkipReason};
use whatsapp_rust_sqlite_storage::SqliteDatabase;

use crate::{
    capture::Inbox,
    client::{self, Notice, Running},
    config::Config,
    lockfile,
    paths::Paths,
    state,
};

const CONNECT_LIMIT: Duration = Duration::from_secs(20);

enum Unlink {
    Confirmed,
    AlreadyGone,
    Unreachable,
}

/// Asks, then unlinks and deletes `whatsapp.db`. Declining deletes nothing.
pub async fn run(paths: Paths, config: Config, yes: bool) -> anyhow::Result<i32> {
    if !confirmed(yes)? {
        println!("Left WhatsApp linked.");
        return Ok(0);
    }
    let Some(lock) = lockfile::try_acquire(&paths.lock())? else {
        eprintln!("{}", crate::BUSY);
        return Ok(1);
    };
    let _lock = lock;
    if !paths.database().exists() {
        println!("Nothing was linked.");
        let _ = state::remove(&paths);
        remove_socket(&paths);
        return Ok(0);
    }
    let database = crate::db::open(&paths).await?;
    let registration = crate::db::registration(&database).await?;
    if registration.linked {
        match tell_whatsapp(&database, &paths.database(), config.history_days.request()).await {
            Unlink::Confirmed => println!("Removed the device from WhatsApp."),
            Unlink::AlreadyGone => println!("WhatsApp had already removed this device."),
            Unlink::Unreachable => println!(
                "Couldn't reach WhatsApp to unlink the device. Remove it under Linked devices on the phone."
            ),
        }
    } else {
        println!("Nothing was linked.");
    }
    drop(database);
    crate::db::delete_files(&paths)?;
    let _ = state::remove(&paths);
    remove_socket(&paths);
    println!("Deleted {}.", paths.database().display());
    Ok(0)
}

fn confirmed(yes: bool) -> anyhow::Result<bool> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("pass --yes to unlink without a prompt");
    }
    eprint!("Unlink this device from WhatsApp and delete the local database? [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let answer = line.trim();
    Ok(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
}

async fn tell_whatsapp(
    database: &SqliteDatabase,
    database_path: &Path,
    history: HistoryRequest,
) -> Unlink {
    let inbox = Inbox::start(database, history, None);
    let mut running = match client::spawn_bot(
        database,
        history,
        None,
        &inbox,
        &whatsapp_core::send::Acks::default(),
    )
    .await
    {
        Ok(running) => running,
        Err(error) => {
            tracing::warn!("couldn't start a client to unlink: {error:#}");
            inbox.shutdown().await;
            return Unlink::Unreachable;
        }
    };
    let online = timeout(CONNECT_LIMIT, wait_online(&mut running)).await;
    // Client-holding tasks and the writers have to let go before logout takes the store.
    inbox.shutdown().await;
    match online {
        Ok(Online::Gone) => {
            client::stop_bot(
                running.handle,
                database,
                database_path,
                client::AfterStop::Exit,
            )
            .await;
            Unlink::AlreadyGone
        }
        Ok(Online::Connected) => finish_logout(running, database, database_path).await,
        Err(_) => {
            client::stop_bot(
                running.handle,
                database,
                database_path,
                client::AfterStop::Exit,
            )
            .await;
            Unlink::Unreachable
        }
    }
}

enum Online {
    Connected,
    Gone,
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "the receive stays pending until select chooses a branch"
)]
async fn wait_online(running: &mut Running) -> Online {
    loop {
        tokio::select! {
            notice = running.events.recv() => {
                match notice {
                    Some(Notice::Connected(_)) => return Online::Connected,
                    Some(Notice::LoggedOut | Notice::Qr(_) | Notice::QrExhausted | Notice::PairFailed) => {
                        return Online::Gone;
                    }
                    Some(_) => {}
                    None => return Online::Gone,
                }
            }
            ended = &mut running.handle => {
                let _ = ended;
                return Online::Gone;
            }
        }
    }
}

async fn finish_logout(
    running: Running,
    database: &SqliteDatabase,
    database_path: &Path,
) -> Unlink {
    let client = running.handle.client();
    let report = timeout(Duration::from_secs(15), client.logout()).await;
    drop(client);
    client::stop_bot(
        running.handle,
        database,
        database_path,
        client::AfterStop::Exit,
    )
    .await;
    match report {
        Ok(report) => match report.deregistration {
            DeregistrationOutcome::Confirmed => Unlink::Confirmed,
            DeregistrationOutcome::NotAttempted(DeregistrationSkipReason::MissingIdentity {
                ..
            }) => Unlink::AlreadyGone,
            _ => Unlink::Unreachable,
        },
        Err(_) => Unlink::Unreachable,
    }
}

fn remove_socket(paths: &Paths) {
    #[cfg(unix)]
    {
        let path = paths.socket();
        // The lock is held, so this file is not a live listener. Skip a private directory
        // another user planted; unlinking through it would remove their file.
        if crate::paths::prepare_socket_dir(&path).is_ok() {
            let _ = std::fs::remove_file(path);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = paths;
    }
}
