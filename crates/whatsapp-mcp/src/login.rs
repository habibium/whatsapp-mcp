//! Link a device, show the QR code or pairing code, and wait while history imports.

use std::{
    future::Future,
    io::Write as _,
    pin::Pin,
    time::{Duration, Instant},
};

use chrono::{DateTime, TimeDelta, Utc};
use tokio::time::timeout;
use whatsapp_core::device::HistoryRequest;
use whatsapp_rust::pair_code::PairCodeOptions;

use crate::{
    capture::{self, Inbox},
    cli::HistoryArg,
    client::{self, Notice, Running},
    config::{self, Config},
    lockfile,
    paths::Paths,
    qr,
    store::{Kept, Store},
};

const PAIRING_LIMIT: Duration = Duration::from_mins(5);
const QUIET: Duration = Duration::from_secs(15);
const STRAGGLER: Duration = Duration::from_secs(2);

enum Waited {
    Linked(String),
    Cancelled,
}

enum AfterLink {
    Finished(u64),
    LeaveForNextTime,
    Failed(Fail),
}

struct Fail {
    text: String,
    /// The phone removed the device, so the stored row should go too.
    forget: bool,
}

/// Links WhatsApp, or reconnects an existing link and prints its number.
#[allow(
    clippy::significant_drop_tightening,
    reason = "the client stays alive until stop_bot; dropping it earlier aborts the shutdown"
)]
pub async fn run(
    paths: Paths,
    config: Config,
    pair_code: Option<String>,
    history_days: Option<HistoryArg>,
) -> anyhow::Result<i32> {
    let phone = match pair_code {
        Some(raw) => Some(config::phone_number(&raw)?),
        None => None,
    };
    let Some(lock) = lockfile::try_acquire(&paths.lock())? else {
        eprintln!("{}", crate::BUSY);
        return Ok(1);
    };
    let _lock = lock;
    let history = config::history_request(history_days, &config);
    let database = crate::db::open(&paths).await?;
    let registration = crate::db::registration(&database).await?;
    if registration.linked {
        println!("Connecting to WhatsApp.");
    }
    let inbox = Inbox::start(&database, history, registration.number.as_deref());
    let mut running = match client::spawn_bot(
        &database,
        history,
        phone.clone(),
        &inbox,
        &whatsapp_core::send::Acks::default(),
    )
    .await
    {
        Ok(running) => running,
        Err(error) => {
            inbox.shutdown().await;
            return Err(error);
        }
    };
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let waited = timeout(
        PAIRING_LIMIT,
        wait(&mut running, phone, registration.number, &mut ctrl_c),
    )
    .await;
    let step = match waited {
        Ok(Ok(Waited::Linked(number))) => {
            println!("Linked as {number}.");
            inbox.set_number(&number);
            if !registration.linked {
                remember_history(&database, history).await;
            }
            Step::Import(import_wait(&inbox, &mut running, &mut ctrl_c).await)
        }
        Ok(Ok(Waited::Cancelled)) => Step::Cancelled,
        Ok(Err(fail)) => Step::Fail(fail),
        Err(_) => Step::TimedOut,
    };
    let Running { handle, events } = running;
    drop(events);
    // Drop the client-holding tasks and the database writers before the store is asked to release.
    inbox.shutdown().await;
    client::stop_bot(
        handle,
        &database,
        &paths.database(),
        client::AfterStop::Exit,
    )
    .await;
    match step {
        Step::Import(AfterLink::Finished(messages)) => {
            println!("History import finished: {messages} messages.");
            Ok(0)
        }
        Step::Import(AfterLink::LeaveForNextTime) => {
            println!("History import will finish the next time whatsapp-mcp runs.");
            Ok(0)
        }
        Step::Cancelled => {
            println!("{}", leave_line(&inbox, false).await);
            Ok(0)
        }
        Step::Import(AfterLink::Failed(fail)) | Step::Fail(fail) => {
            if fail.forget {
                let _ = crate::db::forget(&database).await;
            }
            anyhow::bail!(fail.text)
        }
        Step::TimedOut => anyhow::bail!("linking timed out after 5 minutes"),
    }
}

enum Step {
    Import(AfterLink),
    Cancelled,
    Fail(Fail),
    TimedOut,
}

async fn remember_history(
    database: &whatsapp_rust_sqlite_storage::SqliteDatabase,
    history: HistoryRequest,
) {
    if let Err(error) = Store::new(database)
        .set_meta(
            config::HISTORY_AT_LINK.to_owned(),
            config::history_label(history),
        )
        .await
    {
        tracing::warn!("couldn't record the history window: {error}");
    }
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "the ctrl-c future stays pending until select chooses a branch"
)]
async fn import_wait(
    inbox: &Inbox,
    running: &mut Running,
    ctrl_c: &mut Pin<&mut impl Future<Output = std::io::Result<()>>>,
) -> AfterLink {
    let started = Instant::now();
    let mut showed = false;
    loop {
        let kept = match inbox.kept().await {
            Ok(kept) => kept,
            Err(error) => {
                return AfterLink::Failed(Fail {
                    text: format!("couldn't read the history import: {error}"),
                    forget: false,
                });
            }
        };
        if import_settled(&kept, started) {
            if showed {
                println!();
            }
            return AfterLink::Finished(kept.messages);
        }
        show_progress(&kept);
        showed = true;
        tokio::select! {
            result = ctrl_c.as_mut() => {
                let _ = result;
                println!();
                return AfterLink::LeaveForNextTime;
            }
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
            notice = running.events.recv() => {
                if let Some(fail) = import_notice(notice) {
                    println!();
                    return fail;
                }
            }
            ended = &mut running.handle => {
                let _ = ended;
                println!();
                return AfterLink::LeaveForNextTime;
            }
        }
    }
}

