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
    WAPatchName, async_trait,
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

/// The capture tasks for one process.
#[derive(Clone)]
pub struct Inbox {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    changes: mpsc::UnboundedSender<Change>,
    imports: Arc<Notify>,
    stop: watch::Sender<bool>,
    own: Arc<RwLock<String>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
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
        });
        let inbox = Self { inner };
        let tasks = vec![
            tokio::spawn(write(store.clone(), incoming, stopped.clone())),
            tokio::spawn(import(
                store.clone(),
                history,
                own,
                imports,
                stopped.clone(),
            )),
            tokio::spawn(sweep(store, stopped)),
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

    /// Group names, and one replay of the address book if this device has never finished one.
    pub fn on_connected(&self, client: Arc<Client>) {
        let inbox = self.clone();
        tokio::spawn(async move {
            match client.groups().list_participating().await {
                Ok(groups) => {
                    for group in groups {
                        let Some(name) = group.subject.filter(|name| !name.trim().is_empty())
                        else {
                            continue;
                        };
                        let _ = inbox.inner.changes.send(Change::GroupName {
                            jid: group.id.to_non_ad().to_string(),
                            name,
                        });
                    }
                }
                Err(error) => tracing::warn!("couldn't list groups: {error}"),
            }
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
                }
                Ok(_) => tracing::warn!("the contact sync didn't finish"),
                Err(error) => tracing::warn!("couldn't sync contacts: {error}"),
            }
        });
    }

    /// What is kept, including whether a history import is still running.
    pub async fn kept(&self) -> whatsapp_rust::wacore::store::error::Result<Kept> {
        self.inner.store.kept().await
    }

    /// Stops the tasks and waits for them to finish what they have already taken.
    pub async fn shutdown(&self) {
        let _ = self.inner.stop.send(true);
        let tasks =
            std::mem::take(&mut *self.tasks().lock().unwrap_or_else(PoisonError::into_inner));
        for task in tasks {
            let _ = task.await;
        }
    }

    fn tasks(&self) -> &Mutex<Vec<JoinHandle<()>>> {
        &self.inner.tasks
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
