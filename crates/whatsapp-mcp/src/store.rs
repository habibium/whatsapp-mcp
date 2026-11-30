//! Chats, contacts, messages and history chunks in the shared SQLite file.

use chrono::{DateTime, TimeDelta, Utc};
use diesel::{
    Connection as _, OptionalExtension as _, RunQueryDsl as _, sql_query,
    sql_types::{BigInt, Binary, Integer, Nullable, Text},
    sqlite::SqliteConnection,
};
use whatsapp_core::{
    contacts::ContactRecord,
    device::HistoryRequest,
    history::{self, Deferred, Imported},
    media::MediaRef,
    message::{Chat, Kind, Live, Reaction, Record},
};
use whatsapp_rust::wacore::store::error::{Result as StoreResult, StoreError};
use whatsapp_rust_sqlite_storage::{SharedSqlite, SqliteDatabase};

/// How many messages, chats and contacts are kept, and where a history import stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    /// Messages stored.
    pub messages: u64,
    /// Chats stored.
    pub chats: u64,
    /// Contacts stored.
    pub contacts: u64,
    /// When the oldest kept message was sent.
    pub oldest: Option<DateTime<Utc>>,
    /// From 0 to 100, how far the phone said the history sync had got.
    pub progress: Option<u32>,
    /// Chunks held and not yet imported.
    pub chunks: u64,
    /// When the latest chunk was saved, in milliseconds.
    pub last_chunk_at: Option<i64>,
}

impl Kept {
    /// A chunk is waiting, so an import is in progress.
    #[must_use]
    pub const fn import_running(&self) -> bool {
        self.chunks > 0
    }
}

/// A live message, plus any LID to phone number it carried.
pub struct Incoming {
    /// The chat it belongs to.
    pub chat: Chat,
    /// What it does there.
    pub live: Live,
    /// LID and phone number pairs learned from the message.
    pub lids: Vec<(String, String)>,
}

/// A message this device sent, once WhatsApp has acknowledged it.
pub struct Sent {
    /// The chat it was sent to.
    pub chat: Chat,
    /// WhatsApp's id for it.
    pub message_id: String,
    /// The owner's jid.
    pub sender_jid: String,
    /// The text, or a caption.
    pub text: String,
    /// The id of the message this one answers.
    pub reply_to: Option<String>,
    /// Who it tags.
    pub mentions: Vec<String>,
    /// When it was sent.
    pub at: DateTime<Utc>,
    /// What kind of message it is.
    pub kind: Kind,
    /// A document's file name.
    pub file_name: Option<String>,
    /// Where to fetch the file from later.
    pub media: Option<Box<MediaRef>>,
}

/// Sends already counted in the rolling minute and the rolling day.
#[derive(Clone, Copy, Debug, Default)]
pub struct SendCounts {
    /// When the latest counted send was, in milliseconds.
    pub last_ms: Option<i64>,
    /// Sends in the last 60 seconds.
    pub minute_count: u32,
    /// The oldest of those, in milliseconds.
    pub minute_oldest_ms: Option<i64>,
    /// Sends in the last 24 hours.
    pub day_count: u32,
    /// The oldest of those, in milliseconds.
    pub day_oldest_ms: Option<i64>,
}

/// A kept message a send or an edit needs to find.
#[derive(Clone, Debug)]
pub struct KeptMessage {
    /// WhatsApp's id.
    pub message_id: String,
    /// The chat jid it is stored under.
    pub chat_jid: String,
    /// Whether the account itself wrote it.
    pub from_me: bool,
    /// Who wrote it.
    pub sender_jid: String,
    /// Its text.
    pub body: Option<String>,
    /// When it was sent, in milliseconds.
    pub sent_at_ms: i64,
}

/// The name and number a confirmation dialog shows.
#[derive(Clone, Debug)]
pub struct ChatFace {
    /// A saved name, or a group's name.
    pub name: Option<String>,
    /// A phone number, for a direct chat.
    pub number: Option<String>,
}

/// An incoming message this device has not sent a read receipt for.
#[derive(Clone, Debug)]
pub struct Unread {
    /// WhatsApp's id.
    pub message_id: String,
    /// Who wrote it.
    pub sender_jid: String,
}

/// One change to apply.
pub enum Change {
    /// A live message, edit, reaction or deletion.
    Incoming(Incoming),
    /// An address-book contact.
    Contact(ContactRecord),
    /// A contact removed from the address book.
    ContactRemoved {
        /// As WhatsApp addressed them.
        jid: String,
    },
    /// A business name.
    BusinessName {
        /// As WhatsApp addressed the business.
        jid: String,
        /// The name.
        name: String,
    },
    /// A group's subject.
    GroupName {
        /// The group's jid.
        jid: String,
        /// The subject.
        name: String,
    },
    /// A message this device sent, once WhatsApp has acknowledged it.
    Sent(Sent),
    /// One message deleted.
    Removed {
        /// The chat it was in.
        chat: Chat,
        /// WhatsApp's id for it.
        message_id: String,
    },
    /// Every message of a chat deleted.
    ChatCleared {
        /// The chat.
        chat: Chat,
    },
    /// A LID learned beside its phone number.
    Lid {
        /// The LID's user part.
        lid: String,
        /// The phone number.
        phone: String,
    },
}

/// The message tables, on the store's pool.
#[derive(Clone)]
pub struct Store {
    shared: SharedSqlite,
}

impl Store {
    /// The tables in `database`.
    #[must_use]
    pub fn new(database: &SqliteDatabase) -> Self {
        Self {
            shared: database.shared(),
        }
    }

    /// Applies `change` in one transaction.
    pub async fn apply(&self, change: Change) -> StoreResult<()> {
        self.write(move |connection| {
            connection
                .transaction(|connection| apply(connection, &change))
                .map_err(db)
        })
        .await
    }

    /// Saves a history chunk and the time it arrived. A repeat of the same id is kept once.
    pub async fn hold_chunk(&self, message_id: String, bytes: Vec<u8>) -> StoreResult<()> {
        let received_at = Utc::now().timestamp_millis();
        self.write(move |connection| {
            connection
                .transaction(|connection| hold(connection, &message_id, &bytes, received_at))
                .map_err(db)
        })
        .await
    }

    /// Imports the oldest held chunk. `Ok(false)` when none is waiting.
    ///
    /// A chunk that cannot be parsed is dropped. A database error leaves the chunk to be tried
    /// again.
    pub async fn import_one(&self, history: HistoryRequest, own: String) -> StoreResult<bool> {
        let Some(chunk) = self.oldest_chunk().await? else {
            return Ok(false);
        };
        let since = history_since(history, Utc::now());
        let id = chunk.message_id;
        let bytes = chunk.bytes;
        let parsed = tokio::task::spawn_blocking(move || history::parse(&bytes, since, &own))
            .await
            .map_err(|error| StoreError::Database(Box::new(error)))?;
        match parsed {
            Ok(parsed) => {
                let id = id.clone();
                self.write(move |connection| {
                    connection
                        .transaction(|connection| commit_chunk(connection, &id, &parsed))
                        .map_err(db)
                })
                .await?;
            }
            Err(error) => {
                tracing::warn!("dropped a history chunk that didn't parse: {error}");
                self.delete_chunk(id).await?;
            }
        }
        Ok(true)
    }