fn import_notice(notice: Option<Notice>) -> Option<AfterLink> {
    match notice {
        Some(Notice::LoggedOut | Notice::Qr(_) | Notice::QrExhausted | Notice::PairFailed) => {
            Some(AfterLink::Failed(Fail {
                text: "WhatsApp logged this device out. Run `whatsapp-mcp login` again.".to_owned(),
                forget: true,
            }))
        }
        Some(Notice::Banned(expire)) => {
            let minutes = expire.as_secs().div_ceil(60);
            Some(AfterLink::Failed(Fail {
                text: format!(
                    "WhatsApp temporarily banned this account for about {minutes} minutes"
                ),
                forget: false,
            }))
        }
        Some(Notice::Outdated) => Some(AfterLink::Failed(Fail {
            text: "this WhatsApp client is out of date".to_owned(),
            forget: false,
        })),
        Some(Notice::Refused(reason)) => Some(AfterLink::Failed(Fail {
            text: reason,
            forget: false,
        })),
        Some(_) => None,
        None => Some(AfterLink::LeaveForNextTime),
    }
}

fn import_settled(kept: &Kept, started: Instant) -> bool {
    if kept.chunks > 0 {
        return false;
    }
    if kept.progress == Some(100) {
        return !chunk_within(kept, STRAGGLER);
    }
    started.elapsed() >= QUIET && !chunk_within(kept, QUIET)
}

fn chunk_within(kept: &Kept, window: Duration) -> bool {
    let Some(limit) = TimeDelta::from_std(window).ok() else {
        return false;
    };
    kept.last_chunk_at.is_some_and(|millis| {
        DateTime::from_timestamp_millis(millis)
            .is_some_and(|at| Utc::now().signed_duration_since(at) < limit)
    })
}

fn show_progress(kept: &Kept) {
    let line = capture::progress_line(kept.messages, kept.progress);
    print!("\r{line:<72}");
    let _ = std::io::stdout().flush();
}

async fn leave_line(inbox: &Inbox, reached_import: bool) -> String {
    let running = inbox.kept().await.is_ok_and(|kept| kept.import_running());
    if reached_import || running {
        "History import will finish the next time whatsapp-mcp runs.".to_owned()
    } else {
        "Linking cancelled.".to_owned()
    }
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "the receive stays pending until select chooses a branch"
)]
async fn wait(
    running: &mut Running,
    phone: Option<String>,
    mut number: Option<String>,
    ctrl_c: &mut Pin<&mut impl Future<Output = std::io::Result<()>>>,
) -> Result<Waited, Fail> {
    let show_code = phone.is_some();
    let mut showed_qr = false;
    let mut showed_code = false;
    loop {
        tokio::select! {
            result = ctrl_c.as_mut() => {
                let _ = result;
                return Ok(Waited::Cancelled);
            }
            notice = running.events.recv() => {
                let Some(notice) = notice else {
                    return Err(Fail { text: "the WhatsApp client stopped before it connected".to_owned(), forget: false });
                };
                match notice {
                    Notice::Qr(payload) if !show_code => {
                        qr::show(&payload, showed_qr).map_err(|error| Fail { text: error.to_string(), forget: false })?;
                        showed_qr = true;
                    }
                    Notice::PairCode(code) if show_code => {
                        qr::show_code(&code, showed_code);
                        showed_code = true;
                    }
                    Notice::Qr(_)
                    | Notice::PairCode(_)
                    | Notice::Disconnected
                    | Notice::Retrying
                    | Notice::Replaced => {}
                    Notice::RefreshCode => refresh(running, phone.clone(), &mut showed_code).await,
                    Notice::Paired(paired) => number = Some(paired),
                    Notice::Connected(reported) => {
                        if let Some(found) = reported.or_else(|| number.clone()) {
                            return Ok(Waited::Linked(found));
                        }
                    }
                    Notice::PairFailed => return Err(Fail { text: "WhatsApp rejected the link".to_owned(), forget: false }),
                    Notice::QrExhausted => {
                        return Err(Fail { text: "the QR code expired before it was scanned".to_owned(), forget: false });
                    }
                    Notice::LoggedOut => {
                        return Err(Fail {
                            text: "WhatsApp logged this device out. Run `whatsapp-mcp login` again.".to_owned(),
                            forget: true,
                        });
                    }
                    Notice::Banned(expire) => {
                        let minutes = expire.as_secs().div_ceil(60);
                        return Err(Fail {
                            text: format!("WhatsApp temporarily banned this account for about {minutes} minutes"),
                            forget: false,
                        });
                    }
                    Notice::Outdated => {
                        return Err(Fail { text: "this WhatsApp client is out of date".to_owned(), forget: false });
                    }
                    Notice::Refused(reason) => return Err(Fail { text: reason, forget: false }),
                }
            }
            ended = &mut running.handle => {
                let _ = ended;
                return Err(Fail { text: "the WhatsApp client stopped before it connected".to_owned(), forget: false });
            }
        }
    }
}

async fn refresh(running: &Running, phone: Option<String>, showed_code: &mut bool) {
    let Some(phone) = phone else {
        return;
    };
    match running
        .handle
        .client()
        .pair_with_code(PairCodeOptions {
            phone_number: phone,
            ..PairCodeOptions::default()
        })
        .await
    {
        Ok(code) => {
            qr::show_code(&code, *showed_code);
            *showed_code = true;
        }
        Err(error) => tracing::debug!("couldn't refresh the pairing code: {error}"),
    }
}
