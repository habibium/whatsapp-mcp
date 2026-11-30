//! Live messages, contacts and history chunks, written off the receive path.
//!
//! A history chunk is committed before this returns it to WhatsApp. The import then runs beside
//! the socket, and a restart finishes whatever was held.

use std::{
    error::Error,
    sync::{Arc, Mutex, PoisonError, RwLock},
};

use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
    time::{Duration, sleep},
};
use whatsapp_core::{
    contacts::saved_contact,
    device::HistoryRequest,
    message::{Chat, Live, Reaction, chat_of_jid, read_live},
};
use whatsapp_rust::{
    Client, HistorySyncAdmission, HistorySyncCaptureHook, HistorySyncDecision, HistorySyncMetadata,
    Reachability, WAPatchName, async_trait,
    prelude::{BotBuilder, Event, EventHandler, EventInterest, EventKind, Jid},
    wacore::stanza::groups::GroupNotificationAction,
};
use whatsapp_rust_sqlite_storage::SqliteDatabase;

use crate::store::{Change, Incoming, Kept, Sent, Store};

/// The name shown on the phone under Linked devices.
pub const DEVICE_NAME: &str = "whatsapp-mcp";

const RETRY: Duration = Duration::from_secs(30);
const SWEEP: Duration = Duration::from_secs(60);
const CONTACTS_SYNCED: &str = "contacts_synced";
const READY_TRIES: u32 = 5;

/// The capture tasks for one process.
#[derive(Clone)]
pub struct Inbox {
    inner: Arc<Inner>,
}

struct NamedTask {
    name: &'static str,
    handle: JoinHandle<()>,
}

struct Inner {
    store: Store,
    changes: mpsc::UnboundedSender<Change>,
    imports: Arc<Notify>,
    stop: watch::Sender<bool>,
    own: Arc<RwLock<String>>,
    tasks: Mutex<Vec<NamedTask>>,
    /// Presence, the group list and the contact replay. Each one holds a client.
    live: Mutex<Vec<NamedTask>>,
}

impl Inbox {
    /// Starts the writer, the importer and the sweep. `number` is the owner's, when it is known.
    #[must_use]
    pub fn start(database: &SqliteDatabase, history: HistoryRequest, number: Option<&str>) -> Self {
        let (changes, incoming) = mpsc::unbounded_channel();
        let (stop, stopped) = watch::channel(false);
        let store = Store::new(database);
        let imports = Arc::new(Notify::new());
        let own = Arc::new(RwLock::new(number.map_or_default(own_jid)));
        let inner = Arc::new(Inner {
            store: store.clone(),
            changes,
            imports: Arc::clone(&imports),
            stop,
            own: Arc::clone(&own),
            tasks: Mutex::new(Vec::new()),
            live: Mutex::new(Vec::new()),
        });
        let inbox = Self { inner };
        let tasks = vec![
            named(
                "writer",
                tokio::spawn(write(store.clone(), incoming, stopped.clone())),
            ),
            named(
                "importer",
                tokio::spawn(import(
                    store.clone(),
                    history,
                    own,
                    imports,
                    stopped.clone(),
                )),
            ),
            named("sweep", tokio::spawn(sweep(store, stopped))),
        ];
        *inbox.tasks().lock().unwrap_or_else(PoisonError::into_inner) = tasks;
        inbox
    }

    /// History capture, and the events that name messages, contacts and groups.
    pub fn install<B, T, H, R>(&self, builder: BotBuilder<B, T, H, R>) -> BotBuilder<B, T, H, R> {
        let hook = Hook {
            store: self.inner.store.clone(),
            imports: Arc::clone(&self.inner.imports),
        };
        let feed = Feed {
            changes: self.inner.changes.clone(),
        };
        builder
            .with_history_sync_admission(Admit)
            .with_history_sync_capture_hook(hook)
            .with_event_handler(feed)
    }

    /// The owner's number, for messages this device sent and for history that quotes them.
    pub fn set_number(&self, number: &str) {
        *self
            .inner
            .own
            .write()
            .unwrap_or_else(PoisonError::into_inner) = own_jid(number);
    }

    /// Keeps a message this device sent, once WhatsApp has acknowledged it.
    pub fn sent(&self, sent: Sent) {
        let _ = self.inner.changes.send(Change::Sent(sent));
    }

