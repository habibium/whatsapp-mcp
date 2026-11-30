//! One WhatsApp client: connect, reconnect, and remember why it stopped.
//!
//! An unregistered store never builds a client, so `get_status` and the tests stay off the network.
//! The library reconnects a dropped socket itself. This restarts the whole client only when that
//! task ends, and it does not restart after the phone removes the device.

use std::{
    path::Path,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use whatsapp_core::{
    device::{self, HistoryRequest},
    send::Acks,
};
use whatsapp_rust::{
    PresencePolicy,
    client::MemoryReport,
    pair_code::PairCodeOptions,
    prelude::{Bot, BotHandle, Client, Event, EventKind},
    store::persistence_manager::PersistenceManager,
    wacore::types::events::ConnectFailureReason,
};
use whatsapp_rust_sqlite_storage::SqliteDatabase;

use crate::{
    capture::{self, Inbox},
    db::{self, DEVICE_ID},
    paths::Paths,
    state::{self, Snapshot},
};

/// What a tool says, and what `get_status` puts in `message`, before a device is linked.
pub const UNLINKED_MESSAGE: &str = "Run `whatsapp-mcp login` in a terminal to link WhatsApp";

/// How long a restart may wait for the library to drop the store.
const STOP_LIMIT: Duration = Duration::from_secs(15);
/// A process exit stays inside this, including the flush and the disconnect.
const EXIT_BUDGET: Duration = Duration::from_secs(3);
/// A flush that is about to be repeated by disconnect. Kept short so a stuck lock
/// cannot spend the whole exit budget before `shutdown` runs.
const FLUSH_LIMIT: Duration = Duration::from_millis(500);
/// How long an exiting process waits for a library task to drop the store.
///
/// A task that is going to let go does so on its next poll. One parked in a
/// history sync or an app-state wait will not, and that wait flushes nothing.
const EXIT_RELEASE: Duration = Duration::from_millis(500);
/// How long a tool waits while a linked device is still opening its socket.
pub const CONNECT_WAIT: Duration = Duration::from_secs(15);
const FIRST_RESTART: Duration = Duration::from_secs(5);
const MAX_RESTART: Duration = Duration::from_mins(10);

const WATCHED: [EventKind; 15] = [
    EventKind::PairingQrCode,
    EventKind::PairingCode,
    EventKind::PairingCodeRefresh,
    EventKind::PairingCodeError,
    EventKind::PairingQrCodesExhausted,
    EventKind::PairSuccess,
    EventKind::PairError,
    EventKind::Connected,
    EventKind::Disconnected,
    EventKind::LoggedOut,
    EventKind::StreamReplaced,
    EventKind::TemporaryBan,
    EventKind::ClientOutdated,
    EventKind::ConnectFailure,
    EventKind::ServerAck,
];

/// Where the link stands. Cheap to clone; the MCP server reads it on each call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    /// No paired device is stored.
    NotLinked,
    /// A paired device is opening its socket.
    Connecting {
        /// The linked number, once the store has it.
        number: Option<String>,
    },
    /// The socket is up.
    Connected {
        /// The linked number, once the client has reported it.
        number: Option<String>,
    },
    /// The phone removed this device.
    LoggedOut,
    /// The client stopped and will not reconnect on its own.
    Stopped {
        /// Whether a device row is still paired.
        linked: bool,
        /// The linked number, when there is one.
        number: Option<String>,
        /// Why it stopped.
        reason: String,
    },
}

impl LinkState {
    /// A device is paired and has not been removed by the phone.
    #[must_use]
    pub const fn linked(&self) -> bool {
        match self {
            Self::NotLinked | Self::LoggedOut => false,
            Self::Connecting { .. } | Self::Connected { .. } => true,
            Self::Stopped { linked, .. } => *linked,
        }
    }

    /// The socket to WhatsApp is up.
    #[must_use]
    pub const fn connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    /// The linked number, when we know it.
    #[must_use]
    pub fn number(&self) -> Option<&str> {
        match self {
            Self::Connecting { number }
            | Self::Connected { number }
            | Self::Stopped { number, .. } => number.as_deref(),
            Self::NotLinked | Self::LoggedOut => None,
        }
    }