    /// Deletes messages whose disappearing timer has ended, and fixes chat times.
    pub async fn sweep(&self, now: DateTime<Utc>) -> StoreResult<()> {
        let now = now.timestamp_millis();
        self.write(move |connection| {
            connection
                .transaction(|connection| sweep(connection, now))
                .map_err(db)
        })
        .await
    }

    /// Counts what is kept.
    pub async fn kept(&self) -> StoreResult<Kept> {
        self.read(|connection| kept(connection).map_err(db)).await
    }

    /// The value stored under `key`, if any.
    pub async fn meta(&self, key: String) -> StoreResult<Option<String>> {
        self.read(move |connection| meta(connection, &key).map_err(db))
            .await
    }

    /// Saves `value` under `key`.
    pub async fn set_meta(&self, key: String, value: String) -> StoreResult<()> {
        self.write(move |connection| set_meta(connection, &key, &value).map_err(db))
            .await
    }

    /// How many sends are inside the rolling minute and the rolling day, at `now_ms`.
    pub async fn send_counts(&self, now_ms: i64) -> StoreResult<SendCounts> {
        self.read(move |connection| send_counts(connection, now_ms).map_err(db))
            .await
    }

    /// Records one send at `at_ms`, and drops counts older than two days.
    pub async fn record_send(&self, at_ms: i64) -> StoreResult<()> {
        self.write(move |connection| record_send(connection, at_ms).map_err(db))
            .await
    }

    /// Spends `id` until `expires_at_ms`. True the first time, false when it was already spent.
    pub async fn spend_confirmation(
        &self,
        id: String,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> StoreResult<bool> {
        self.write(move |connection| {
            spend_confirmation(connection, &id, expires_at_ms, now_ms).map_err(db)
        })
        .await
    }

    /// A kept message with this id in one of `chats`.
    pub async fn find_message(
        &self,
        message_id: String,
        chats: Vec<String>,
    ) -> StoreResult<Option<KeptMessage>> {
        self.read(move |connection| find_message(connection, &message_id, &chats).map_err(db))
            .await
    }

    /// Group and direct jids a phone number's messages might be stored under.
    pub async fn chat_jids(&self, phone: String) -> StoreResult<Vec<String>> {
        self.read(move |connection| chat_jids(connection, &phone).map_err(db))
            .await
    }

    /// The name and number to show for a chat.
    pub async fn face(&self, jid: String, number: Option<String>) -> StoreResult<ChatFace> {
        self.read(move |connection| face(connection, &jid, number.as_deref()).map_err(db))
            .await
    }

    /// The newest incoming messages in `chat` this device has not receipted, up to 30.
    pub async fn unread(&self, chat: String) -> StoreResult<Vec<Unread>> {
        self.read(move |connection| unread(connection, &chat).map_err(db))
            .await
    }

    /// Marks `ids` in `chat` as receipted.
    pub async fn mark_read(&self, chat: String, ids: Vec<String>) -> StoreResult<()> {
        self.write(move |connection| mark_read(connection, &chat, &ids).map_err(db))
            .await
    }

    /// A contact's saved name, by phone number.
    pub async fn name_for(&self, phone: String) -> StoreResult<Option<String>> {
        self.read(move |connection| name_for(connection, &phone).map_err(db))
            .await
    }

    /// Groups stored from an earlier connection.
    pub async fn saved_groups(&self) -> StoreResult<Vec<(String, Option<String>)>> {
        self.read(|connection| saved_groups(connection).map_err(db))
            .await
    }

    async fn write<T, F>(&self, f: F) -> StoreResult<T>
    where
        F: FnOnce(&mut SqliteConnection) -> StoreResult<T> + Send + 'static,
        T: Send + 'static,
    {
        self.shared.run(f).await
    }

    pub async fn read<T, F>(&self, f: F) -> StoreResult<T>
    where
        F: FnOnce(&mut SqliteConnection) -> StoreResult<T> + Send + 'static,
        T: Send + 'static,
    {
        self.shared.read(f).await
    }

    async fn oldest_chunk(&self) -> StoreResult<Option<HeldChunk>> {
        self.read(|connection| oldest_chunk(connection).map_err(db))
            .await
    }

    async fn delete_chunk(&self, message_id: String) -> StoreResult<()> {
        self.write(move |connection| delete_chunk(connection, &message_id).map_err(db))
            .await
    }
}

/// Messages older than this are left out of an import. `None` keeps every age.
pub fn history_since(history: HistoryRequest, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match history {
        HistoryRequest::Days(days) => now.checked_sub_signed(TimeDelta::days(i64::from(days))),
        HistoryRequest::All | HistoryRequest::Off => None,
    }
}

struct HeldChunk {
    message_id: String,
    bytes: Vec<u8>,
}

fn db(error: diesel::result::Error) -> StoreError {
    StoreError::Database(Box::new(error))
}

fn json_db(error: serde_json::Error) -> diesel::result::Error {
    diesel::result::Error::QueryBuilderError(Box::new(error))
}

fn apply(connection: &mut SqliteConnection, change: &Change) -> Result<(), diesel::result::Error> {
    match change {
        Change::Incoming(incoming) => apply_incoming(connection, incoming),
        Change::Contact(contact) => save_contact(connection, contact),
        Change::ContactRemoved { jid } => remove_contact(connection, jid),
        Change::BusinessName { jid, name } => save_business_name(connection, jid, name),
        Change::GroupName { jid, name } => set_name(connection, jid, "group", name, true),
        Change::Sent(sent) => apply_sent(connection, sent),
        Change::Removed { chat, message_id } => {
            let jid = resolve_chat(connection, chat, None)?;
            remove_message(connection, &jid, message_id)
        }
        Change::ChatCleared { chat } => {
            let jid = resolve_chat(connection, chat, None)?;
            clear_chat(connection, &jid)
        }
        Change::Lid { lid, phone } => remember_lid(connection, lid, phone),
    }
}

fn apply_incoming(
    connection: &mut SqliteConnection,
    incoming: &Incoming,
) -> Result<(), diesel::result::Error> {
    for (lid, phone) in &incoming.lids {
        remember_lid(connection, lid, phone)?;
    }
    match &incoming.live {
        Live::Arrived {
            message_id,
            from_me,
            sent_at,
            expires_at,
            record,
        } => insert_record(
            connection,
            &incoming.chat,
            None,
            message_id,
            *from_me,
            *sent_at,
            *expires_at,
            record,
            false,
        )
        .map(|_| ()),
        Live::Edited {
            message_id,
            text,
            mentions,
        } => {
            let jid = resolve_chat(connection, &incoming.chat, None)?;
            edit_message(connection, &jid, message_id, text.as_deref(), mentions)
        }
        Live::Reacted {
            message_id,
            reaction,
        } => {
            let jid = resolve_chat(connection, &incoming.chat, None)?;
            let reaction = numbered(connection, &incoming.chat, reaction)?;
            react(connection, &jid, message_id, &reaction)
        }
        Live::Removed { message_id } => {
            let jid = resolve_chat(connection, &incoming.chat, None)?;
            remove_message(connection, &jid, message_id)
        }
    }
}

fn apply_sent(connection: &mut SqliteConnection, sent: &Sent) -> Result<(), diesel::result::Error> {
    let record = Record {
        sender_jid: sent.sender_jid.clone(),
        sender_number: None,
        sender_name: None,
        kind: sent.kind,
        text: Some(sent.text.clone()).filter(|text| !text.is_empty()),
        file_name: sent.file_name.clone(),
        reply_to: sent.reply_to.clone(),
        mentions: sent.mentions.clone(),
        edited: false,
        media: sent.media.clone(),
        reactions: Vec::new(),
    };
    insert_record(
        connection,
        &sent.chat,
        None,
        &sent.message_id,
        true,
        sent.at,
        None,
        &record,
        false,
    )
    .map(|_| ())
}

#[allow(
    clippy::too_many_arguments,
    reason = "one argument per column the insert decides"
)]
fn insert_record(
    connection: &mut SqliteConnection,
    chat: &Chat,
    lid: Option<&str>,
    message_id: &str,
    from_me: bool,
    sent_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    record: &Record,
    edited: bool,
) -> Result<usize, diesel::result::Error> {
    let jid = resolve_chat(connection, chat, lid)?;
    let kind = chat_kind(chat);
    touch_chat(connection, &jid, kind, sent_at.timestamp_millis())?;
    if !from_me && let Some(name) = record.sender_name.as_deref() {
        note_push_name(
            connection,
            &record.sender_jid,
            record.sender_number.as_deref(),
            name,
        )?;
        if kind == "contact" {
            set_name(connection, &jid, kind, name, false)?;
        }
    }
    if let Chat::Number(phone) = chat {
        ensure_phone(connection, phone)?;
    }
    let sender_number = if from_me {
        None
    } else if let Some(number) = record.sender_number.clone() {
        Some(number)
    } else {
        number_of_sender(connection, chat, &record.sender_jid)?
    };
    let mentions = serde_json::to_string(&record.mentions).map_err(json_db)?;
    let reactions = serde_json::to_string(&record.reactions).map_err(json_db)?;
    let media = record
        .media
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(json_db)?;
    sql_query(
        "INSERT INTO messages (
            chat_jid, message_id, from_me, sender_jid, sender_number, sender_push_name,
            sent_at, kind, body, file_name, reply_to, mentions, edited, reactions, media, expires_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT (chat_jid, message_id) DO NOTHING",
    )
    .bind::<Text, _>(&jid)
    .bind::<Text, _>(message_id)
    .bind::<Integer, _>(i32::from(from_me))
    .bind::<Text, _>(&record.sender_jid)
    .bind::<Nullable<Text>, _>(sender_number)
    .bind::<Nullable<Text>, _>(record.sender_name.clone())
    .bind::<BigInt, _>(sent_at.timestamp_millis())
    .bind::<Text, _>(kind_name(record.kind))
    .bind::<Nullable<Text>, _>(record.text.clone())
    .bind::<Nullable<Text>, _>(record.file_name.clone())
    .bind::<Nullable<Text>, _>(record.reply_to.clone())
    .bind::<Text, _>(mentions)
    .bind::<Integer, _>(i32::from(edited))
    .bind::<Text, _>(reactions)
    .bind::<Nullable<Text>, _>(media)
    .bind::<Nullable<BigInt>, _>(expires_at.map(|time| time.timestamp_millis()))
    .execute(connection)
}

