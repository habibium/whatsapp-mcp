//! Link a device, show the QR code or pairing code, and print the number once connected.

use std::time::Duration;

use tokio::time::timeout;
use whatsapp_rust::pair_code::PairCodeOptions;

use crate::{
    cli::HistoryArg,
    client::{self, Notice, Running},
    config::{self, Config},
    lockfile,
    paths::Paths,
    qr,
};

const PAIRING_LIMIT: Duration = Duration::from_mins(5);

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
    let mut running = client::spawn_bot(&database, history, phone.clone()).await?;
    let waited = timeout(
        PAIRING_LIMIT,
        wait(&mut running, phone, registration.number),
    )
    .await;
    let Running { handle, events } = running;
    drop(events);
    client::stop_bot(handle).await;
    match waited {
        Ok(Ok(number)) => {
            println!("Linked as {number}.");
            Ok(0)
        }
        Ok(Err(fail)) => {
            if fail.forget {
                let _ = crate::db::forget(&database).await;
            }
            anyhow::bail!(fail.text)
        }
        Err(_) => anyhow::bail!("linking timed out after 5 minutes"),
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
) -> Result<String, Fail> {
    let show_code = phone.is_some();
    let mut showed_qr = false;
    let mut showed_code = false;
    loop {
        tokio::select! {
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
                            return Ok(found);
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