    /// One line for a person or a tool.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::NotLinked | Self::LoggedOut => UNLINKED_MESSAGE.to_owned(),
            Self::Connecting { .. } => "Connecting to WhatsApp.".to_owned(),
            Self::Connected { .. } => "WhatsApp is connected.".to_owned(),
            Self::Stopped { reason, .. } => reason.clone(),
        }
    }
}

/// A cloneable view of [`LinkState`] for the MCP server.
#[derive(Clone, Debug)]
pub struct Handle {
    status: watch::Receiver<LinkState>,
}

impl Handle {
    /// Wraps the watch the session publishes on.
    pub const fn new(status: watch::Receiver<LinkState>) -> Self {
        Self { status }
    }

    /// The state as of this call.
    #[must_use]
    pub fn now(&self) -> LinkState {
        self.status.borrow().clone()
    }

    /// Waits until the socket is up, or until a linked device has had [`CONNECT_WAIT`] to open it.
    pub async fn wait_connected(&self) -> LinkWait {
        wait_for_link(&self.status, CONNECT_WAIT).await
    }
}

/// Whether a tool that needs the socket should go ahead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkWait {
    /// The socket is up.
    Ready,
    /// A linked device was still opening the socket when the wait ended.
    StillConnecting,
    /// Logged out, stopped, or not linked. Waiting will not help.
    Unavailable,
}

/// Waits up to `limit` while the state is [`LinkState::Connecting`].
pub async fn wait_for_link(status: &watch::Receiver<LinkState>, limit: Duration) -> LinkWait {
    let mut status = status.clone();
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let state = status.borrow().clone();
        match state {
            LinkState::Connected { .. } => return LinkWait::Ready,
            LinkState::Connecting { .. } => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return LinkWait::StillConnecting;
                }
                match tokio::time::timeout(remaining, status.changed()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return LinkWait::Unavailable,
                    Err(_) => {
                        let state = status.borrow().clone();
                        return match state {
                            LinkState::Connected { .. } => LinkWait::Ready,
                            LinkState::Connecting { .. } => LinkWait::StillConnecting,
                            _ => LinkWait::Unavailable,
                        };
                    }
                }
            }
            _ => return LinkWait::Unavailable,
        }
    }
}

/// A running client and the notices its event handler forwards.
pub struct Running {
    /// The background client. Dropping it aborts the session.
    pub handle: BotHandle,
    /// Pairing and connection notices, in order.
    pub events: mpsc::UnboundedReceiver<Notice>,
}

/// Something the login command or the long-running session has to act on.
#[derive(Debug)]
pub enum Notice {
    /// A QR payload to render. Not logged.
    Qr(String),
    /// An 8-character pairing code. Not logged.
    PairCode(String),
    /// The server asked for a new pairing code.
    RefreshCode,
    /// Pairing was rejected.
    PairFailed,
    /// The QR codes ran out before a scan.
    QrExhausted,
    /// The phone accepted the link. The string is the number.
    Paired(String),
    /// The socket is up. The number is present once the client knows it.
    Connected(Option<String>),
    /// The socket dropped. The library reconnects this on its own.
    Disconnected,
    /// The phone removed the device, or the server refused it as logged out.
    LoggedOut,
    /// Another connection replaced this one.
    Replaced,
    /// A temporary ban, and how long the server said it lasts.
    Banned(Duration),
    /// This build can no longer speak the protocol.
    Outdated,
    /// The server refused the connection and it should not be retried.
    Refused(String),
    /// A refusal the library will retry (503 or 500).
    Retrying,
}