fn number_of_sender(
    connection: &mut SqliteConnection,
    chat: &Chat,
    sender_jid: &str,
) -> Result<Option<String>, diesel::result::Error> {
    if let Some(lid) = sender_jid.strip_suffix("@lid") {
        return phone_of_lid(connection, lid);
    }
    match chat {
        Chat::Number(number) => Ok(Some(number.clone())),
        Chat::Lid(lid) => phone_of_lid(connection, lid),
        Chat::Group(_) => Ok(None),
    }
}

fn numbered(
    connection: &mut SqliteConnection,
    chat: &Chat,
    reaction: &Reaction,
) -> Result<Reaction, diesel::result::Error> {
    let mut reaction = reaction.clone();
    if reaction.sender_number.is_none() && !reaction.from_me {
        reaction.sender_number = number_of_sender(connection, chat, &reaction.sender_jid)?;
    }
    Ok(reaction)
}

fn edit_message(
    connection: &mut SqliteConnection,
    jid: &str,
    message_id: &str,
    text: Option<&str>,
    mentions: &[String],
) -> Result<(), diesel::result::Error> {
    let mentions = serde_json::to_string(mentions).map_err(json_db)?;
    sql_query(
        "UPDATE messages SET body = ?, mentions = ?, edited = 1
         WHERE chat_jid = ? AND message_id = ?",
    )
    .bind::<Nullable<Text>, _>(text.map(str::to_owned))
    .bind::<Text, _>(mentions)
    .bind::<Text, _>(jid)
    .bind::<Text, _>(message_id)
    .execute(connection)?;
    Ok(())
}

fn react(
    connection: &mut SqliteConnection,
    jid: &str,
    message_id: &str,
    reaction: &Reaction,
) -> Result<(), diesel::result::Error> {
    let Some(mut reactions) = load_reactions(connection, jid, message_id)? else {
        return Ok(());
    };
    whatsapp_core::message::apply_reaction(&mut reactions, reaction.clone());
    let reactions = serde_json::to_string(&reactions).map_err(json_db)?;
    sql_query("UPDATE messages SET reactions = ? WHERE chat_jid = ? AND message_id = ?")
        .bind::<Text, _>(reactions)
        .bind::<Text, _>(jid)
        .bind::<Text, _>(message_id)
        .execute(connection)?;
    Ok(())
}

fn load_reactions(
    connection: &mut SqliteConnection,
    jid: &str,
    message_id: &str,
) -> Result<Option<Vec<Reaction>>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        reactions: String,
    }
    let row = sql_query("SELECT reactions FROM messages WHERE chat_jid = ? AND message_id = ?")
        .bind::<Text, _>(jid)
        .bind::<Text, _>(message_id)
        .get_result::<Row>(connection)
        .optional()?;
    row.map(|row| serde_json::from_str(&row.reactions).map_err(json_db))
        .transpose()
}

fn remove_message(
    connection: &mut SqliteConnection,
    jid: &str,
    message_id: &str,
) -> Result<(), diesel::result::Error> {
    sql_query("DELETE FROM messages WHERE chat_jid = ? AND message_id = ?")
        .bind::<Text, _>(jid)
        .bind::<Text, _>(message_id)
        .execute(connection)?;
    refresh_chat(connection, jid)
}