    /// Keeps the user's own reaction.
    pub fn reacted(&self, chat: Chat, message_id: String, emoji: String) {
        let _ = self.inner.changes.send(Change::Incoming(Incoming {
            chat,
            lids: Vec::new(),
            live: Live::Reacted {
                message_id,
                reaction: Reaction {
                    sender_jid: String::new(),
                    sender_number: None,
                    from_me: true,
                    emoji,
                },
            },
        }));
    }

    /// Keeps an edit of the user's own message.
    pub fn edited(&self, chat: Chat, message_id: String, text: String, mentions: Vec<String>) {
        let _ = self.inner.changes.send(Change::Incoming(Incoming {
            chat,
            lids: Vec::new(),
            live: Live::Edited {
                message_id,
                text: Some(text),
                mentions,
            },
        }));
    }

    /// Drops a message this device deleted.
    pub fn removed(&self, chat: Chat, message_id: String) {
        let _ = self
            .inner
            .changes
            .send(Change::Removed { chat, message_id });
    }

    /// Marks the account unavailable. The task is dropped when the client stops.
    pub fn mark_unavailable(&self, client: Arc<Client>) {
        self.track(
            "presence",
            tokio::spawn(async move {
                if let Err(error) = client.presence().set_unavailable().await {
                    tracing::debug!("couldn't mark the account unavailable: {error}");
                }
            }),
        );
    }

    /// Group names, and one replay of the address book if this device has never finished one.
    ///
    /// Both wait until the socket can send, then retry with backoff. The task is aborted on
    /// shutdown so it cannot keep the client, and the store, alive.
    pub fn on_connected(&self, client: Arc<Client>) {
        let inbox = self.clone();
        self.track(
            "catch-up",
            tokio::spawn(async move {
                catch_up(inbox, client).await;
            }),
        );
    }

    /// What is kept, including whether a history import is still running.
    pub async fn kept(&self) -> whatsapp_rust::wacore::store::error::Result<Kept> {
        self.inner.store.kept().await
    }

    /// Drops every task that holds a client. The store cannot release while one of them is alive.
    pub async fn abort_live(&self) {
        loop {
            let tasks =
                std::mem::take(&mut *self.live().lock().unwrap_or_else(PoisonError::into_inner));
            if tasks.is_empty() {
                break;
            }
            log_running("client tasks still running", &tasks);
            for task in &tasks {
                task.handle.abort();
            }
            for task in tasks {
                let _ = task.handle.await;
            }
        }
    }

    /// Stops the writer, the importer and the sweep, and waits until they have let go of the database.
    pub async fn stop_workers(&self) {
        let _ = self.inner.stop.send(true);
        let tasks =
            std::mem::take(&mut *self.tasks().lock().unwrap_or_else(PoisonError::into_inner));
        log_running("database tasks still running", &tasks);
        for task in tasks {
            let _ = task.handle.await;
        }
    }

    /// Stops the client-holding tasks and the database tasks. A second call does nothing.
    pub async fn shutdown(&self) {
        // Signal first, so a task in its backoff drops the client before the abort.
        let _ = self.inner.stop.send(true);
        self.abort_live().await;
        self.stop_workers().await;
    }

    fn tasks(&self) -> &Mutex<Vec<NamedTask>> {
        &self.inner.tasks
    }

    fn live(&self) -> &Mutex<Vec<NamedTask>> {
        &self.inner.live
    }

    fn track(&self, name: &'static str, task: JoinHandle<()>) {
        if stopping(self) {
            task.abort();
        }
        self.live()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(NamedTask { name, handle: task });
    }
}

const fn named(name: &'static str, handle: JoinHandle<()>) -> NamedTask {
    NamedTask { name, handle }
}

fn log_running(step: &str, tasks: &[NamedTask]) {
    if !crate::logging::debug_shutdown() {
        return;
    }
    let running: Vec<&str> = tasks
        .iter()
        .filter(|task| !task.handle.is_finished())
        .map(|task| task.name)
        .collect();
    let listed = if running.is_empty() {
        "none".to_owned()
    } else {
        running.join(", ")
    };
    tracing::info!("shutdown: {step}: {listed}");
}