/// Builds a client on `database` and starts it. `phone` asks for a pairing code as well as a QR.
pub async fn spawn_bot(
    database: &SqliteDatabase,
    history: HistoryRequest,
    phone: Option<String>,
    inbox: &Inbox,
    acks: &Acks,
) -> anyhow::Result<Running> {
    let (sender, events) = mpsc::unbounded_channel();
    let inbox = inbox.clone();
    let watching = inbox.clone();
    let acks = acks.clone();
    let mut builder = Bot::builder()
        .with_backend(database.store(DEVICE_ID))
        .with_device_props(device::device_props(capture::DEVICE_NAME, history))
        .with_presence_policy(PresencePolicy::Manual)
        .on_event_for(&WATCHED, move |event, client| {
            let sender = sender.clone();
            let inbox = watching.clone();
            let acks = acks.clone();
            async move {
                if let Event::ServerAck(ack) = event.as_ref()
                    && ack.class.as_deref() == Some("message")
                {
                    acks.settle(&ack.id, ack.error.clone());
                }
                if let Event::Connected(_) = event.as_ref() {
                    if let Some(number) = number_of(&client) {
                        inbox.set_number(&number);
                    }
                    inbox.mark_unavailable(Arc::clone(&client));
                    inbox.on_connected(Arc::clone(&client));
                }
                if let Some(notice) = notice_of(&event, &client) {
                    let _ = sender.send(notice);
                }
            }
        });
    builder = inbox.install(builder);
    if let Some(phone) = phone {
        builder = builder.with_pair_code(PairCodeOptions {
            phone_number: phone,
            ..PairCodeOptions::default()
        });
    }
    let bot = builder.build().await?;
    Ok(Running {
        handle: bot.spawn(),
        events,
    })
}

/// What happens to this store once the client has stopped.
#[derive(Clone, Copy)]
pub enum AfterStop {
    /// The process is exiting. Library tasks may still hold the store lease.
    Exit,
    /// Another client will open this store, so wait until the lease drops.
    Restart,
}

/// Flushes what this client owes the database, then stops it.
///
/// `Client::shutdown` writes the device, the signal cache and message secrets, closes the
/// socket, and returns while detached library tasks can still own a client clone. The store
/// lease waits for every one of those clones. It records ownership, and a committed write is
/// already in the WAL once the flushes and the WAL sync have finished. On
/// [`AfterStop::Exit`] the process leaves those tasks behind. A task that has not started its
/// write is dropped with the runtime and SQLite rolls that transaction back. A write already
/// running on the blocking pool finishes before the process exits. The next connect redelivers
/// what never committed. On [`AfterStop::Restart`] the lease is waited out, so the next client
/// does not share the store with one those tasks have not dropped.
pub async fn stop_bot(
    handle: BotHandle,
    database: &SqliteDatabase,
    database_path: &Path,
    after: AfterStop,
) {
    let client = handle.client();
    let released = client.store_release();
    let weak_client = Arc::downgrade(&client);
    let weak_store = Arc::downgrade(&client.persistence_manager());
    let started = Instant::now();
    log_holders("before flush", &weak_client, &weak_store);
    flush_client(&client, flush_limit(after, started)).await;
    log_holders("after flush", &weak_client, &weak_store);
    drop(client);
    log_holders("before shutdown", &weak_client, &weak_store);
    match timeout(shutdown_limit(after, started), handle.shutdown()).await {
        Ok(report) if report.shutdown.device.is_err() => {
            tracing::warn!("WhatsApp device state didn't flush on stop");
        }
        Ok(_) => {}
        Err(_) => tracing::warn!("WhatsApp client didn't stop in time"),
    }
    log_holders("after shutdown", &weak_client, &weak_store);
    if let Err(error) = crate::db::sync_writes(database, database_path).await {
        tracing::warn!("WhatsApp database didn't sync on stop: {error:#}");
    }
    log_holders("after sync", &weak_client, &weak_store);
    let lease_limit = release_limit(after, started);
    if timeout(lease_limit, released.wait()).await.is_ok() {
        log_holders("store released", &weak_client, &weak_store);
        return;
    }
    match after {
        AfterStop::Exit => explain_holders(&weak_client, &weak_store).await,
        AfterStop::Restart => tracing::warn!("WhatsApp store didn't release in time"),
    }
}

fn flush_limit(after: AfterStop, started: Instant) -> Duration {
    match after {
        AfterStop::Exit => exit_left(started).min(FLUSH_LIMIT),
        AfterStop::Restart => FLUSH_LIMIT,
    }
}