fn clear_chat(connection: &mut SqliteConnection, jid: &str) -> Result<(), diesel::result::Error> {
    sql_query("DELETE FROM messages WHERE chat_jid = ?")
        .bind::<Text, _>(jid)
        .execute(connection)?;
    refresh_chat(connection, jid)
}

fn refresh_chat(connection: &mut SqliteConnection, jid: &str) -> Result<(), diesel::result::Error> {
    sql_query(
        "UPDATE chats SET last_message_at = (
            SELECT MAX(sent_at) FROM messages WHERE chat_jid = ?
        ) WHERE jid = ?",
    )
    .bind::<Text, _>(jid)
    .bind::<Text, _>(jid)
    .execute(connection)?;
    Ok(())
}

fn sweep(connection: &mut SqliteConnection, now: i64) -> Result<(), diesel::result::Error> {
    sql_query("DELETE FROM messages WHERE expires_at IS NOT NULL AND expires_at <= ?")
        .bind::<BigInt, _>(now)
        .execute(connection)?;
    sql_query(
        "UPDATE chats SET last_message_at = (
            SELECT MAX(sent_at) FROM messages WHERE messages.chat_jid = chats.jid
        )",
    )
    .execute(connection)?;
    Ok(())
}

fn save_contact(
    connection: &mut SqliteConnection,
    contact: &ContactRecord,
) -> Result<(), diesel::result::Error> {
    sql_query(
        "INSERT INTO contacts (jid, phone_number, lid, address_book_name, first_name)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (jid) DO UPDATE SET
            phone_number = COALESCE(excluded.phone_number, contacts.phone_number),
            lid = COALESCE(excluded.lid, contacts.lid),
            address_book_name = COALESCE(excluded.address_book_name, contacts.address_book_name),
            first_name = COALESCE(excluded.first_name, contacts.first_name)",
    )
    .bind::<Text, _>(&contact.jid)
    .bind::<Nullable<Text>, _>(contact.phone_number.clone())
    .bind::<Nullable<Text>, _>(contact.lid.clone())
    .bind::<Nullable<Text>, _>(contact.full_name.clone())
    .bind::<Nullable<Text>, _>(contact.first_name.clone())
    .execute(connection)?;
    if let (Some(lid), Some(phone)) = (&contact.lid, &contact.phone_number) {
        remember_lid(connection, lid, phone)?;
    }
    if let Some(phone) = &contact.phone_number
        && let Some(name) = contact
            .full_name
            .as_deref()
            .or(contact.first_name.as_deref())
    {
        set_name(connection, &phone_jid(phone), "contact", name, true)?;
    }
    Ok(())
}

fn remove_contact(
    connection: &mut SqliteConnection,
    jid: &str,
) -> Result<(), diesel::result::Error> {
    sql_query("UPDATE contacts SET address_book_name = NULL, first_name = NULL WHERE jid = ?")
        .bind::<Text, _>(jid)
        .execute(connection)?;
    sql_query(
        "DELETE FROM contacts WHERE jid = ?
         AND address_book_name IS NULL AND first_name IS NULL
         AND push_name IS NULL AND business_name IS NULL",
    )
    .bind::<Text, _>(jid)
    .execute(connection)?;
    Ok(())
}

fn save_business_name(
    connection: &mut SqliteConnection,
    jid: &str,
    name: &str,
) -> Result<(), diesel::result::Error> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(());
    }
    sql_query(
        "INSERT INTO contacts (jid, business_name) VALUES (?, ?)
         ON CONFLICT (jid) DO UPDATE SET business_name = excluded.business_name",
    )
    .bind::<Text, _>(jid)
    .bind::<Text, _>(name)
    .execute(connection)?;
    set_name(connection, jid, "contact", name, false)
}

fn note_push_name(
    connection: &mut SqliteConnection,
    sender_jid: &str,
    phone: Option<&str>,
    name: &str,
) -> Result<(), diesel::result::Error> {
    let name = name.trim();
    if sender_jid.is_empty() || name.is_empty() {
        return Ok(());
    }
    let lid = sender_jid.strip_suffix("@lid").map(str::to_owned);
    sql_query(
        "INSERT INTO contacts (jid, phone_number, lid, push_name) VALUES (?, ?, ?, ?)
         ON CONFLICT (jid) DO UPDATE SET
            push_name = excluded.push_name,
            phone_number = COALESCE(contacts.phone_number, excluded.phone_number),
            lid = COALESCE(contacts.lid, excluded.lid)",
    )
    .bind::<Text, _>(sender_jid)
    .bind::<Nullable<Text>, _>(phone.map(str::to_owned))
    .bind::<Nullable<Text>, _>(lid)
    .bind::<Text, _>(name)
    .execute(connection)?;
    Ok(())
}

fn ensure_phone(
    connection: &mut SqliteConnection,
    phone: &str,
) -> Result<(), diesel::result::Error> {
    sql_query(
        "INSERT INTO contacts (jid, phone_number) VALUES (?, ?)
         ON CONFLICT (jid) DO UPDATE SET
            phone_number = COALESCE(contacts.phone_number, excluded.phone_number)",
    )
    .bind::<Text, _>(phone_jid(phone))
    .bind::<Text, _>(phone)
    .execute(connection)?;
    Ok(())
}

fn remember_lid(
    connection: &mut SqliteConnection,
    lid: &str,
    phone: &str,
) -> Result<(), diesel::result::Error> {
    if lid.is_empty() || phone.is_empty() {
        return Ok(());
    }
    sql_query(
        "INSERT INTO lids (lid, phone_number) VALUES (?, ?)
         ON CONFLICT (lid) DO UPDATE SET phone_number = excluded.phone_number",
    )
    .bind::<Text, _>(lid)
    .bind::<Text, _>(phone)
    .execute(connection)?;
    let from = lid_jid(lid);
    let to = phone_jid(phone);
    sql_query(
        "UPDATE messages SET sender_number = ?
         WHERE sender_number IS NULL AND sender_jid = ?",
    )
    .bind::<Text, _>(phone)
    .bind::<Text, _>(&from)
    .execute(connection)?;
    sql_query(
        "DELETE FROM messages WHERE chat_jid = ? AND message_id IN (
            SELECT message_id FROM messages WHERE chat_jid = ?
        )",
    )
    .bind::<Text, _>(&from)
    .bind::<Text, _>(&to)
    .execute(connection)?;
    sql_query("UPDATE messages SET chat_jid = ? WHERE chat_jid = ?")
        .bind::<Text, _>(&to)
        .bind::<Text, _>(&from)
        .execute(connection)?;
    let moved = sql_query(
        "UPDATE chats SET jid = ?, kind = 'contact'
         WHERE jid = ? AND NOT EXISTS (SELECT 1 FROM chats WHERE jid = ?)",
    )
    .bind::<Text, _>(&to)
    .bind::<Text, _>(&from)
    .bind::<Text, _>(&to)
    .execute(connection)?;
    if moved == 0 {
        sql_query("DELETE FROM chats WHERE jid = ?")
            .bind::<Text, _>(&from)
            .execute(connection)?;
        refresh_chat(connection, &to)?;
    }
    sql_query("UPDATE contacts SET phone_number = ? WHERE lid = ? AND phone_number IS NULL")
        .bind::<Text, _>(phone)
        .bind::<Text, _>(lid)
        .execute(connection)?;
    Ok(())
}