/// Lists groups and replays the address book once the client can actually send.
async fn catch_up(inbox: Inbox, client: Arc<Client>) {
    if !until_ready(&inbox, &client).await {
        return;
    }
    list_groups(&inbox, &client).await;
    sync_contacts(&inbox, &client).await;
}

async fn until_ready(inbox: &Inbox, client: &Client) -> bool {
    for _ in 0..READY_TRIES {
        if stopping(inbox) {
            return false;
        }
        match client.wait_until_reachable().await {
            Reachability::Reachable => return true,
            Reachability::Paused | Reachability::Unsupervised | Reachability::Reconnecting => {
                if !linger(inbox, Duration::from_secs(1)).await {
                    return false;
                }
            }
            _ => return false,
        }
    }
    false
}

async fn list_groups(inbox: &Inbox, client: &Client) {
    let mut delay = Duration::from_secs(1);
    for attempt in 0..READY_TRIES {
        if stopping(inbox) {
            return;
        }
        match client.groups().list_participating().await {
            Ok(groups) => {
                for group in groups {
                    let Some(name) = group.subject.filter(|name| !name.trim().is_empty()) else {
                        continue;
                    };
                    let _ = inbox.inner.changes.send(Change::GroupName {
                        jid: group.id.to_non_ad().to_string(),
                        name,
                    });
                }
                return;
            }
            Err(error) if attempt + 1 == READY_TRIES => {
                tracing::warn!("couldn't list groups: {error}");
                return;
            }
            Err(error) => tracing::debug!("couldn't list groups, retrying: {error}"),
        }
        if !linger(inbox, delay).await {
            return;
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

/// One address-book replay, recorded only when that collection actually synced.
///
/// Later connections keep asking for decode keys the phone withheld and apply the sync when they arrive.
async fn sync_contacts(inbox: &Inbox, client: &Client) {
    if inbox
        .inner
        .store
        .meta(CONTACTS_SYNCED.to_owned())
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return;
    }
    let mut delay = Duration::from_secs(1);
    for attempt in 0..READY_TRIES {
        if stopping(inbox) {
            return;
        }
        match client
            .resync_app_state_collection(WAPatchName::CriticalUnblockLow)
            .await
        {
            Ok(report) if report.synced.contains(&WAPatchName::CriticalUnblockLow) => {
                if let Err(error) = inbox
                    .inner
                    .store
                    .set_meta(CONTACTS_SYNCED.to_owned(), "1".to_owned())
                    .await
                {
                    tracing::warn!("couldn't record the contact sync: {error}");
                }
                return;
            }
            Ok(_) if attempt + 1 == READY_TRIES => {
                tracing::warn!("the contact sync didn't finish");
                return;
            }
            Ok(_) => tracing::debug!("the contact sync didn't finish, retrying"),
            Err(error) if attempt + 1 == READY_TRIES => {
                tracing::warn!("couldn't sync contacts: {error}");
                return;
            }
            Err(error) => tracing::debug!("couldn't sync contacts, retrying: {error}"),
        }
        if !linger(inbox, delay).await {
            return;
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

fn stopping(inbox: &Inbox) -> bool {
    *inbox.inner.stop.borrow()
}

/// `false` when shutdown won the race with the delay.
async fn linger(inbox: &Inbox, delay: Duration) -> bool {
    let mut stop = inbox.inner.stop.subscribe();
    if *stop.borrow() {
        return false;
    }
    tokio::select! {
        result = stop.wait_for(|stop| *stop) => {
            let _ = result;
            false
        }
        () = sleep(delay) => true,
    }
}

fn own_jid(number: &str) -> String {
    format!("{number}@s.whatsapp.net")
}

/// One line, rewritten in place while a login waits.
#[must_use]
pub fn progress_line(messages: u64, progress: Option<u32>) -> String {
    let messages = with_commas(messages);
    progress.map_or_else(
        || format!("Importing history: {messages} messages"),
        |progress| format!("Importing history: {messages} messages, {progress}%"),
    )
}

fn with_commas(mut value: u64) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    let mut parts = Vec::new();
    while value > 0 {
        let chunk = value % 1000;
        value /= 1000;
        if value > 0 {
            parts.push(format!("{chunk:03}"));
        } else {
            parts.push(chunk.to_string());
        }
    }
    parts.reverse();
    parts.join(",")
}

struct Admit;

impl HistorySyncAdmission for Admit {
    fn decide(&self, _metadata: &HistorySyncMetadata<'_>) -> HistorySyncDecision {
        HistorySyncDecision::Accept
    }
}

struct Hook {
    store: Store,
    imports: Arc<Notify>,
}

#[async_trait]
impl HistorySyncCaptureHook for Hook {
    async fn on_history_sync(
        &self,
        _client: Arc<Client>,
        message_id: &str,
        sync_type: Option<whatsapp_rust::prelude::wa::message::HistorySyncType>,
        compressed: &[u8],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        use whatsapp_rust::prelude::wa::message::HistorySyncType;
        let holds_messages = matches!(
            sync_type,
            Some(
                HistorySyncType::INITIAL_BOOTSTRAP
                    | HistorySyncType::FULL
                    | HistorySyncType::RECENT
                    | HistorySyncType::ON_DEMAND
            )
        );
        if !holds_messages {
            return Ok(());
        }
        self.store
            .hold_chunk(message_id.to_owned(), compressed.to_vec())
            .await
            .map_err(|error| -> Box<dyn Error + Send + Sync> { Box::new(error) })?;
        self.imports.notify_one();
        Ok(())
    }
}

struct Feed {
    changes: mpsc::UnboundedSender<Change>,
}

impl Feed {
    fn send(&self, change: Change) {
        let _ = self.changes.send(change);
    }
}

impl EventHandler for Feed {
    fn handle_event(&self, event: Arc<Event>) {
        match &*event {
            Event::Messages(batch) => {
                for message in batch.messages.iter() {
                    if let Some(change) = incoming_of(message) {
                        self.send(change);
                    }
                }
            }
            Event::ContactUpdate(update) => {
                let jid = update.jid.to_non_ad();
                self.send(Change::Contact(saved_contact(&jid, &update.action)));
            }
            Event::ContactRemoved(removed) => {
                self.send(Change::ContactRemoved {
                    jid: removed.jid.to_non_ad().to_string(),
                });
            }
            Event::BusinessStatusUpdate(update) => {
                if let Some(name) = update.verified_name.clone() {
                    self.send(Change::BusinessName {
                        jid: update.jid.to_non_ad().to_string(),
                        name,
                    });
                }
            }
            Event::GroupUpdate(update) => {
                if let GroupNotificationAction::Subject { subject, .. } = update.action.as_ref() {
                    self.send(Change::GroupName {
                        jid: update.group_jid.to_non_ad().to_string(),
                        name: subject.clone(),
                    });
                }
                if let (Some(participant), Some(phone)) =
                    (&update.participant, &update.participant_pn)
                    && let Some((lid, phone)) = lid_phone(participant, phone)
                {
                    self.send(Change::Lid { lid, phone });
                }
            }
            Event::DeleteChatUpdate(update) => {
                if let Some(chat) = chat_of_jid(&update.jid) {
                    self.send(Change::ChatCleared { chat });
                }
            }
            Event::ClearChatUpdate(update) => {
                if let Some(chat) = chat_of_jid(&update.jid) {
                    self.send(Change::ChatCleared { chat });
                }
            }
            Event::DeleteMessageForMeUpdate(update) => {
                if let Some(chat) = chat_of_jid(&update.chat_jid) {
                    self.send(Change::Removed {
                        chat,
                        message_id: update.message_id.clone(),
                    });
                }
            }
            _ => {}
        }
    }

    fn interest(&self) -> EventInterest {
        EventInterest::of(&[
            EventKind::Messages,
            EventKind::ContactUpdate,
            EventKind::ContactRemoved,
            EventKind::BusinessStatusUpdate,
            EventKind::GroupUpdate,
            EventKind::DeleteChatUpdate,
            EventKind::ClearChatUpdate,
            EventKind::DeleteMessageForMeUpdate,
        ])
    }
}

/// A live message as a store change. View-once and bookkeeping carry nothing to keep.
pub fn incoming_of(
    message: &whatsapp_rust::wacore::types::events::InboundMessage,
) -> Option<Change> {
    let (chat, live) = read_live(message)?;
    let lids = lids_of(&message.info.source);
    Some(Change::Incoming(Incoming { chat, live, lids }))
}

fn lids_of(source: &whatsapp_rust::wacore::types::message::MessageSource) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if let Some(alt) = source.sender_alt.as_ref()
        && let Some(pair) = lid_phone(&source.sender, alt)
    {
        pairs.push(pair);
    }
    if let Some(alt) = source.recipient_alt.as_ref()
        && let Some(pair) = lid_phone(&source.chat, alt)
    {
        pairs.push(pair);
    }
    pairs
}

fn lid_phone(left: &Jid, right: &Jid) -> Option<(String, String)> {
    let left = left.to_non_ad();
    let right = right.to_non_ad();
    if left.server.is_lid_family() && right.server.is_pn_family() {
        Some((left.user.to_string(), right.user.to_string()))
    } else if left.server.is_pn_family() && right.server.is_lid_family() {
        Some((right.user.to_string(), left.user.to_string()))
    } else {
        None
    }
}

async fn write(
    store: Store,
    mut incoming: mpsc::UnboundedReceiver<Change>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            result = stop.changed() => {
                if result.is_err() || *stop.borrow() {
                    while let Ok(change) = incoming.try_recv() {
                        apply(&store, change).await;
                    }
                    return;
                }
            }
            change = incoming.recv() => {
                let Some(change) = change else { return };
                apply(&store, change).await;
            }
        }
    }
}

async fn apply(store: &Store, change: Change) {
    if let Err(error) = store.apply(change).await {
        tracing::warn!("couldn't keep a WhatsApp message: {error}");
    }
}

async fn import(
    store: Store,
    history: HistoryRequest,
    own: Arc<RwLock<String>>,
    imports: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        if *stop.borrow() {
            return;
        }
        let current = own.read().unwrap_or_else(PoisonError::into_inner).clone();
        match store.import_one(history, current).await {
            Ok(true) => imports.notify_waiters(),
            Ok(false) => {
                tokio::select! {
                    () = imports.notified() => {}
                    result = stop.changed() => {
                        if result.is_err() || *stop.borrow() {
                            return;
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!("couldn't import a history chunk: {error}");
                tokio::select! {
                    () = sleep(RETRY) => {}
                    result = stop.changed() => {
                        if result.is_err() || *stop.borrow() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

async fn sweep(store: Store, mut stop: watch::Receiver<bool>) {
    loop {
        if let Err(error) = store.sweep(chrono::Utc::now()).await {
            tracing::warn!("couldn't sweep disappearing messages: {error}");
        }
        tokio::select! {
            () = sleep(SWEEP) => {}
            result = stop.changed() => {
                if result.is_err() || *stop.borrow() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use whatsapp_rust::{
        prelude::wa,
        protobuf::MessageField,
        wacore::{
            time::Timestamp,
            types::{events::InboundMessage, message::MessageInfo},
        },
    };

    use super::*;

    #[test]
    fn progress_reads_as_one_line() {
        assert_eq!(
            progress_line(4210, Some(35)),
            "Importing history: 4,210 messages, 35%"
        );
        assert_eq!(progress_line(0, None), "Importing history: 0 messages");
    }

    fn inbound(message: wa::Message) -> InboundMessage {
        let mut info = MessageInfo::default();
        info.source.chat = "8801700000001@s.whatsapp.net".parse().unwrap();
        info.source.sender = info.source.chat.clone();
        info.timestamp = Timestamp::from_secs(1_700_000_000).unwrap();
        info.id = "V1".into();
        InboundMessage::builder()
            .message(Arc::new(message))
            .info(Arc::new(info))
            .build()
    }

    #[test]
    fn a_view_once_message_is_dropped() {
        let mut image = wa::message::ImageMessage::default();
        image.caption = Some("once".to_owned());
        image.view_once = Some(true);
        let mut once = wa::Message::default();
        once.image_message = MessageField::some(image);
        assert!(incoming_of(&inbound(once)).is_none());

        let mut text = wa::Message::default();
        text.conversation = Some("kept".to_owned());
        assert!(incoming_of(&inbound(text)).is_some());
    }
}