fn shutdown_limit(after: AfterStop, started: Instant) -> Duration {
    match after {
        // Disconnect flushes message secrets after it closes the socket, so it keeps whatever
        // budget the earlier flushes left. The lease wait uses only what remains.
        AfterStop::Exit => exit_left(started),
        AfterStop::Restart => STOP_LIMIT,
    }
}

fn release_limit(after: AfterStop, started: Instant) -> Duration {
    match after {
        AfterStop::Exit => exit_left(started).min(EXIT_RELEASE),
        AfterStop::Restart => STOP_LIMIT,
    }
}

fn exit_left(started: Instant) -> Duration {
    EXIT_BUDGET.saturating_sub(started.elapsed())
}

async fn flush_client(client: &Client, limit: Duration) {
    if limit.is_zero() {
        return;
    }
    match timeout(limit, client.flush_pending_signal_state()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!("WhatsApp signal state didn't flush on stop: {error}"),
        Err(_) => note("signal flush still running, leaving it to disconnect"),
    }
    match timeout(limit, client.persistence_manager().flush()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!("WhatsApp device state didn't flush on stop: {error}"),
        Err(_) => note("device flush still running, leaving it to disconnect"),
    }
}

fn log_holders(step: &str, client: &Weak<Client>, store: &Weak<PersistenceManager>) {
    if !crate::logging::debug_shutdown() {
        return;
    }
    tracing::info!(
        "shutdown: {step}: client arcs {}, store arcs {}",
        client.strong_count(),
        store.strong_count(),
    );
}

fn note(message: &str) {
    if crate::logging::debug_shutdown() {
        tracing::info!("shutdown: {message}");
    }
}

async fn explain_holders(client: &Weak<Client>, store: &Weak<PersistenceManager>) {
    if !crate::logging::debug_shutdown() {
        return;
    }
    let clients = client.strong_count();
    let stores = store.strong_count();
    if clients == 0 && stores == 0 {
        tracing::info!(
            "shutdown: store lease still held after the client and its persistence manager were dropped (a detached backend lease, such as sender-key cleanup or storage maintenance)"
        );
        return;
    }
    let Some(held) = client.upgrade() else {
        tracing::info!(
            "shutdown: store lease still held with {clients} client arcs and {stores} store arcs"
        );
        return;
    };
    let report = timeout(Duration::from_millis(200), held.memory_report()).await;
    drop(held);
    if let Ok(report) = report {
        tracing::info!(
            "shutdown: store lease still held with {clients} client arcs and {stores} store arcs ({}); library tasks keep a client clone until they return, and shutdown does not join them",
            activity(&report)
        );
    } else {
        tracing::info!(
            "shutdown: store lease still held with {clients} client arcs and {stores} store arcs; the memory report didn't return"
        );
    }
}

fn activity(report: &MemoryReport) -> String {
    let mut parts = Vec::new();
    count(&mut parts, "chat_lanes", report.chat_lanes);
    count(&mut parts, "chat_lane_backlog", report.chat_lane_backlog);
    count(
        &mut parts,
        "response_waiters",
        report.response_waiters as u64,
    );
    count(&mut parts, "node_waiters", report.node_waiters as u64);
    count(
        &mut parts,
        "sent_node_waiters",
        report.sent_node_waiters as u64,
    );
    count(
        &mut parts,
        "app_state_syncing",
        report.app_state_syncing as u64,
    );
    count(
        &mut parts,
        "app_state_recovery_requests",
        report.app_state_recovery_requests as u64,
    );
    count(
        &mut parts,
        "app_state_key_requests",
        report.app_state_key_requests as u64,
    );
    count(
        &mut parts,
        "history_sync_tasks",
        report.history_sync_tasks.entries,
    );
    count(&mut parts, "media_reuploads", report.media_reuploads as u64);
    count(
        &mut parts,
        "pending_lid_refreshes",
        report.pending_lid_refreshes as u64,
    );
    count(&mut parts, "pending_retries", report.pending_retries as u64);
    count(
        &mut parts,
        "pending_device_sync",
        report.pending_device_sync as u64,
    );
    count(
        &mut parts,
        "group_metadata_inflight",
        report.group_metadata_inflight,
    );
    count(&mut parts, "ensure_inflight", report.ensure_inflight);
    count(
        &mut parts,
        "msg_secret_buffer",
        report.msg_secret_buffer as u64,
    );
    if parts.is_empty() {
        "no in-flight client work is registered".to_owned()
    } else {
        parts.join(", ")
    }
}