fn resolve_chat(
    connection: &mut SqliteConnection,
    chat: &Chat,
    lid: Option<&str>,
) -> Result<String, diesel::result::Error> {
    if let (Chat::Number(phone), Some(lid)) = (chat, lid) {
        remember_lid(connection, lid, phone)?;
    }
    Ok(match chat {
        Chat::Group(id) => id.clone(),
        Chat::Number(phone) => phone_jid(phone),
        Chat::Lid(lid) => {
            phone_of_lid(connection, lid)?.map_or_else(|| lid_jid(lid), |phone| phone_jid(&phone))
        }
    })
}

fn phone_of_lid(
    connection: &mut SqliteConnection,
    lid: &str,
) -> Result<Option<String>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        phone_number: String,
    }
    Ok(sql_query("SELECT phone_number FROM lids WHERE lid = ?")
        .bind::<Text, _>(lid)
        .get_result::<Row>(connection)
        .optional()?
        .map(|row| row.phone_number))
}

fn touch_chat(
    connection: &mut SqliteConnection,
    jid: &str,
    kind: &str,
    sent_at: i64,
) -> Result<(), diesel::result::Error> {
    sql_query(
        "INSERT INTO chats (jid, kind, last_message_at) VALUES (?, ?, ?)
         ON CONFLICT (jid) DO UPDATE SET last_message_at = CASE
            WHEN chats.last_message_at IS NULL OR excluded.last_message_at > chats.last_message_at
            THEN excluded.last_message_at
            ELSE chats.last_message_at
         END",
    )
    .bind::<Text, _>(jid)
    .bind::<Text, _>(kind)
    .bind::<BigInt, _>(sent_at)
    .execute(connection)?;
    Ok(())
}

fn set_name(
    connection: &mut SqliteConnection,
    jid: &str,
    kind: &str,
    name: &str,
    overwrite: bool,
) -> Result<(), diesel::result::Error> {
    let name = name.trim();
    if jid.is_empty() || name.is_empty() {
        return Ok(());
    }
    sql_query(
        "INSERT INTO chats (jid, kind, name) VALUES (?, ?, ?)
         ON CONFLICT (jid) DO UPDATE SET name = CASE
            WHEN ? THEN excluded.name
            ELSE COALESCE(chats.name, excluded.name)
         END",
    )
    .bind::<Text, _>(jid)
    .bind::<Text, _>(kind)
    .bind::<Text, _>(name)
    .bind::<Integer, _>(i32::from(overwrite))
    .execute(connection)?;
    Ok(())
}

fn hold(
    connection: &mut SqliteConnection,
    message_id: &str,
    bytes: &[u8],
    received_at: i64,
) -> Result<(), diesel::result::Error> {
    sql_query(
        "INSERT INTO history_chunks (message_id, chunk, received_at) VALUES (?, ?, ?)
         ON CONFLICT (message_id) DO NOTHING",
    )
    .bind::<Text, _>(message_id)
    .bind::<Binary, _>(bytes)
    .bind::<BigInt, _>(received_at)
    .execute(connection)?;
    sql_query("UPDATE history_import SET last_chunk_at = ? WHERE id = 1")
        .bind::<BigInt, _>(received_at)
        .execute(connection)?;
    Ok(())
}

fn oldest_chunk(
    connection: &mut SqliteConnection,
) -> Result<Option<HeldChunk>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        message_id: String,
        #[diesel(sql_type = Binary)]
        chunk: Vec<u8>,
    }
    Ok(sql_query(
        "SELECT message_id, chunk FROM history_chunks ORDER BY received_at, message_id LIMIT 1",
    )
    .get_result::<Row>(connection)
    .optional()?
    .map(|row| HeldChunk {
        message_id: row.message_id,
        bytes: row.chunk,
    }))
}

fn delete_chunk(
    connection: &mut SqliteConnection,
    message_id: &str,
) -> Result<(), diesel::result::Error> {
    sql_query("DELETE FROM history_chunks WHERE message_id = ?")
        .bind::<Text, _>(message_id)
        .execute(connection)?;
    Ok(())
}

fn commit_chunk(
    connection: &mut SqliteConnection,
    message_id: &str,
    parsed: &history::Parsed,
) -> Result<(), diesel::result::Error> {
    let mut inserted = 0_i64;
    for message in &parsed.messages {
        inserted += i64::try_from(keep_imported(connection, message)?).unwrap_or(0);
    }
    for item in &parsed.deferred {
        apply_deferred(connection, item)?;
    }
    let progress = parsed
        .progress
        .and_then(|progress| i32::try_from(progress).ok());
    sql_query(
        "UPDATE history_import
         SET progress = COALESCE(?, progress), imported = imported + ?
         WHERE id = 1",
    )
    .bind::<Nullable<Integer>, _>(progress)
    .bind::<BigInt, _>(inserted)
    .execute(connection)?;
    delete_chunk(connection, message_id)
}

fn keep_imported(
    connection: &mut SqliteConnection,
    message: &Imported,
) -> Result<usize, diesel::result::Error> {
    insert_record(
        connection,
        &message.chat,
        message.lid.as_deref(),
        &message.message_id,
        message.from_me,
        message.sent_at,
        message.expires_at,
        &message.body,
        message.body.edited,
    )
}

fn apply_deferred(
    connection: &mut SqliteConnection,
    item: &Deferred,
) -> Result<(), diesel::result::Error> {
    match item {
        Deferred::Edit {
            chat,
            lid,
            message_id,
            text,
            mentions,
        } => {
            let jid = resolve_chat(connection, chat, lid.as_deref())?;
            edit_message(connection, &jid, message_id, text.as_deref(), mentions)
        }
        Deferred::Reaction {
            chat,
            lid,
            message_id,
            reaction,
        } => {
            let jid = resolve_chat(connection, chat, lid.as_deref())?;
            let reaction = numbered(connection, chat, reaction)?;
            react(connection, &jid, message_id, &reaction)
        }
        Deferred::Revoke {
            chat,
            lid,
            message_id,
        } => {
            let jid = resolve_chat(connection, chat, lid.as_deref())?;
            remove_message(connection, &jid, message_id)
        }
    }
}

#[derive(diesel::QueryableByName)]
struct Oldest {
    #[diesel(sql_type = Nullable<BigInt>)]
    oldest: Option<i64>,
}

#[derive(diesel::QueryableByName)]
struct Progress {
    #[diesel(sql_type = Nullable<Integer>)]
    progress: Option<i32>,
    #[diesel(sql_type = Nullable<BigInt>)]
    last_chunk_at: Option<i64>,
}