fn count(parts: &mut Vec<String>, name: &str, value: u64) {
    if value > 0 {
        parts.push(format!("{name}={value}"));
    }
}

/// The long-running client. `shutdown` stops it and waits.
pub struct Session {
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    inbox: Inbox,
}

impl Session {
    /// Reads the store, publishes the first state, and starts reconnecting if a device is paired.
    pub async fn start(
        database: SqliteDatabase,
        paths: Paths,
        history: HistoryRequest,
        status: watch::Sender<LinkState>,
        inbox: Inbox,
        clients: watch::Sender<Option<Arc<Client>>>,
        acks: Acks,
    ) -> anyhow::Result<Self> {
        let registration = db::registration(&database).await?;
        let initial = if registration.linked {
            LinkState::Connecting {
                number: registration.number.clone(),
            }
        } else {
            LinkState::NotLinked
        };
        publish(&status, &paths, initial);
        let (stop, stop_rx) = watch::channel(false);
        let running = inbox.clone();
        let task = tokio::spawn(async move {
            run(
                database,
                paths,
                history,
                status,
                stop_rx,
                registration,
                running,
                clients,
                acks,
            )
            .await;
        });
        Ok(Self { stop, task, inbox })
    }

    /// Stops the client, then the capture tasks, and waits for both.
    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        let _ = self.task.await;
        self.inbox.shutdown().await;
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "the session thread carries the client, the capture and the stop signal"
)]
async fn run(
    database: SqliteDatabase,
    paths: Paths,
    history: HistoryRequest,
    status: watch::Sender<LinkState>,
    mut stop: watch::Receiver<bool>,
    registration: db::Registration,
    inbox: Inbox,
    clients: watch::Sender<Option<Arc<Client>>>,
    acks: Acks,
) {
    if !registration.linked {
        let _ = stop.wait_for(|stop| *stop).await;
        return;
    }
    let mut number = registration.number;
    let mut delay = FIRST_RESTART;
    loop {
        if *stop.borrow() {
            return;
        }
        publish(
            &status,
            &paths,
            LinkState::Connecting {
                number: number.clone(),
            },
        );
        match drive_once(
            &database,
            history,
            &status,
            &paths,
            &mut stop,
            &mut number,
            &inbox,
            &clients,
            &acks,
        )
        .await
        {
            Drive::Shutdown => return,
            Drive::LoggedOut => {
                publish(&status, &paths, LinkState::LoggedOut);
                if let Err(error) = db::forget(&database).await {
                    tracing::warn!("couldn't remove the logged-out device: {error:#}");
                }
                return;
            }
            Drive::Stopped(reason) => {
                publish(
                    &status,
                    &paths,
                    LinkState::Stopped {
                        linked: true,
                        number,
                        reason,
                    },
                );
                return;
            }
            Drive::Ended { reason, connected } => {
                tracing::warn!("WhatsApp client ended: {reason}");
                delay = if connected {
                    FIRST_RESTART
                } else {
                    (delay * 2).min(MAX_RESTART)
                };
                if pause(&mut stop, delay).await {
                    return;
                }
            }
        }
    }
}