fn kept(connection: &mut SqliteConnection) -> Result<Kept, diesel::result::Error> {
    let messages = count_of(
        connection,
        "SELECT CAST(COUNT(*) AS BIGINT) AS n FROM messages",
    )?;
    let chats = count_of(
        connection,
        "SELECT CAST(COUNT(*) AS BIGINT) AS n FROM chats",
    )?;
    let contacts = count_of(
        connection,
        "SELECT CAST(COUNT(*) AS BIGINT) AS n FROM contacts",
    )?;
    let chunks = count_of(
        connection,
        "SELECT CAST(COUNT(*) AS BIGINT) AS n FROM history_chunks",
    )?;
    let oldest = sql_query("SELECT MIN(sent_at) AS oldest FROM messages")
        .get_result::<Oldest>(connection)?
        .oldest
        .and_then(DateTime::from_timestamp_millis);
    let progress = sql_query("SELECT progress, last_chunk_at FROM history_import WHERE id = 1")
        .get_result::<Progress>(connection)?;
    Ok(Kept {
        messages,
        chats,
        contacts,
        oldest,
        progress: progress
            .progress
            .and_then(|progress| u32::try_from(progress).ok()),
        chunks,
        last_chunk_at: progress.last_chunk_at,
    })
}

fn count_of(connection: &mut SqliteConnection, sql: &str) -> Result<u64, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        n: i64,
    }
    let row = sql_query(sql).get_result::<Row>(connection)?;
    Ok(u64::try_from(row.n).unwrap_or(0))
}

fn meta(
    connection: &mut SqliteConnection,
    key: &str,
) -> Result<Option<String>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        value: String,
    }
    Ok(
        sql_query("SELECT value FROM whatsapp_mcp_meta WHERE key = ?")
            .bind::<Text, _>(key)
            .get_result::<Row>(connection)
            .optional()?
            .map(|row| row.value),
    )
}

fn set_meta(
    connection: &mut SqliteConnection,
    key: &str,
    value: &str,
) -> Result<(), diesel::result::Error> {
    sql_query(
        "INSERT INTO whatsapp_mcp_meta (key, value) VALUES (?, ?)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )
    .bind::<Text, _>(key)
    .bind::<Text, _>(value)
    .execute(connection)?;
    Ok(())
}

fn phone_jid(phone: &str) -> String {
    format!("{phone}@s.whatsapp.net")
}

fn lid_jid(lid: &str) -> String {
    format!("{lid}@lid")
}

const fn chat_kind(chat: &Chat) -> &'static str {
    match chat {
        Chat::Group(_) => "group",
        Chat::Number(_) | Chat::Lid(_) => "contact",
    }
}

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;

fn send_counts(
    connection: &mut SqliteConnection,
    now_ms: i64,
) -> Result<SendCounts, diesel::result::Error> {
    let minute = span_since(connection, now_ms - MINUTE_MS)?;
    let day = span_since(connection, now_ms - DAY_MS)?;
    Ok(SendCounts {
        last_ms: latest_send(connection)?,
        minute_count: minute.0,
        minute_oldest_ms: minute.1,
        day_count: day.0,
        day_oldest_ms: day.1,
    })
}

fn span_since(
    connection: &mut SqliteConnection,
    since_ms: i64,
) -> Result<(u32, Option<i64>), diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        n: i64,
        #[diesel(sql_type = Nullable<BigInt>)]
        oldest: Option<i64>,
    }
    let row =
        sql_query("SELECT COUNT(*) AS n, MIN(sent_at) AS oldest FROM sends WHERE sent_at > ?")
            .bind::<BigInt, _>(since_ms)
            .get_result::<Row>(connection)?;
    Ok((u32::try_from(row.n).unwrap_or(u32::MAX), row.oldest))
}

fn latest_send(connection: &mut SqliteConnection) -> Result<Option<i64>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Nullable<BigInt>)]
        last: Option<i64>,
    }
    Ok(sql_query("SELECT MAX(sent_at) AS last FROM sends")
        .get_result::<Row>(connection)?
        .last)
}

fn spend_confirmation(
    connection: &mut SqliteConnection,
    id: &str,
    expires_at_ms: i64,
    now_ms: i64,
) -> Result<bool, diesel::result::Error> {
    connection.transaction(|connection| {
        sql_query("DELETE FROM confirmations WHERE expires_at <= ?")
            .bind::<BigInt, _>(now_ms)
            .execute(connection)?;
        let inserted = sql_query(
            "INSERT INTO confirmations (id, expires_at) VALUES (?, ?) ON CONFLICT (id) DO NOTHING",
        )
        .bind::<Text, _>(id)
        .bind::<BigInt, _>(expires_at_ms)
        .execute(connection)?;
        Ok(inserted == 1)
    })
}

fn record_send(connection: &mut SqliteConnection, at_ms: i64) -> Result<(), diesel::result::Error> {
    sql_query("DELETE FROM sends WHERE sent_at < ?")
        .bind::<BigInt, _>(at_ms - 2 * DAY_MS)
        .execute(connection)?;
    sql_query("INSERT INTO sends (sent_at) VALUES (?)")
        .bind::<BigInt, _>(at_ms)
        .execute(connection)?;
    Ok(())
}

fn find_message(
    connection: &mut SqliteConnection,
    message_id: &str,
    chats: &[String],
) -> Result<Option<KeptMessage>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        chat_jid: String,
        #[diesel(sql_type = Integer)]
        from_me: i32,
        #[diesel(sql_type = Text)]
        sender_jid: String,
        #[diesel(sql_type = Nullable<Text>)]
        body: Option<String>,
        #[diesel(sql_type = BigInt)]
        sent_at: i64,
    }
    let rows = sql_query(
        "SELECT chat_jid, from_me, sender_jid, body, sent_at FROM messages WHERE message_id = ?",
    )
    .bind::<Text, _>(message_id)
    .load::<Row>(connection)?;
    let Some(row) = rows
        .into_iter()
        .find(|row| chats.iter().any(|chat| chat == &row.chat_jid))
    else {
        return Ok(None);
    };
    Ok(Some(KeptMessage {
        message_id: message_id.to_owned(),
        chat_jid: row.chat_jid,
        from_me: row.from_me != 0,
        sender_jid: row.sender_jid,
        body: row.body,
        sent_at_ms: row.sent_at,
    }))
}

fn chat_jids(
    connection: &mut SqliteConnection,
    phone: &str,
) -> Result<Vec<String>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        lid: String,
    }
    let mut jids = vec![format!("{phone}@s.whatsapp.net")];
    let lids = sql_query("SELECT lid FROM lids WHERE phone_number = ?")
        .bind::<Text, _>(phone)
        .load::<Row>(connection)?;
    jids.extend(lids.into_iter().map(|row| format!("{}@lid", row.lid)));
    Ok(jids)
}