enum Drive {
    Shutdown,
    LoggedOut,
    Stopped(String),
    Ended { reason: String, connected: bool },
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "stop_bot shuts the client down; dropping it here would abort that first"
)]
#[allow(
    clippy::too_many_arguments,
    reason = "the session thread carries the client, the capture and the stop signal"
)]
async fn drive_once(
    database: &SqliteDatabase,
    history: HistoryRequest,
    status: &watch::Sender<LinkState>,
    paths: &Paths,
    stop: &mut watch::Receiver<bool>,
    number: &mut Option<String>,
    inbox: &Inbox,
    clients: &watch::Sender<Option<Arc<Client>>>,
    acks: &Acks,
) -> Drive {
    if *stop.borrow() {
        return Drive::Shutdown;
    }
    let mut running = match spawn_bot(database, history, None, inbox, acks).await {
        Ok(running) => running,
        Err(error) => {
            return Drive::Ended {
                reason: error.to_string(),
                connected: false,
            };
        }
    };
    let mut connected = false;
    let _ = clients.send(Some(running.handle.client()));
    let outcome = loop {
        if *stop.borrow() {
            break Drive::Shutdown;
        }
        tokio::select! {
            result = stop.wait_for(|stop| *stop) => {
                let _ = result;
                break Drive::Shutdown;
            }
            notice = running.events.recv() => {
                let Some(notice) = notice else {
                    break Drive::Ended {
                        reason: "the WhatsApp client stopped sending events".to_owned(),
                        connected,
                    };
                };
                if let Some(drive) = apply_notice(notice, status, paths, number, &mut connected) {
                    break drive;
                }
            }
            ended = &mut running.handle => {
                let _ = ended;
                break Drive::Ended {
                    reason: "the WhatsApp client stopped".to_owned(),
                    connected,
                };
            }
        }
    };
    let Running { handle, events } = running;
    drop(events);
    let _ = clients.send(None);
    // Host tasks that cloned this client are finished before the store is asked to release.
    // The writer takes the same lock a history hook needs in order to finish, so a real stop
    // waits for it. Library tasks can keep a clone after shutdown; leaving the process does
    // not wait for them, and a restart does, so the next client has the store to itself.
    let after = if *stop.borrow() {
        inbox.shutdown().await;
        AfterStop::Exit
    } else {
        inbox.abort_live().await;
        match outcome {
            Drive::Ended { .. } => AfterStop::Restart,
            Drive::Shutdown | Drive::LoggedOut | Drive::Stopped(_) => AfterStop::Exit,
        }
    };
    stop_bot(handle, database, &paths.database(), after).await;
    outcome
}

fn apply_notice(
    notice: Notice,
    status: &watch::Sender<LinkState>,
    paths: &Paths,
    number: &mut Option<String>,
    connected: &mut bool,
) -> Option<Drive> {
    match notice {
        Notice::Connected(reported) => {
            if let Some(reported) = reported {
                *number = Some(reported);
            }
            *connected = true;
            tracing::info!("WhatsApp is connected");
            publish(
                status,
                paths,
                LinkState::Connected {
                    number: number.clone(),
                },
            );
            None
        }
        Notice::Disconnected | Notice::Retrying | Notice::Replaced => {
            *connected = false;
            publish(
                status,
                paths,
                LinkState::Connecting {
                    number: number.clone(),
                },
            );
            None
        }
        Notice::Paired(paired) => {
            *number = Some(paired);
            None
        }
        Notice::LoggedOut | Notice::Qr(_) | Notice::QrExhausted | Notice::PairFailed => {
            Some(Drive::LoggedOut)
        }
        Notice::Banned(expire) => Some(Drive::Stopped(ban_reason(expire))),
        Notice::Outdated => Some(Drive::Stopped(
            "this WhatsApp client is out of date".to_owned(),
        )),
        Notice::Refused(reason) => Some(Drive::Stopped(reason)),
        Notice::PairCode(_) | Notice::RefreshCode => None,
    }
}

fn ban_reason(expire: Duration) -> String {
    let minutes = expire.as_secs().div_ceil(60);
    format!("WhatsApp temporarily banned this account for about {minutes} minutes")
}

/// Sleeps `delay`, or returns early when `stop` is set. `true` means stop.
async fn pause(stop: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    if *stop.borrow() {
        return true;
    }
    tokio::select! {
        result = stop.wait_for(|stop| *stop) => {
            let _ = result;
            true
        }
        () = tokio::time::sleep(delay) => false,
    }
}