fn face(
    connection: &mut SqliteConnection,
    jid: &str,
    number: Option<&str>,
) -> Result<ChatFace, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Name {
        #[diesel(sql_type = Nullable<Text>)]
        name: Option<String>,
    }
    #[derive(diesel::QueryableByName)]
    struct Contact {
        #[diesel(sql_type = Nullable<Text>)]
        address_book_name: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        first_name: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        phone_number: Option<String>,
    }
    let group = jid.ends_with("@g.us");
    let chat_name = sql_query("SELECT name FROM chats WHERE jid = ?")
        .bind::<Text, _>(jid)
        .get_result::<Name>(connection)
        .optional()?
        .and_then(|row| row.name);
    let contact = if group {
        None
    } else {
        sql_query(
            "SELECT address_book_name, first_name, phone_number FROM contacts
             WHERE jid = ? OR phone_number = ? LIMIT 1",
        )
        .bind::<Text, _>(jid)
        .bind::<Nullable<Text>, _>(number)
        .get_result::<Contact>(connection)
        .optional()?
    };
    let name = if group {
        chat_name
    } else if let Some(contact) = &contact {
        contact
            .address_book_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                contact
                    .first_name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
            })
            .or(chat_name)
    } else {
        chat_name
    };
    let number = number.map(str::to_owned).or_else(|| {
        contact.and_then(|contact| contact.phone_number.filter(|phone| !phone.is_empty()))
    });
    Ok(ChatFace {
        name: name.filter(|name| !name.trim().is_empty()),
        number,
    })
}

fn unread(
    connection: &mut SqliteConnection,
    chat: &str,
) -> Result<Vec<Unread>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        message_id: String,
        #[diesel(sql_type = Text)]
        sender_jid: String,
    }
    let rows = sql_query(
        "SELECT message_id, sender_jid FROM messages
         WHERE chat_jid = ? AND from_me = 0 AND read_receipt = 0
         ORDER BY sent_at DESC LIMIT 30",
    )
    .bind::<Text, _>(chat)
    .load::<Row>(connection)?;
    Ok(rows
        .into_iter()
        .map(|row| Unread {
            message_id: row.message_id,
            sender_jid: row.sender_jid,
        })
        .collect())
}

fn mark_read(
    connection: &mut SqliteConnection,
    chat: &str,
    ids: &[String],
) -> Result<(), diesel::result::Error> {
    for id in ids {
        sql_query("UPDATE messages SET read_receipt = 1 WHERE chat_jid = ? AND message_id = ?")
            .bind::<Text, _>(chat)
            .bind::<Text, _>(id)
            .execute(connection)?;
    }
    Ok(())
}

fn name_for(
    connection: &mut SqliteConnection,
    phone: &str,
) -> Result<Option<String>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Nullable<Text>)]
        name: Option<String>,
    }
    Ok(sql_query(
        "SELECT COALESCE(address_book_name, first_name, push_name) AS name
             FROM contacts WHERE phone_number = ? LIMIT 1",
    )
    .bind::<Text, _>(phone)
    .get_result::<Row>(connection)
    .optional()?
    .and_then(|row| row.name.filter(|name| !name.trim().is_empty())))
}

fn saved_groups(
    connection: &mut SqliteConnection,
) -> Result<Vec<(String, Option<String>)>, diesel::result::Error> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        jid: String,
        #[diesel(sql_type = Nullable<Text>)]
        name: Option<String>,
    }
    let rows =
        sql_query("SELECT jid, name FROM chats WHERE kind = 'group' ORDER BY COALESCE(name, jid)")
            .load::<Row>(connection)?;
    Ok(rows.into_iter().map(|row| (row.jid, row.name)).collect())
}

const fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Text => "text",
        Kind::Image => "image",
        Kind::Video => "video",
        Kind::Audio => "audio",
        Kind::Document => "document",
        Kind::Sticker => "sticker",
        Kind::Location => "location",
        Kind::Contact => "contact",
        Kind::Poll => "poll",
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use chrono::TimeDelta;
    use flate2::{Compression, write::ZlibEncoder};
    use whatsapp_rust::{prelude::wa, waproto};

    use super::*;
    use crate::{db, paths::Paths};

    const ADA: &str = "8801700000001";

    pub struct TempDir {
        paths: Paths,
    }

    impl TempDir {
        pub fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "whatsapp-mcp-store-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let mut paths = Paths::resolve(Some(root), None).unwrap();
            paths.prepare().unwrap();
            Self { paths }
        }

        pub fn paths(&self) -> &Paths {
            &self.paths
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.paths.root());
        }
    }

    async fn setup() -> (TempDir, SqliteDatabase, Store) {
        let dir = TempDir::new();
        let database = db::open(dir.paths()).await.unwrap();
        let store = Store::new(&database);
        (dir, database, store)
    }

    fn text_record(text: &str) -> Record {
        Record {
            sender_jid: format!("{ADA}@s.whatsapp.net"),
            sender_number: Some(ADA.to_owned()),
            sender_name: Some("Ada".to_owned()),
            kind: Kind::Text,
            text: Some(text.to_owned()),
            file_name: None,
            reply_to: None,
            mentions: Vec::new(),
            edited: false,
            media: None,
            reactions: Vec::new(),
        }
    }

    fn arrived(
        id: &str,
        text: &str,
        sent_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Change {
        Change::Incoming(Incoming {
            chat: Chat::Number(ADA.to_owned()),
            lids: Vec::new(),
            live: Live::Arrived {
                message_id: id.to_owned(),
                from_me: false,
                sent_at,
                expires_at,
                record: text_record(text),
            },
        })
    }

    async fn body_of(store: &Store, id: &str) -> Option<(String, bool, String)> {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = Nullable<Text>)]
            body: Option<String>,
            #[diesel(sql_type = Integer)]
            edited: i32,
            #[diesel(sql_type = Text)]
            reactions: String,
        }
        let id = id.to_owned();
        store
            .read(move |connection| {
                let row =
                    sql_query("SELECT body, edited, reactions FROM messages WHERE message_id = ?")
                        .bind::<Text, _>(id)
                        .get_result::<Row>(connection)
                        .optional()
                        .map_err(db)?;
                Ok(row.map(|row| (row.body.unwrap_or_default(), row.edited != 0, row.reactions)))
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_message_is_kept_then_edited_revoked_and_reacted() {
        let (_dir, _database, store) = setup().await;
        let now = Utc::now();
        store
            .apply(arrived("A1", "Hello", now, None))
            .await
            .unwrap();
        let (text, edited, _) = body_of(&store, "A1").await.unwrap();
        assert_eq!(text, "Hello");
        assert!(!edited);

        store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Number(ADA.to_owned()),
                lids: Vec::new(),
                live: Live::Edited {
                    message_id: "A1".to_owned(),
                    text: Some("Hello there".to_owned()),
                    mentions: vec![format!("{ADA}@s.whatsapp.net")],
                },
            }))
            .await
            .unwrap();
        let (text, edited, _) = body_of(&store, "A1").await.unwrap();
        assert_eq!(text, "Hello there");
        assert!(edited);

        let reaction = Reaction {
            sender_jid: format!("{ADA}@s.whatsapp.net"),
            sender_number: Some(ADA.to_owned()),
            from_me: false,
            emoji: "👍".to_owned(),
        };
        store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Number(ADA.to_owned()),
                lids: Vec::new(),
                live: Live::Reacted {
                    message_id: "A1".to_owned(),
                    reaction: reaction.clone(),
                },
            }))
            .await
            .unwrap();
        let (_, _, reactions) = body_of(&store, "A1").await.unwrap();
        assert!(reactions.contains('👍'));

        store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Number(ADA.to_owned()),
                lids: Vec::new(),
                live: Live::Reacted {
                    message_id: "A1".to_owned(),
                    reaction: Reaction {
                        emoji: String::new(),
                        ..reaction
                    },
                },
            }))
            .await
            .unwrap();
        let (_, _, reactions) = body_of(&store, "A1").await.unwrap();
        assert_eq!(reactions, "[]");

        store
            .apply(Change::Removed {
                chat: Chat::Number(ADA.to_owned()),
                message_id: "A1".to_owned(),
            })
            .await
            .unwrap();
        assert!(body_of(&store, "A1").await.is_none());
    }

    #[tokio::test]
    async fn a_disappearing_message_goes_when_its_timer_ends() {
        let (_dir, _database, store) = setup().await;
        let now = Utc::now();
        store
            .apply(arrived(
                "GONE",
                "secret",
                now,
                Some(now - TimeDelta::seconds(5)),
            ))
            .await
            .unwrap();
        store
            .apply(arrived(
                "STAY",
                "later",
                now,
                Some(now + TimeDelta::days(1)),
            ))
            .await
            .unwrap();
        store.sweep(now).await.unwrap();
        assert!(body_of(&store, "GONE").await.is_none());
        assert!(body_of(&store, "STAY").await.is_some());
    }

    fn history_chunk() -> Vec<u8> {
        let mut message = wa::Message::default();
        message.conversation = Some("Hello Habib".to_owned());
        let mut key = wa::MessageKey::default();
        key.id = Some("H1".to_owned());
        key.from_me = Some(false);
        let mut info = wa::WebMessageInfo::default();
        info.key = key.into();
        info.message_timestamp = u64::try_from(Utc::now().timestamp()).ok();
        info.push_name = Some("Ada L".to_owned());
        info.message = message.into();
        let mut entry = wa::HistorySyncMsg::default();
        entry.message = info.into();
        let mut conversation = wa::Conversation::default();
        conversation.id = format!("{ADA}@s.whatsapp.net");
        conversation.messages = vec![entry];
        let mut history = wa::HistorySync::default();
        history.conversations = vec![conversation];
        history.progress = Some(40);
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&waproto::codec::history_sync_to_vec(&history))
            .unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn a_held_chunk_is_imported_once_and_survives_a_restart() {
        let (dir, database, store) = setup().await;
        let bytes = history_chunk();
        store.hold_chunk("chunk-1".to_owned(), bytes).await.unwrap();
        drop(store);
        drop(database);

        let database = db::open(dir.paths()).await.unwrap();
        let store = Store::new(&database);
        assert!(
            store
                .import_one(HistoryRequest::All, format!("{ADA}@s.whatsapp.net"))
                .await
                .unwrap()
        );
        let (text, _, _) = body_of(&store, "H1").await.unwrap();
        assert_eq!(text, "Hello Habib");
        let kept = store.kept().await.unwrap();
        assert_eq!(kept.messages, 1);
        assert_eq!(kept.chats, 1);
        assert!(kept.contacts >= 1);
        assert!(!kept.import_running());
        assert_eq!(kept.progress, Some(40));
        assert!(
            !store
                .import_one(HistoryRequest::All, String::new())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn send_counts_survive_reopening_the_database() {
        let dir = TempDir::new();
        let database = db::open(dir.paths()).await.unwrap();
        let store = Store::new(&database);
        let at = chrono::Utc::now().timestamp_millis();
        store.record_send(at).await.unwrap();
        drop(store);
        drop(database);
        let database = db::open(dir.paths()).await.unwrap();
        let store = Store::new(&database);
        let counts = store.send_counts(at).await.unwrap();
        assert_eq!(counts.minute_count, 1);
        assert_eq!(counts.day_count, 1);
    }

    #[tokio::test]
    async fn a_confirmation_id_is_spent_once_until_it_expires() {
        let dir = TempDir::new();
        let database = db::open(dir.paths()).await.unwrap();
        let store = Store::new(&database);
        let now = 1_000_000;
        assert!(
            store
                .spend_confirmation("a".into(), now + 10, now)
                .await
                .unwrap()
        );
        assert!(
            !store
                .spend_confirmation("a".into(), now + 10, now)
                .await
                .unwrap()
        );
        assert!(
            store
                .spend_confirmation("a".into(), now + 10, now + 10)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_sent_file_keeps_its_media_reference() {
        let (_dir, _database, store) = setup().await;
        let media = whatsapp_core::media::MediaRef {
            direct_path: "/v/t1".to_owned(),
            media_key: "a2V5".to_owned(),
            file_sha256: None,
            file_enc_sha256: None,
            file_length: Some(12),
            mime_type: Some("application/pdf".to_owned()),
        };
        store
            .apply(Change::Sent(Sent {
                chat: Chat::Number(ADA.to_owned()),
                message_id: "S1".to_owned(),
                sender_jid: format!("{ADA}@s.whatsapp.net"),
                text: "See the notes".to_owned(),
                reply_to: None,
                mentions: Vec::new(),
                at: chrono::Utc::now(),
                kind: Kind::Document,
                file_name: Some("notes.pdf".to_owned()),
                media: Some(Box::new(media)),
            }))
            .await
            .unwrap();
        let stored = store
            .read(|connection| {
                #[derive(diesel::QueryableByName)]
                struct Row {
                    #[diesel(sql_type = Nullable<Text>)]
                    media: Option<String>,
                }
                let row = sql_query("SELECT media FROM messages WHERE message_id = 'S1'")
                    .get_result::<Row>(connection)
                    .map_err(db)?;
                Ok(row.media)
            })
            .await
            .unwrap();
        let stored = stored.expect("the media reference");
        assert!(stored.contains("/v/t1"), "{stored}");
    }

    #[tokio::test]
    async fn fts5_is_available() {
        let (_dir, _database, store) = setup().await;
        let enabled = store
            .read(|connection| {
                #[derive(diesel::QueryableByName)]
                struct Row {
                    #[diesel(sql_type = Integer)]
                    enabled: i32,
                }
                let row = sql_query("SELECT sqlite_compileoption_used('ENABLE_FTS5') AS enabled")
                    .get_result::<Row>(connection)
                    .map_err(db)?;
                Ok(row.enabled == 1)
            })
            .await
            .unwrap();
        assert!(enabled);
    }
}