fn publish(status: &watch::Sender<LinkState>, paths: &Paths, state: LinkState) {
    let snapshot = Snapshot {
        linked: state.linked(),
        connected: state.connected(),
        number: state.number().map(str::to_owned),
        detail: state.message(),
    };
    let _ = status.send(state);
    if let Err(error) = state::write(paths, &snapshot) {
        tracing::warn!("couldn't record the connection state: {error}");
    }
}

fn notice_of(event: &Event, client: &Arc<Client>) -> Option<Notice> {
    Some(match event {
        Event::PairingQrCode(qr) => Notice::Qr(qr.code.clone()),
        Event::PairingCode(code) => Notice::PairCode(code.code.clone()),
        Event::PairingCodeRefresh(_) => Notice::RefreshCode,
        Event::PairingCodeError(_) | Event::PairError(_) => Notice::PairFailed,
        Event::PairingQrCodesExhausted(_) => Notice::QrExhausted,
        Event::PairSuccess(paired) => Notice::Paired(paired.id.user.to_string()),
        Event::Connected(_) => Notice::Connected(number_of(client)),
        Event::Disconnected(_) => Notice::Disconnected,
        Event::LoggedOut(_) => Notice::LoggedOut,
        Event::StreamReplaced(_) => Notice::Replaced,
        Event::TemporaryBan(ban) => Notice::Banned(ban.expire),
        Event::ClientOutdated(_) => Notice::Outdated,
        Event::ConnectFailure(failure) => connect_failure(failure.reason),
        _ => return None,
    })
}

fn connect_failure(reason: ConnectFailureReason) -> Notice {
    if reason.is_logged_out() {
        Notice::LoggedOut
    } else if reason.should_reconnect() {
        Notice::Retrying
    } else {
        Notice::Refused(refusal(reason))
    }
}

fn refusal(reason: ConnectFailureReason) -> String {
    match reason {
        ConnectFailureReason::Generic => "WhatsApp refused the connection".to_owned(),
        ConnectFailureReason::TempBanned => "WhatsApp temporarily banned this account".to_owned(),
        ConnectFailureReason::ClientOutdated | ConnectFailureReason::ClientUnknown => {
            "this WhatsApp client is out of date".to_owned()
        }
        ConnectFailureReason::BadUserAgent => "WhatsApp rejected this client".to_owned(),
        ConnectFailureReason::Unknown(code) => {
            format!("WhatsApp refused the connection (code {code})")
        }
        other => format!("WhatsApp refused the connection ({other:?})"),
    }
}

fn number_of(client: &Client) -> Option<String> {
    client.pn().map(|jid| jid.user.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_tool_waits_while_whatsapp_is_connecting() {
        let (sender, status) = watch::channel(LinkState::Connecting { number: None });
        let waiting =
            tokio::spawn(async move { wait_for_link(&status, Duration::from_secs(2)).await });
        tokio::time::sleep(Duration::from_millis(40)).await;
        sender.send(LinkState::Connected { number: None }).unwrap();
        assert_eq!(waiting.await.unwrap(), LinkWait::Ready);
    }

    #[tokio::test]
    async fn a_tool_stops_waiting_when_the_socket_stays_down() {
        let (_sender, status) = watch::channel(LinkState::Connecting { number: None });
        let started = tokio::time::Instant::now();
        let waited = wait_for_link(&status, Duration::from_millis(80)).await;
        assert_eq!(waited, LinkWait::StillConnecting);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn a_stopped_or_logged_out_client_is_not_waited_on() {
        let (_sender, stopped) = watch::channel(LinkState::Stopped {
            linked: true,
            number: None,
            reason: "stopped".to_owned(),
        });
        assert_eq!(
            wait_for_link(&stopped, Duration::from_secs(15)).await,
            LinkWait::Unavailable
        );
        let (_sender, logged_out) = watch::channel(LinkState::LoggedOut);
        assert_eq!(
            wait_for_link(&logged_out, Duration::from_secs(15)).await,
            LinkWait::Unavailable
        );
    }
}
