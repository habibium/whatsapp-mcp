//! Reading tools. Names, text and captions in the answers were written by other people.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use diesel::{
    OptionalExtension as _, RunQueryDsl as _, sql_query,
    sql_types::{BigInt, Integer, Nullable, Text},
    sqlite::SqliteConnection,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use whatsapp_core::{
    media::{self, Download, FileGone, MediaRef},
    message::{Kind, Reaction},
};
use whatsapp_rust::prelude::Jid;

use crate::{paths, store::Store};

const TEXT_BUDGET: usize = 40_000;
const PAGE_CAP: u32 = 100;
const CONTEXT_CAP: u32 = 50;
const CONTACT_CAP: u32 = 50;
const STOPPED: &str = "Stopped early: this answer reached 40,000 characters of message text.";

const MESSAGE_SQL: &str = "\
SELECT
    m.rowid AS rowid,
    m.chat_jid AS chat_jid,
    m.message_id AS message_id,
    m.from_me AS from_me,
    m.sender_jid AS sender_jid,
    m.sender_number AS sender_number,
    m.sender_push_name AS sender_push_name,
    m.sent_at AS sent_at,
    m.kind AS kind,
    m.body AS body,
    m.file_name AS file_name,
    m.reply_to AS reply_to,
    m.mentions AS mentions,
    m.edited AS edited,
    m.reactions AS reactions,
    (m.media IS NOT NULL) AS openable,
    c.name AS chat_name
FROM messages m
LEFT JOIN chats c ON c.jid = m.chat_jid";

const fn limit_default() -> u32 {
    20
}
const fn context_one() -> u32 {
    1
}
const fn context_five() -> u32 {
    5
}
const fn yes() -> bool {
    true
}
fn last_active() -> String {
    "last_active".to_owned()
}

/// Why a tool stopped, in one sentence.
#[derive(Debug)]
pub struct ToolError {
    /// What to tell the caller.
    pub message: String,
}

impl ToolError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Messages matching the same filters `list_messages` takes.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListMessages {
    /// ISO-8601 exclusive lower bound.
    #[serde(default)]
    pub after: Option<String>,
    /// ISO-8601 exclusive upper bound.
    #[serde(default)]
    pub before: Option<String>,
    /// The sender's phone number or jid.
    #[serde(default)]
    pub sender_phone_number: Option<String>,
    /// The chat's jid.
    #[serde(default)]
    pub chat_jid: Option<String>,
    /// A substring of the message text.
    #[serde(default)]
    pub query: Option<String>,
    /// How many matching messages to return.
    #[serde(default = "limit_default")]
    pub limit: u32,
    /// The page, counting from 0.
    #[serde(default)]
    pub page: u32,
    /// Wrap each match with the messages around it.
    #[serde(default = "yes")]
    pub include_context: bool,
    /// How many messages before each match when `include_context` is set.
    #[serde(default = "context_one")]
    pub context_before: u32,
    /// How many messages after each match when `include_context` is set.
    #[serde(default = "context_one")]
    pub context_after: u32,
}

impl Default for ListMessages {
    fn default() -> Self {
        Self {
            after: None,
            before: None,
            sender_phone_number: None,
            chat_jid: None,
            query: None,
            limit: limit_default(),
            page: 0,
            include_context: true,
            context_before: context_one(),
            context_after: context_one(),
        }
    }
}

/// One page of chats.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListChats {
    /// A substring of the chat's name or jid.
    #[serde(default)]
    pub query: Option<String>,
    /// How many chats to return.
    #[serde(default = "limit_default")]
    pub limit: u32,
    /// The page, counting from 0.
    #[serde(default)]
    pub page: u32,
    /// Include each chat's latest message.
    #[serde(default = "yes")]
    pub include_last_message: bool,
    /// `last_active` or `name`.
    #[serde(default = "last_active")]
    pub sort_by: String,
}

impl Default for ListChats {
    fn default() -> Self {
        Self {
            query: None,
            limit: limit_default(),
            page: 0,
            include_last_message: true,
            sort_by: last_active(),
        }
    }
}

/// One chat by its jid.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetChat {
    /// The chat's jid.
    pub chat_jid: String,
    /// Include the latest message.
    #[serde(default = "yes")]
    pub include_last_message: bool,
}

/// The direct chat with a phone number.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DirectChat {
    /// The person's phone number.
    pub sender_phone_number: String,
}

/// Chats a person is in.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContactChats {
    /// The person's jid or phone number.
    pub jid: String,
    /// How many chats to return.
    #[serde(default = "limit_default")]
    pub limit: u32,
    /// The page, counting from 0.
    #[serde(default)]
    pub page: u32,
}

/// The latest message with a person.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LastInteraction {
    /// The person's jid or phone number.
    pub jid: String,
}

/// Messages around one message.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MessageContextQuery {
    /// WhatsApp's id for the message.
    pub message_id: String,
    /// How many messages before it.
    #[serde(default = "context_five")]
    pub before: u32,
    /// How many messages after it.
    #[serde(default = "context_five")]
    pub after: u32,
}

/// A full-text search.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchMessages {
    /// Words to find. Each word must occur.
    pub query: String,
    /// How many messages to return.
    #[serde(default = "limit_default")]
    pub limit: u32,
    /// The page, counting from 0.
    #[serde(default)]
    pub page: u32,
    /// Limit the search to one chat.
    #[serde(default)]
    pub chat_jid: Option<String>,
}

/// A contact or group found by name or number.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchContacts {
    /// A substring of a name, phone number or jid.
    pub query: String,
}

/// A message's file.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DownloadQuery {
    /// WhatsApp's id for the message.
    pub message_id: String,
    /// The chat's jid.
    pub chat_jid: String,
}

/// One kept message.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MessageView {
    /// WhatsApp's id for it.
    pub id: String,
    /// The chat's jid.
    pub chat_jid: String,
    /// The chat's name, when one is known.
    pub chat_name: Option<String>,
    /// As WhatsApp addressed the sender.
    pub sender_jid: String,
    /// The sender's phone number, when it is known.
    pub sender_phone_number: Option<String>,
    /// The address-book name, or else the name the sender gave themselves.
    pub sender_name: Option<String>,
    /// Whether the linked account sent it.
    pub from_me: bool,
    /// When it was sent, in UTC.
    pub timestamp: String,
    /// The core's message kind.
    pub kind: String,
    /// The text or caption.
    pub text: Option<String>,
    /// A document's file name.
    pub file_name: Option<String>,
    /// Whether `download_media` can ask WhatsApp for its file.
    pub media_openable: bool,
    /// The id of the message this one answers.
    pub reply_to: Option<String>,
    /// Who it tags.
    pub mentions: Vec<Mention>,
    /// Whether the text was changed after it was sent.
    pub edited: bool,
    /// Who reacted, and with what.
    pub reactions: Vec<ReactionView>,
}

/// A person a message tags.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Mention {
    /// As WhatsApp addressed them.
    pub jid: String,
    /// Their name, when one is known.
    pub name: Option<String>,
}

/// One person's reaction.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ReactionView {
    /// The emoji.
    pub emoji: String,
    /// Whether the linked account reacted.
    pub from_me: bool,
    /// As WhatsApp addressed whoever reacted.
    pub sender_jid: String,
    /// Their phone number, when it is known.
    pub sender_phone_number: Option<String>,
    /// Their name, when one is known.
    pub sender_name: Option<String>,
}

/// A match and, when asked, the messages beside it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ListedMessage {
    /// The matching message.
    pub message: MessageView,
    /// Messages before it in the same chat.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<MessageView>,
    /// Messages after it in the same chat.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<MessageView>,
}

/// A page of messages.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MessagePage {
    /// The page, newest first.
    pub messages: Vec<ListedMessage>,
    /// The page stopped before the requested limit.
    pub truncated: bool,
    /// Why it stopped, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Messages before and after one message.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ContextPage {
    /// The message. Absent when that id isn't kept.
    pub message: Option<MessageView>,
    /// Messages before it, oldest first.
    pub before: Vec<MessageView>,
    /// Messages after it, oldest first.
    pub after: Vec<MessageView>,
    /// The answer stopped before the requested counts.
    pub truncated: bool,
    /// Why it stopped, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One chat.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatView {
    /// The chat's jid.
    pub jid: String,
    /// `contact` or `group`.
    pub kind: String,
    /// The person's or group's name.
    pub name: Option<String>,
    /// When the latest kept message was sent.
    pub last_message_time: Option<String>,
    /// The latest message's text, when it was asked for.
    pub last_message: Option<String>,
    /// Who sent the latest message, as WhatsApp addressed them.
    pub last_sender: Option<String>,
    /// That sender's name, when a contact or a push name is known.
    pub last_sender_name: Option<String>,
    /// That sender's phone number, when one is known.
    pub last_sender_phone_number: Option<String>,
    /// Whether the linked account sent the latest message.
    pub last_is_from_me: Option<bool>,
}

/// A page of chats.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatList {
    /// The page.
    pub chats: Vec<ChatView>,
    /// The page stopped before the requested limit.
    pub truncated: bool,
    /// Why it stopped, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One chat, or none.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatResult {
    /// The chat, when it is kept.
    pub chat: Option<ChatView>,
}

/// The latest message with a person, or none.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Interaction {
    /// The message, when one is kept.
    pub message: Option<MessageView>,
}

/// A contact or a group.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ContactHit {
    /// The chat or contact jid.
    pub jid: String,
    /// `contact` or `group`.
    pub kind: String,
    /// A name, when one is known.
    pub name: Option<String>,
    /// A phone number, for a person.
    pub phone_number: Option<String>,
}

/// Contacts and groups matching a name or number.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ContactList {
    /// The matches.
    pub contacts: Vec<ContactHit>,
    /// The answer stopped before every match.
    pub truncated: bool,
    /// Why it stopped, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A file saved under the data directory.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Opened {
    /// Where it was saved.
    pub path: String,
    /// Its media type.
    pub mime_type: String,
    /// Its size, in bytes.
    pub size: u64,
    /// Present for a picture or audio small enough to return inline.
    #[serde(skip)]
    #[schemars(skip)]
    pub inline: Option<Inline>,
}

/// Bytes a picture or audio answer also carries.
#[derive(Debug)]
pub enum Inline {
    /// A picture.
    Image(String, Vec<u8>),
    /// Audio.
    Audio(String, Vec<u8>),
}

/// Messages filtered by chat, sender, time or text.
pub async fn list_messages(store: &Store, input: &ListMessages) -> Result<MessagePage, ToolError> {
    let after = bound("after", input.after.as_deref())?;
    let before = bound("before", input.before.as_deref())?;
    let window = page_window(input.limit, input.page);
    let (before_count, before_capped) = context_window(input.context_before);
    let (after_count, after_capped) = context_window(input.context_after);
    let include_context = input.include_context;
    let sender = sender_binds(input.sender_phone_number.as_deref());
    let chat = optional(input.chat_jid.as_deref());
    let pattern = input
        .query
        .as_deref()
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(like_contains);
    if window.limit == 0 {
        return Ok(MessagePage {
            messages: Vec::new(),
            truncated: false,
            note: None,
        });
    }
    let page = read(store, move |connection| {
        let rows = message_rows(
            connection,
            &format!(
                "{MESSAGE_SQL}
                 WHERE (? IS NULL OR m.sent_at > ?)
                   AND (? IS NULL OR m.sent_at < ?)
                   AND (? IS NULL OR m.sender_number = ? OR m.sender_jid = ? OR m.sender_jid = ?)
                   AND (? IS NULL OR m.chat_jid = ?)
                   AND (? IS NULL OR LOWER(COALESCE(m.body, '')) LIKE LOWER(?) ESCAPE '\\')
                 ORDER BY m.sent_at DESC, m.rowid DESC
                 LIMIT ? OFFSET ?"
            ),
            |query| {
                query
                    .bind::<Nullable<BigInt>, _>(after)
                    .bind::<Nullable<BigInt>, _>(after)
                    .bind::<Nullable<BigInt>, _>(before)
                    .bind::<Nullable<BigInt>, _>(before)
                    .bind::<Nullable<Text>, _>(sender[0].clone())
                    .bind::<Nullable<Text>, _>(sender[1].clone())
                    .bind::<Nullable<Text>, _>(sender[2].clone())
                    .bind::<Nullable<Text>, _>(sender[3].clone())
                    .bind::<Nullable<Text>, _>(chat.clone())
                    .bind::<Nullable<Text>, _>(chat.clone())
                    .bind::<Nullable<Text>, _>(pattern.clone())
                    .bind::<Nullable<Text>, _>(pattern.clone())
                    .bind::<BigInt, _>(i64::from(window.limit))
                    .bind::<BigInt, _>(window.offset)
            },
        )?;
        let mut names = HashMap::new();
        let mut listed = Vec::with_capacity(rows.len());
        for row in rows {
            let message = view(connection, &row, &mut names)?;
            let (before_rows, after_rows) = if include_context {
                (
                    around(connection, &row, before_count, true, &mut names)?,
                    around(connection, &row, after_count, false, &mut names)?,
                )
            } else {
                (Vec::new(), Vec::new())
            };
            listed.push(ListedMessage {
                message,
                before: before_rows,
                after: after_rows,
            });
        }
        Ok(listed)
    })
    .await?;
    let fetched = page.len();
    let (messages, budget) = take_budget(page, listed_weight);
    Ok(MessagePage {
        messages,
        truncated: budget,
        note: note(
            budget,
            window.capped || before_capped || after_capped,
            fetched,
        ),
    })
}

/// Chats, latest first unless `sort_by` is `name`.
pub async fn list_chats(store: &Store, input: &ListChats) -> Result<ChatList, ToolError> {
    let window = page_window(input.limit, input.page);
    let pattern = input
        .query
        .as_deref()
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(like_contains);
    let by_recent = i32::from(input.sort_by != "name");
    let include = input.include_last_message;
    if window.limit == 0 {
        return Ok(ChatList {
            chats: Vec::new(),
            truncated: false,
            note: None,
        });
    }
    let chats = read(store, move |connection| {
        load_chats(
            connection,
            "WHERE (? IS NULL OR LOWER(COALESCE(c.name, '')) LIKE LOWER(?) ESCAPE '\\'
                    OR LOWER(c.jid) LIKE LOWER(?) ESCAPE '\\')
             ORDER BY CASE WHEN ? = 1 THEN c.last_message_at END DESC,
                      CASE WHEN ? = 0 THEN LOWER(COALESCE(c.name, c.jid)) END ASC,
                      c.jid ASC
             LIMIT ? OFFSET ?",
            |query| {
                query
                    .bind::<Nullable<Text>, _>(pattern.clone())
                    .bind::<Nullable<Text>, _>(pattern.clone())
                    .bind::<Nullable<Text>, _>(pattern.clone())
                    .bind::<Integer, _>(by_recent)
                    .bind::<Integer, _>(by_recent)
                    .bind::<BigInt, _>(i64::from(window.limit))
                    .bind::<BigInt, _>(window.offset)
            },
            include,
        )
    })
    .await?;
    Ok(finish_chats(chats, window.capped))
}

/// One chat by jid.
pub async fn get_chat(store: &Store, input: &GetChat) -> Result<ChatResult, ToolError> {
    let jid = input.chat_jid.clone();
    let include = input.include_last_message;
    let chats = read(store, move |connection| {
        load_chats(
            connection,
            "WHERE c.jid = ? LIMIT 1",
            |query| query.bind::<Text, _>(jid),
            include,
        )
    })
    .await?;
    Ok(ChatResult {
        chat: chats.into_iter().next(),
    })
}

/// The direct chat whose jid contains this phone number.
pub async fn direct_chat(store: &Store, input: &DirectChat) -> Result<ChatResult, ToolError> {
    let pattern = like_contains(input.sender_phone_number.trim());
    let exact = phone_jid(input.sender_phone_number.trim());
    let chats = read(store, move |connection| {
        load_chats(
            connection,
            "WHERE c.kind = 'contact' AND (c.jid = ? OR c.jid LIKE ? ESCAPE '\\')
             ORDER BY c.last_message_at DESC
             LIMIT 1",
            |query| query.bind::<Text, _>(exact).bind::<Text, _>(pattern),
            true,
        )
    })
    .await?;
    Ok(ChatResult {
        chat: chats.into_iter().next(),
    })
}

/// Chats a person sent in, and their direct chat.
pub async fn contact_chats(store: &Store, input: &ContactChats) -> Result<ChatList, ToolError> {
    let window = page_window(input.limit, input.page);
    let sender = sender_binds(Some(&input.jid));
    if window.limit == 0 {
        return Ok(ChatList {
            chats: Vec::new(),
            truncated: false,
            note: None,
        });
    }
    let chats = read(store, move |connection| {
        load_chats(
            connection,
            "WHERE c.jid = ? OR c.jid = ? OR c.jid IN (
                 SELECT chat_jid FROM messages
                 WHERE sender_number = ? OR sender_jid = ? OR sender_jid = ?
             )
             ORDER BY c.last_message_at DESC
             LIMIT ? OFFSET ?",
            |query| {
                query
                    .bind::<Nullable<Text>, _>(sender[2].clone())
                    .bind::<Nullable<Text>, _>(sender[3].clone())
                    .bind::<Nullable<Text>, _>(sender[1].clone())
                    .bind::<Nullable<Text>, _>(sender[2].clone())
                    .bind::<Nullable<Text>, _>(sender[3].clone())
                    .bind::<BigInt, _>(i64::from(window.limit))
                    .bind::<BigInt, _>(window.offset)
            },
            true,
        )
    })
    .await?;
    Ok(finish_chats(chats, window.capped))
}

/// The newest message a person sent or received in their direct chat.
pub async fn last_interaction(
    store: &Store,
    input: &LastInteraction,
) -> Result<Interaction, ToolError> {
    let sender = sender_binds(Some(&input.jid));
    let message = read(store, move |connection| {
        let rows = message_rows(
            connection,
            &format!(
                "{MESSAGE_SQL}
                 WHERE m.sender_number = ? OR m.sender_jid = ? OR m.sender_jid = ?
                    OR m.chat_jid = ? OR m.chat_jid = ?
                 ORDER BY m.sent_at DESC, m.rowid DESC
                 LIMIT 1"
            ),
            |query| {
                query
                    .bind::<Nullable<Text>, _>(sender[1].clone())
                    .bind::<Nullable<Text>, _>(sender[2].clone())
                    .bind::<Nullable<Text>, _>(sender[3].clone())
                    .bind::<Nullable<Text>, _>(sender[2].clone())
                    .bind::<Nullable<Text>, _>(sender[3].clone())
            },
        )?;
        let mut names = HashMap::new();
        rows.into_iter()
            .next()
            .map(|row| view(connection, &row, &mut names))
            .transpose()
    })
    .await?;
    Ok(Interaction { message })
}

/// The messages just before and after one message.
pub async fn message_context(
    store: &Store,
    input: &MessageContextQuery,
) -> Result<ContextPage, ToolError> {
    let (before_count, before_capped) = context_window(input.before);
    let (after_count, after_capped) = context_window(input.after);
    let id = input.message_id.clone();
    let page = read(store, move |connection| {
        let rows = message_rows(
            connection,
            &format!("{MESSAGE_SQL} WHERE m.message_id = ? ORDER BY m.sent_at DESC LIMIT 1"),
            |query| query.bind::<Text, _>(id),
        )?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        let mut names = HashMap::new();
        let message = view(connection, &row, &mut names)?;
        let before = around(connection, &row, before_count, true, &mut names)?;
        let after = around(connection, &row, after_count, false, &mut names)?;
        Ok(Some((message, before, after)))
    })
    .await?;
    let Some((message, before, after)) = page else {
        return Ok(ContextPage {
            message: None,
            before: Vec::new(),
            after: Vec::new(),
            truncated: false,
            note: None,
        });
    };
    let weight = chars_of(&message)
        + before.iter().map(chars_of).sum::<usize>()
        + after.iter().map(chars_of).sum::<usize>();
    Ok(ContextPage {
        message: Some(message),
        before,
        after,
        truncated: weight > TEXT_BUDGET,
        note: note(weight > TEXT_BUDGET, before_capped || after_capped, 1),
    })
}

/// Full-text search over message text and file names.
pub async fn search_messages(
    store: &Store,
    input: &SearchMessages,
) -> Result<MessagePage, ToolError> {
    let Some(match_query) = fts_match(&input.query) else {
        return Ok(MessagePage {
            messages: Vec::new(),
            truncated: false,
            note: None,
        });
    };
    let window = page_window(input.limit, input.page);
    let chat = optional(input.chat_jid.as_deref());
    if window.limit == 0 {
        return Ok(MessagePage {
            messages: Vec::new(),
            truncated: false,
            note: None,
        });
    }
    let page = read(store, move |connection| {
        let rows = message_rows(
            connection,
            &format!(
                "{MESSAGE_SQL}
                 WHERE m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?)
                   AND (? IS NULL OR m.chat_jid = ?)
                 ORDER BY m.sent_at DESC, m.rowid DESC
                 LIMIT ? OFFSET ?"
            ),
            |query| {
                query
                    .bind::<Text, _>(match_query)
                    .bind::<Nullable<Text>, _>(chat.clone())
                    .bind::<Nullable<Text>, _>(chat)
                    .bind::<BigInt, _>(i64::from(window.limit))
                    .bind::<BigInt, _>(window.offset)
            },
        )?;
        let mut names = HashMap::new();
        let listed = rows
            .into_iter()
            .map(|row| {
                Ok(ListedMessage {
                    message: view(connection, &row, &mut names)?,
                    before: Vec::new(),
                    after: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>, whatsapp_rust::wacore::store::error::StoreError>>()?;
        Ok(listed)
    })
    .await?;
    let fetched = page.len();
    let (messages, budget) = take_budget(page, listed_weight);
    Ok(MessagePage {
        messages,
        truncated: budget,
        note: note(budget, window.capped, fetched),
    })
}

/// Contacts and groups whose name, number or jid contains `query`.
pub async fn search_contacts(
    store: &Store,
    input: &SearchContacts,
) -> Result<ContactList, ToolError> {
    let pattern = like_contains(input.query.trim());
    if input.query.trim().is_empty() {
        return Ok(ContactList {
            contacts: Vec::new(),
            truncated: false,
            note: None,
        });
    }
    let contacts = read(store, move |connection| {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            jid: String,
            #[diesel(sql_type = Text)]
            kind: String,
            #[diesel(sql_type = Nullable<Text>)]
            name: Option<String>,
            #[diesel(sql_type = Nullable<Text>)]
            phone_number: Option<String>,
        }
        let mut hits = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let people = sql_query(
            "SELECT jid, 'contact' AS kind,
                    COALESCE(address_book_name, first_name, push_name, business_name) AS name,
                    phone_number AS phone_number
             FROM contacts
             WHERE LOWER(COALESCE(address_book_name, '')) LIKE LOWER(?) ESCAPE '\\'
                OR LOWER(COALESCE(first_name, '')) LIKE LOWER(?) ESCAPE '\\'
                OR LOWER(COALESCE(push_name, '')) LIKE LOWER(?) ESCAPE '\\'
                OR LOWER(COALESCE(business_name, '')) LIKE LOWER(?) ESCAPE '\\'
                OR LOWER(COALESCE(phone_number, '')) LIKE LOWER(?) ESCAPE '\\'
                OR LOWER(COALESCE(lid, '')) LIKE LOWER(?) ESCAPE '\\'
                OR LOWER(jid) LIKE LOWER(?) ESCAPE '\\'
             LIMIT 50",
        )
        .bind::<Text, _>(&pattern)
        .bind::<Text, _>(&pattern)
        .bind::<Text, _>(&pattern)
        .bind::<Text, _>(&pattern)
        .bind::<Text, _>(&pattern)
        .bind::<Text, _>(&pattern)
        .bind::<Text, _>(&pattern)
        .load::<Row>(connection)
        .map_err(store_err)?;
        let groups = sql_query(
            "SELECT jid, kind, name, NULL AS phone_number
             FROM chats
             WHERE LOWER(COALESCE(name, '')) LIKE LOWER(?) ESCAPE '\\'
                OR LOWER(jid) LIKE LOWER(?) ESCAPE '\\'
             LIMIT 50",
        )
        .bind::<Text, _>(&pattern)
        .bind::<Text, _>(&pattern)
        .load::<Row>(connection)
        .map_err(store_err)?;
        for row in people.into_iter().chain(groups) {
            if seen.insert(row.jid.clone()) {
                hits.push(ContactHit {
                    jid: row.jid,
                    kind: row.kind,
                    name: row.name,
                    phone_number: row.phone_number,
                });
            }
            if hits.len() == usize::try_from(CONTACT_CAP).unwrap_or(50) {
                break;
            }
        }
        Ok(hits)
    })
    .await?;
    let fetched = contacts.len();
    let (contacts, budget) = take_budget(contacts, |hit| {
        hit.name.as_deref().map_or(0, str::len) + hit.phone_number.as_deref().map_or(0, str::len)
    });
    Ok(ContactList {
        contacts,
        truncated: budget,
        note: note(budget, false, fetched),
    })
}

/// Whether a download can ask WhatsApp for the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaLink {
    /// The socket is up.
    Connected,
    /// A linked device is still opening the socket.
    Connecting,
    /// Not connected, and not about to be.
    Down,
}

/// Fetches a message's file and saves it under `media/` in the data directory.
pub async fn download<F, Fut>(
    store: &Store,
    root: &Path,
    input: &DownloadQuery,
    link: MediaLink,
    fetch: F,
) -> Result<Opened, ToolError>
where
    F: FnOnce(Download) -> Fut + Send,
    Fut: std::future::Future<Output = anyhow::Result<Vec<u8>>> + Send,
{
    if link != MediaLink::Connected {
        let message = if link == MediaLink::Connecting {
            "WhatsApp is still connecting, so the file can't be fetched."
        } else {
            "WhatsApp isn't connected, so the file can't be fetched."
        };
        return Err(ToolError::new(message));
    }
    let message_id = input.message_id.clone();
    let chat_jid = input.chat_jid.clone();
    let found = read(store, move |connection| {
        load_file(connection, &message_id, &chat_jid)
    })
    .await?;
    let Some(file) = found else {
        return Err(ToolError::new("That message isn't kept."));
    };
    let StoredFile {
        kind,
        mime_type,
        file_name,
        chat_jid,
        message_id,
        download,
    } = file;
    let Some(download) = download else {
        return Err(ToolError::new("That message has no file to open."));
    };
    let bytes = fetch(download).await.map_err(unopened)?;
    let path = save_file(
        root,
        &StoredFile {
            kind,
            mime_type: mime_type.clone(),
            file_name,
            chat_jid,
            message_id,
            download: None,
        },
        &bytes,
    )?;
    let inline = inline_of(kind, &mime_type, &bytes);
    Ok(Opened {
        path: path.display().to_string(),
        mime_type,
        size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        inline,
    })
}

struct StoredFile {
    kind: Kind,
    mime_type: String,
    file_name: Option<String>,
    chat_jid: String,
    message_id: String,
    download: Option<Download>,
}

fn load_file(
    connection: &mut SqliteConnection,
    message_id: &str,
    chat_jid: &str,
) -> Result<Option<StoredFile>, whatsapp_rust::wacore::store::error::StoreError> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        kind: String,
        #[diesel(sql_type = Nullable<Text>)]
        media: Option<String>,
        #[diesel(sql_type = Integer)]
        from_me: i32,
        #[diesel(sql_type = Text)]
        sender_jid: String,
        #[diesel(sql_type = Nullable<Text>)]
        file_name: Option<String>,
        #[diesel(sql_type = Text)]
        chat_jid: String,
        #[diesel(sql_type = Text)]
        message_id: String,
    }
    let row = sql_query(
        "SELECT kind, media, from_me, sender_jid, file_name, chat_jid, message_id
         FROM messages WHERE message_id = ? AND chat_jid = ?",
    )
    .bind::<Text, _>(message_id)
    .bind::<Text, _>(chat_jid)
    .get_result::<Row>(connection)
    .optional()
    .map_err(store_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let kind =
        serde_json::from_value(serde_json::Value::String(row.kind.clone())).unwrap_or(Kind::Text);
    let media = row
        .media
        .as_deref()
        .map(serde_json::from_str::<MediaRef>)
        .transpose()
        .map_err(|error| {
            whatsapp_rust::wacore::store::error::StoreError::Database(Box::new(error))
        })?;
    let mime_type = media
        .as_ref()
        .and_then(|media| media.mime_type.clone())
        .unwrap_or_else(|| mime_for(kind));
    let chat = chat_jid_of(&row.chat_jid)
        .map_err(whatsapp_rust::wacore::store::error::StoreError::Validation)?;
    let sender = (row.chat_jid.ends_with("@g.us") && row.from_me == 0)
        .then(|| row.sender_jid.parse().ok())
        .flatten();
    let download = media.map(|media| Download {
        kind,
        media,
        chat,
        message_id: row.message_id.clone(),
        sender,
        from_me: row.from_me != 0,
    });
    Ok(Some(StoredFile {
        kind,
        mime_type,
        file_name: row.file_name,
        chat_jid: row.chat_jid,
        message_id: row.message_id,
        download,
    }))
}

fn chat_jid_of(stored: &str) -> Result<Jid, String> {
    stored.strip_suffix("@s.whatsapp.net").map_or_else(
        || {
            stored
                .parse()
                .map_err(|_| "that chat isn't one WhatsApp knows".to_owned())
        },
        |phone| Ok(Jid::pn(phone)),
    )
}

fn unopened(error: anyhow::Error) -> ToolError {
    let message = match error.downcast::<FileGone>() {
        Ok(FileGone::NotOnPhone | FileGone::Rekeyed) => {
            "This file is too old to open: WhatsApp no longer keeps it, and the phone couldn't \
             hand back a copy that opens. Pictures and files usually open for about a month \
             after they're sent."
                .to_owned()
        }
        Ok(FileGone::NoAnswer(why)) => format!(
            "WhatsApp no longer keeps this file, and the phone didn't answer when asked for it \
             again ({why}). It may open once the phone is online."
        ),
        Err(error) => format!("The file couldn't be opened: {error:#}."),
    };
    ToolError::new(message)
}

fn save_file(root: &Path, file: &StoredFile, bytes: &[u8]) -> Result<PathBuf, ToolError> {
    let directory = crate::paths::Paths::resolve(Some(root.to_path_buf()), None)
        .map_err(|_| ToolError::new("Couldn't create the media directory."))?
        .media()
        .join(safe(&file.chat_jid));
    std::fs::create_dir_all(&directory)
        .map_err(|_| ToolError::new("Couldn't create the media directory."))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
        if let Some(media) = directory.parent() {
            let _ = std::fs::set_permissions(media, std::fs::Permissions::from_mode(0o700));
        }
    }
    let ext = extension(&file.mime_type, file.file_name.as_deref());
    let path = directory.join(format!("{}{ext}", safe(&file.message_id)));
    std::fs::write(&path, bytes).map_err(|_| ToolError::new("Couldn't save the file."))?;
    paths::owner_only(&path).map_err(|_| ToolError::new("Couldn't save the file."))?;
    Ok(path)
}

fn inline_of(kind: Kind, mime: &str, bytes: &[u8]) -> Option<Inline> {
    if bytes.len() > media::FILE_MAX {
        return None;
    }
    match kind {
        Kind::Image => Some(Inline::Image(mime.to_owned(), bytes.to_vec())),
        Kind::Audio => Some(Inline::Audio(mime.to_owned(), bytes.to_vec())),
        Kind::Text
        | Kind::Video
        | Kind::Document
        | Kind::Sticker
        | Kind::Location
        | Kind::Contact
        | Kind::Poll => None,
    }
}

fn mime_for(kind: Kind) -> String {
    match kind {
        Kind::Image => "image/jpeg",
        Kind::Audio => "audio/ogg",
        Kind::Video => "video/mp4",
        Kind::Text
        | Kind::Document
        | Kind::Sticker
        | Kind::Location
        | Kind::Contact
        | Kind::Poll => "application/octet-stream",
    }
    .to_owned()
}

fn extension(mime: &str, file_name: Option<&str>) -> String {
    let mime = mime.split(';').next().unwrap_or(mime).trim();
    let known = match mime {
        "image/jpeg" => Some(".jpg"),
        "image/png" => Some(".png"),
        "image/webp" => Some(".webp"),
        "audio/ogg" => Some(".ogg"),
        "audio/mpeg" => Some(".mp3"),
        "audio/mp4" => Some(".m4a"),
        "video/mp4" => Some(".mp4"),
        "application/pdf" => Some(".pdf"),
        _ => None,
    };
    if let Some(ext) = known {
        return ext.to_owned();
    }
    file_name
        .and_then(|name| Path::new(name).extension())
        .and_then(|ext| ext.to_str())
        .map_or_else(|| ".bin".to_owned(), |ext| format!(".{}", safe(ext)))
}

fn safe(part: &str) -> String {
    let mut out = String::new();
    for character in part.chars() {
        if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
            out.push(character);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

fn finish_chats(chats: Vec<ChatView>, capped: bool) -> ChatList {
    let fetched = chats.len();
    let (chats, budget) = take_budget(chats, |chat| {
        chat.last_message.as_deref().map_or(0, str::len) + chat.name.as_deref().map_or(0, str::len)
    });
    ChatList {
        chats,
        truncated: budget,
        note: note(budget, capped, fetched),
    }
}

#[derive(diesel::QueryableByName)]
struct ChatRow {
    #[diesel(sql_type = Text)]
    jid: String,
    #[diesel(sql_type = Text)]
    kind: String,
    #[diesel(sql_type = Nullable<Text>)]
    name: Option<String>,
    #[diesel(sql_type = Nullable<BigInt>)]
    last_message_at: Option<i64>,
    #[diesel(sql_type = Nullable<Text>)]
    last_message: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    last_sender: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    last_sender_number: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    last_sender_push: Option<String>,
    #[diesel(sql_type = Nullable<Integer>)]
    last_is_from_me: Option<i32>,
}

fn load_chats<'query, Q>(
    connection: &mut SqliteConnection,
    clause: &str,
    bind: impl FnOnce(diesel::query_builder::SqlQuery) -> Q,
    include_last_message: bool,
) -> Result<Vec<ChatView>, whatsapp_rust::wacore::store::error::StoreError>
where
    Q: diesel::query_dsl::LoadQuery<'query, SqliteConnection, ChatRow>,
{
    let sql = format!(
        "SELECT c.jid AS jid, c.kind AS kind, c.name AS name, c.last_message_at AS last_message_at,
                m.body AS last_message, m.sender_jid AS last_sender,
                m.sender_number AS last_sender_number, m.sender_push_name AS last_sender_push,
                m.from_me AS last_is_from_me
         FROM chats c
         LEFT JOIN messages m ON m.rowid = (
             SELECT rowid FROM messages
             WHERE chat_jid = c.jid AND sent_at = c.last_message_at
             ORDER BY rowid DESC LIMIT 1
         )
         {clause}"
    );
    let rows = bind(sql_query(sql))
        .load::<ChatRow>(connection)
        .map_err(store_err)?;
    let mut names = HashMap::new();
    let mut chats = Vec::with_capacity(rows.len());
    for row in rows {
        let last_sender = include_last_message.then_some(row.last_sender).flatten();
        let person = match last_sender.as_deref() {
            Some(jid) => person(
                connection,
                jid,
                row.last_sender_number.as_deref(),
                row.last_sender_push.as_deref(),
                &mut names,
            )?,
            None => Person::default(),
        };
        chats.push(ChatView {
            jid: row.jid,
            kind: row.kind,
            name: row.name,
            last_message_time: row.last_message_at.and_then(rfc3339),
            last_message: include_last_message.then_some(row.last_message).flatten(),
            last_sender,
            last_sender_name: person.name,
            last_sender_phone_number: person.phone,
            last_is_from_me: include_last_message
                .then_some(row.last_is_from_me)
                .flatten()
                .map(|value| value != 0),
        });
    }
    Ok(chats)
}

#[derive(diesel::QueryableByName)]
struct MessageRow {
    #[diesel(sql_type = BigInt)]
    rowid: i64,
    #[diesel(sql_type = Text)]
    chat_jid: String,
    #[diesel(sql_type = Text)]
    message_id: String,
    #[diesel(sql_type = Integer)]
    from_me: i32,
    #[diesel(sql_type = Text)]
    sender_jid: String,
    #[diesel(sql_type = Nullable<Text>)]
    sender_number: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    sender_push_name: Option<String>,
    #[diesel(sql_type = BigInt)]
    sent_at: i64,
    #[diesel(sql_type = Text)]
    kind: String,
    #[diesel(sql_type = Nullable<Text>)]
    body: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    file_name: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    reply_to: Option<String>,
    #[diesel(sql_type = Text)]
    mentions: String,
    #[diesel(sql_type = Integer)]
    edited: i32,
    #[diesel(sql_type = Text)]
    reactions: String,
    #[diesel(sql_type = Integer)]
    openable: i32,
    #[diesel(sql_type = Nullable<Text>)]
    chat_name: Option<String>,
}

fn message_rows<'query, Q>(
    connection: &mut SqliteConnection,
    sql: &str,
    bind: impl FnOnce(diesel::query_builder::SqlQuery) -> Q,
) -> Result<Vec<MessageRow>, whatsapp_rust::wacore::store::error::StoreError>
where
    Q: diesel::query_dsl::LoadQuery<'query, SqliteConnection, MessageRow>,
{
    bind(sql_query(sql))
        .load::<MessageRow>(connection)
        .map_err(store_err)
}

fn around(
    connection: &mut SqliteConnection,
    row: &MessageRow,
    count: u32,
    before: bool,
    names: &mut HashMap<String, Person>,
) -> Result<Vec<MessageView>, whatsapp_rust::wacore::store::error::StoreError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let order = if before { "DESC" } else { "ASC" };
    let compare = if before { "<" } else { ">" };
    let sql = format!(
        "{MESSAGE_SQL}
         WHERE m.chat_jid = ?
           AND (m.sent_at {compare} ? OR (m.sent_at = ? AND m.rowid {compare} ?))
         ORDER BY m.sent_at {order}, m.rowid {order}
         LIMIT ?"
    );
    let mut rows = message_rows(connection, &sql, |query| {
        query
            .bind::<Text, _>(&row.chat_jid)
            .bind::<BigInt, _>(row.sent_at)
            .bind::<BigInt, _>(row.sent_at)
            .bind::<BigInt, _>(row.rowid)
            .bind::<BigInt, _>(i64::from(count))
    })?;
    if before {
        rows.reverse();
    }
    rows.iter()
        .map(|row| view(connection, row, names))
        .collect()
}

fn view(
    connection: &mut SqliteConnection,
    row: &MessageRow,
    names: &mut HashMap<String, Person>,
) -> Result<MessageView, whatsapp_rust::wacore::store::error::StoreError> {
    let mention_jids = serde_json::from_str::<Vec<String>>(&row.mentions).unwrap_or_default();
    let mut mentions = Vec::with_capacity(mention_jids.len());
    for jid in mention_jids {
        let name = person(connection, &jid, None, None, names)?.name;
        mentions.push(Mention { jid, name });
    }
    let stored = serde_json::from_str::<Vec<Reaction>>(&row.reactions).unwrap_or_default();
    let mut reactions = Vec::with_capacity(stored.len());
    for reaction in stored {
        if reaction.emoji.is_empty() {
            continue;
        }
        let sender = if reaction.sender_jid.is_empty() {
            Person::default()
        } else {
            person(
                connection,
                &reaction.sender_jid,
                reaction.sender_number.as_deref(),
                None,
                names,
            )?
        };
        reactions.push(ReactionView {
            emoji: reaction.emoji,
            from_me: reaction.from_me,
            sender_jid: reaction.sender_jid,
            sender_phone_number: reaction.sender_number.or(sender.phone),
            sender_name: sender.name,
        });
    }
    let sender = person(
        connection,
        &row.sender_jid,
        row.sender_number.as_deref(),
        row.sender_push_name.as_deref(),
        names,
    )?;
    Ok(MessageView {
        id: row.message_id.clone(),
        chat_jid: row.chat_jid.clone(),
        chat_name: row.chat_name.clone(),
        sender_jid: row.sender_jid.clone(),
        sender_phone_number: row.sender_number.clone().or(sender.phone),
        sender_name: sender.name,
        from_me: row.from_me != 0,
        timestamp: rfc3339(row.sent_at).unwrap_or_default(),
        kind: row.kind.clone(),
        text: row.body.clone(),
        file_name: row.file_name.clone(),
        media_openable: row.openable != 0,
        reply_to: row.reply_to.clone(),
        mentions,
        edited: row.edited != 0,
        reactions,
    })
}

#[derive(diesel::QueryableByName)]
struct NameRow {
    #[diesel(sql_type = Nullable<Text>)]
    name: Option<String>,
}

#[derive(Clone, Default)]
struct Person {
    name: Option<String>,
    phone: Option<String>,
}

/// A contact's name for this phone, then the message's push name, then nothing.
///
/// A LID is turned into a phone number through `lids` before the contacts table is read.
fn person(
    connection: &mut SqliteConnection,
    jid: &str,
    phone_hint: Option<&str>,
    push_name: Option<&str>,
    names: &mut HashMap<String, Person>,
) -> Result<Person, whatsapp_rust::wacore::store::error::StoreError> {
    let key = phone_hint
        .map(str::trim)
        .filter(|phone| !phone.is_empty())
        .map_or_else(|| jid.to_owned(), |phone| format!("{jid}|{phone}"));
    if let Some(found) = names.get(&key) {
        return Ok(found.clone());
    }
    let phone = phone_of(connection, jid, phone_hint)?;
    let from_contact = contact_name(connection, phone.as_deref(), jid)?;
    let push = push_name.map(str::trim).filter(|name| !name.is_empty());
    let found = Person {
        name: from_contact.or_else(|| push.map(str::to_owned)),
        phone,
    };
    names.insert(key, found.clone());
    Ok(found)
}

fn phone_of(
    connection: &mut SqliteConnection,
    jid: &str,
    hint: Option<&str>,
) -> Result<Option<String>, whatsapp_rust::wacore::store::error::StoreError> {
    if let Some(phone) = hint.map(str::trim).filter(|phone| !phone.is_empty()) {
        return Ok(Some(phone.to_owned()));
    }
    if let Some(lid) = jid.strip_suffix("@lid") {
        return Ok(
            sql_query("SELECT phone_number AS name FROM lids WHERE lid = ?")
                .bind::<Text, _>(lid)
                .get_result::<NameRow>(connection)
                .optional()
                .map_err(store_err)?
                .and_then(|row| row.name),
        );
    }
    Ok(jid.strip_suffix("@s.whatsapp.net").map(str::to_owned))
}

fn contact_name(
    connection: &mut SqliteConnection,
    phone: Option<&str>,
    jid: &str,
) -> Result<Option<String>, whatsapp_rust::wacore::store::error::StoreError> {
    let Some(phone) = phone.filter(|phone| !phone.is_empty()) else {
        return Ok(None);
    };
    let phone_jid = format!("{phone}@s.whatsapp.net");
    Ok(sql_query(
        "SELECT COALESCE(address_book_name, first_name, push_name, business_name) AS name
         FROM contacts
         WHERE phone_number = ? OR jid = ? OR jid = ?
         ORDER BY phone_number IS NOT ?
         LIMIT 1",
    )
    .bind::<Text, _>(phone)
    .bind::<Text, _>(&phone_jid)
    .bind::<Text, _>(jid)
    .bind::<Text, _>(phone)
    .get_result::<NameRow>(connection)
    .optional()
    .map_err(store_err)?
    .and_then(|row| row.name))
}

struct Window {
    limit: u32,
    offset: i64,
    capped: bool,
}

fn page_window(limit: u32, page: u32) -> Window {
    let capped = limit > PAGE_CAP;
    let limit = limit.min(PAGE_CAP);
    let offset = u64::from(page).saturating_mul(u64::from(limit));
    Window {
        limit,
        offset: i64::try_from(offset).unwrap_or(i64::MAX),
        capped,
    }
}

fn context_window(asked: u32) -> (u32, bool) {
    (asked.min(CONTEXT_CAP), asked > CONTEXT_CAP)
}

fn note(budget: bool, capped: bool, fetched: usize) -> Option<String> {
    let mut parts = Vec::new();
    if budget && fetched > 0 {
        parts.push(STOPPED.to_owned());
    }
    if capped {
        parts.push("A page is at most 100 messages, and context is at most 50.".to_owned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn take_budget<T>(items: Vec<T>, weight: impl Fn(&T) -> usize) -> (Vec<T>, bool) {
    let mut used = 0_usize;
    let mut kept = Vec::new();
    let mut truncated = false;
    for item in items {
        let size = weight(&item);
        if !kept.is_empty() && used.saturating_add(size) > TEXT_BUDGET {
            truncated = true;
            break;
        }
        used = used.saturating_add(size);
        kept.push(item);
    }
    (kept, truncated)
}

fn listed_weight(item: &ListedMessage) -> usize {
    chars_of(&item.message)
        + item.before.iter().map(chars_of).sum::<usize>()
        + item.after.iter().map(chars_of).sum::<usize>()
}

fn chars_of(message: &MessageView) -> usize {
    message.text.as_deref().map_or(0, str::len)
        + message.file_name.as_deref().map_or(0, str::len)
        + message.sender_name.as_deref().map_or(0, str::len)
        + message.chat_name.as_deref().map_or(0, str::len)
        + message
            .mentions
            .iter()
            .filter_map(|mention| mention.name.as_deref().map(str::len))
            .sum::<usize>()
        + message
            .reactions
            .iter()
            .filter_map(|reaction| reaction.sender_name.as_deref().map(str::len))
            .sum::<usize>()
}

fn sender_binds(raw: Option<&str>) -> [Option<String>; 4] {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return [None, None, None, None];
    };
    let phone = raw.split('@').next().unwrap_or(raw).to_owned();
    let jid = if raw.contains('@') {
        raw.to_owned()
    } else {
        phone_jid(&phone)
    };
    [
        Some(raw.to_owned()),
        Some(phone),
        Some(raw.to_owned()),
        Some(jid),
    ]
}

fn optional(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn phone_jid(phone: &str) -> String {
    format!("{phone}@s.whatsapp.net")
}

fn like_contains(raw: &str) -> String {
    let mut pattern = String::from('%');
    for character in raw.chars() {
        if matches!(character, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

/// Splits on anything that isn't a letter or digit, the way the FTS5 unicode61 tokenizer does,
/// then quotes every token so operators and punctuation in the query cannot change the search.
fn fts_match(raw: &str) -> Option<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for character in raw.chars() {
        if character.is_alphanumeric() {
            current.push(character);
        } else if !current.is_empty() {
            tokens.push(format!("\"{current}\""));
            current.clear();
        }
    }
    if !current.is_empty() {
        tokens.push(format!("\"{current}\""));
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}

fn bound(name: &str, raw: Option<&str>) -> Result<Option<i64>, ToolError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    parse_time(raw).map(Some).ok_or_else(|| {
        ToolError::new(format!(
            "Invalid date format for '{name}': {raw}. Please use ISO-8601 format."
        ))
    })
}

fn parse_time(raw: &str) -> Option<i64> {
    if let Ok(time) = DateTime::parse_from_rfc3339(raw) {
        return Some(time.timestamp_millis());
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(time) = NaiveDateTime::parse_from_str(raw, format) {
            return Some(time.and_utc().timestamp_millis());
        }
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|time| time.and_utc().timestamp_millis())
}

fn rfc3339(millis: i64) -> Option<String> {
    DateTime::from_timestamp_millis(millis).map(|time| time.to_rfc3339())
}

async fn read<T, F>(store: &Store, f: F) -> Result<T, ToolError>
where
    F: FnOnce(&mut SqliteConnection) -> Result<T, whatsapp_rust::wacore::store::error::StoreError>
        + Send
        + 'static,
    T: Send + 'static,
{
    store.read(f).await.map_err(|error| {
        tracing::warn!("couldn't read stored messages: {error}");
        ToolError::new("Couldn't read the stored messages.")
    })
}

fn store_err(error: diesel::result::Error) -> whatsapp_rust::wacore::store::error::StoreError {
    whatsapp_rust::wacore::store::error::StoreError::Database(Box::new(error))
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};
    use whatsapp_core::{
        contacts::ContactRecord,
        media::MediaRef,
        message::{Chat, Kind, Live, Record},
    };

    use super::*;
    use crate::{
        db,
        paths::Paths,
        store::{Change, Incoming},
    };

    const ADA: &str = "8801700000001";
    const GROUP: &str = "120363000@g.us";

    struct TempDir {
        paths: Paths,
    }

    impl TempDir {
        fn paths(&self) -> &Paths {
            &self.paths
        }
    }

    impl TempDir {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "whatsapp-mcp-tools-{}-{}",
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
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.paths.root());
        }
    }

    fn ada_record(text: &str) -> Record {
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

    struct Held {
        dir: TempDir,
        _database: whatsapp_rust_sqlite_storage::SqliteDatabase,
        store: Store,
    }

    async fn held() -> Held {
        let dir = TempDir::new();
        let database = db::open(dir.paths()).await.unwrap();
        let store = Store::new(&database);
        seed(&store).await;
        Held {
            dir,
            _database: database,
            store,
        }
    }

    async fn seed(store: &Store) {
        let now = Utc::now();
        store
            .apply(Change::Contact(ContactRecord {
                jid: format!("{ADA}@s.whatsapp.net"),
                phone_number: Some(ADA.to_owned()),
                lid: None,
                full_name: Some("Ada Lovelace".to_owned()),
                first_name: Some("Ada".to_owned()),
                username: None,
            }))
            .await
            .unwrap();
        store
            .apply(Change::GroupName {
                jid: GROUP.to_owned(),
                name: "Project".to_owned(),
            })
            .await
            .unwrap();
        store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Number(ADA.to_owned()),
                lids: Vec::new(),
                live: Live::Arrived {
                    message_id: "OLD".to_owned(),
                    from_me: false,
                    sent_at: now - TimeDelta::days(10),
                    expires_at: None,
                    record: ada_record("the zephyr atlas"),
                },
            }))
            .await
            .unwrap();
        for index in 0..30 {
            store
                .apply(Change::Incoming(Incoming {
                    chat: Chat::Number(ADA.to_owned()),
                    lids: Vec::new(),
                    live: Live::Arrived {
                        message_id: format!("N{index}"),
                        from_me: false,
                        sent_at: now - TimeDelta::minutes(30 - index),
                        expires_at: None,
                        record: ada_record(&format!("note {index}")),
                    },
                }))
                .await
                .unwrap();
        }
        store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Group(GROUP.to_owned()),
                lids: Vec::new(),
                live: Live::Arrived {
                    message_id: "G1".to_owned(),
                    from_me: false,
                    sent_at: now - TimeDelta::minutes(1),
                    expires_at: None,
                    record: Record {
                        mentions: vec![format!("{ADA}@s.whatsapp.net")],
                        reply_to: Some("OLD".to_owned()),
                        ..ada_record("meet tomorrow")
                    },
                },
            }))
            .await
            .unwrap();
        let mut picture = ada_record("a caption");
        picture.kind = Kind::Image;
        picture.media = Some(Box::new(MediaRef {
            direct_path: "/v/t62/abc".to_owned(),
            media_key: "a2V5".to_owned(),
            file_sha256: None,
            file_enc_sha256: None,
            file_length: Some(4),
            mime_type: Some("image/jpeg".to_owned()),
        }));
        store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Number(ADA.to_owned()),
                lids: Vec::new(),
                live: Live::Arrived {
                    message_id: "PIC".to_owned(),
                    from_me: false,
                    sent_at: now,
                    expires_at: None,
                    record: picture,
                },
            }))
            .await
            .unwrap();
    }

    #[test]
    fn lharries_parameter_names_deserialize() {
        let parsed: ListMessages = serde_json::from_value(serde_json::json!({
            "after": "2024-01-01T00:00:00Z",
            "before": "2024-02-01",
            "sender_phone_number": ADA,
            "chat_jid": format!("{ADA}@s.whatsapp.net"),
            "query": "note",
            "limit": 5,
            "page": 1,
            "include_context": false,
            "context_before": 2,
            "context_after": 3
        }))
        .unwrap();
        assert_eq!(parsed.limit, 5);
        assert_eq!(parsed.page, 1);
        assert!(!parsed.include_context);
        assert_eq!(parsed.sender_phone_number.as_deref(), Some(ADA));
        assert_eq!(parsed.context_before, 2);

        let chats: ListChats = serde_json::from_value(serde_json::json!({
            "query": "Ada",
            "limit": 10,
            "page": 0,
            "include_last_message": true,
            "sort_by": "last_active"
        }))
        .unwrap();
        assert_eq!(chats.sort_by, "last_active");

        let direct: DirectChat = serde_json::from_value(serde_json::json!({
            "sender_phone_number": ADA
        }))
        .unwrap();
        assert_eq!(direct.sender_phone_number, ADA);

        let context: MessageContextQuery = serde_json::from_value(serde_json::json!({
            "message_id": "OLD",
            "before": 5,
            "after": 5
        }))
        .unwrap();
        assert_eq!(context.message_id, "OLD");
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "every read tool is checked on one seeded database"
    )]
    async fn each_tool_reads_the_seeded_database() {
        let held = held().await;
        let store = &held.store;

        let found = search_messages(
            store,
            &SearchMessages {
                query: "zephyr".to_owned(),
                limit: 20,
                page: 0,
                chat_jid: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.messages.len(), 1);
        assert_eq!(found.messages[0].message.id, "OLD");
        assert!(
            found.messages[0]
                .message
                .text
                .as_deref()
                .unwrap()
                .contains("zephyr")
        );

        let listed = list_messages(
            store,
            &ListMessages {
                query: Some("note 3".to_owned()),
                sender_phone_number: Some(ADA.to_owned()),
                chat_jid: Some(format!("{ADA}@s.whatsapp.net")),
                include_context: false,
                ..ListMessages::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(listed.messages.len(), 1);
        assert_eq!(
            listed.messages[0].message.sender_phone_number.as_deref(),
            Some(ADA)
        );
        assert_eq!(
            listed.messages[0].message.sender_name.as_deref(),
            Some("Ada Lovelace")
        );

        let chats = list_chats(store, &ListChats::default()).await.unwrap();
        assert!(chats.chats.len() >= 2);
        assert!(chats.chats[0].last_message.is_some());

        let chat = get_chat(
            store,
            &GetChat {
                chat_jid: GROUP.to_owned(),
                include_last_message: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(chat.chat.unwrap().name.as_deref(), Some("Project"));

        let direct = direct_chat(
            store,
            &DirectChat {
                sender_phone_number: ADA.to_owned(),
            },
        )
        .await
        .unwrap();
        assert_eq!(direct.chat.unwrap().jid, format!("{ADA}@s.whatsapp.net"));

        let involved = contact_chats(
            store,
            &ContactChats {
                jid: format!("{ADA}@s.whatsapp.net"),
                limit: 20,
                page: 0,
            },
        )
        .await
        .unwrap();
        assert!(involved.chats.len() >= 2);

        let last = last_interaction(
            store,
            &LastInteraction {
                jid: ADA.to_owned(),
            },
        )
        .await
        .unwrap();
        assert!(last.message.is_some());

        let context = message_context(
            store,
            &MessageContextQuery {
                message_id: "N10".to_owned(),
                before: 2,
                after: 2,
            },
        )
        .await
        .unwrap();
        assert_eq!(context.message.unwrap().id, "N10");
        assert_eq!(context.before.len(), 2);
        assert_eq!(context.after.len(), 2);

        let contacts = search_contacts(
            store,
            &SearchContacts {
                query: "Ada".to_owned(),
            },
        )
        .await
        .unwrap();
        assert!(
            contacts
                .contacts
                .iter()
                .any(|hit| hit.name.as_deref() == Some("Ada Lovelace"))
        );
        let groups = search_contacts(
            store,
            &SearchContacts {
                query: "Project".to_owned(),
            },
        )
        .await
        .unwrap();
        assert!(groups.contacts.iter().any(|hit| hit.kind == "group"));

        let opened = download(
            store,
            held.dir.paths().root(),
            &DownloadQuery {
                message_id: "PIC".to_owned(),
                chat_jid: format!("{ADA}@s.whatsapp.net"),
            },
            MediaLink::Connected,
            |_download| async { Ok(b"jpeg".to_vec()) },
        )
        .await
        .unwrap();
        assert_eq!(opened.size, 4);
        assert_eq!(opened.mime_type, "image/jpeg");
        assert!(std::fs::read(&opened.path).unwrap() == b"jpeg");
        assert!(matches!(opened.inline, Some(Inline::Image(_, _))));

        let gone = download(
            store,
            held.dir.paths().root(),
            &DownloadQuery {
                message_id: "PIC".to_owned(),
                chat_jid: format!("{ADA}@s.whatsapp.net"),
            },
            MediaLink::Connected,
            |_download| async { Err(FileGone::NotOnPhone.into()) },
        )
        .await
        .unwrap_err();
        assert!(gone.message.starts_with("This file is too old to open"));

        let offline = download(
            store,
            held.dir.paths().root(),
            &DownloadQuery {
                message_id: "PIC".to_owned(),
                chat_jid: format!("{ADA}@s.whatsapp.net"),
            },
            MediaLink::Down,
            |_download| async { Ok(Vec::new()) },
        )
        .await
        .unwrap_err();
        assert!(offline.message.contains("isn't connected"));
    }

    #[test]
    fn a_search_query_is_split_into_quoted_tokens() {
        assert_eq!(
            fts_match("sent-file-test").as_deref(),
            Some(r#""sent" AND "file" AND "test""#)
        );
        assert_eq!(
            fts_match("a.b@c").as_deref(),
            Some(r#""a" AND "b" AND "c""#)
        );
        assert_eq!(fts_match("\"quoted\"").as_deref(), Some(r#""quoted""#));
        assert_eq!(fts_match("NOT").as_deref(), Some(r#""NOT""#));
        assert_eq!(fts_match("-x").as_deref(), Some(r#""x""#));
        assert_eq!(fts_match("*"), None);
    }

    #[tokio::test]
    async fn punctuation_in_a_query_still_finds_the_text() {
        let held = held().await;
        let mut record = ada_record("see a.b@c and a quoted NOT");
        record.kind = Kind::Document;
        record.file_name = Some("sent-file-test.txt".to_owned());
        held.store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Number(ADA.to_owned()),
                lids: Vec::new(),
                live: Live::Arrived {
                    message_id: "FILE".to_owned(),
                    from_me: false,
                    sent_at: Utc::now(),
                    expires_at: None,
                    record,
                },
            }))
            .await
            .unwrap();
        for query in ["sent-file-test", "a.b@c", "\"quoted\"", "NOT"] {
            let found = search_messages(
                &held.store,
                &SearchMessages {
                    query: query.to_owned(),
                    limit: 20,
                    page: 0,
                    chat_jid: None,
                },
            )
            .await
            .unwrap();
            assert_eq!(found.messages.len(), 1, "{query}");
            assert_eq!(found.messages[0].message.id, "FILE");
        }
        let minus = search_messages(
            &held.store,
            &SearchMessages {
                query: "-x".to_owned(),
                limit: 20,
                page: 0,
                chat_jid: None,
            },
        )
        .await
        .unwrap();
        assert!(minus.messages.is_empty());
        let star = search_messages(
            &held.store,
            &SearchMessages {
                query: "*".to_owned(),
                limit: 20,
                page: 0,
                chat_jid: None,
            },
        )
        .await
        .unwrap();
        assert!(star.messages.is_empty());
    }

    #[tokio::test]
    async fn a_lid_sender_is_named_from_the_saved_contact() {
        const LID: &str = "74427622514714";
        let held = held().await;
        let store = &held.store;
        store
            .apply(Change::Lid {
                lid: LID.to_owned(),
                phone: ADA.to_owned(),
            })
            .await
            .unwrap();
        let mut record = ada_record("hello from a lid");
        record.sender_jid = format!("{LID}@lid");
        record.sender_name = None;
        record.mentions = vec![format!("{LID}@lid")];
        store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Group(GROUP.to_owned()),
                lids: vec![(LID.to_owned(), ADA.to_owned())],
                live: Live::Arrived {
                    message_id: "LID1".to_owned(),
                    from_me: false,
                    sent_at: Utc::now(),
                    expires_at: None,
                    record,
                },
            }))
            .await
            .unwrap();
        store
            .apply(Change::Incoming(Incoming {
                chat: Chat::Group(GROUP.to_owned()),
                lids: Vec::new(),
                live: Live::Reacted {
                    message_id: "LID1".to_owned(),
                    reaction: Reaction {
                        sender_jid: format!("{LID}@lid"),
                        sender_number: Some(ADA.to_owned()),
                        from_me: false,
                        emoji: "👍".to_owned(),
                    },
                },
            }))
            .await
            .unwrap();

        let listed = list_messages(
            store,
            &ListMessages {
                chat_jid: Some(GROUP.to_owned()),
                query: Some("hello from a lid".to_owned()),
                ..ListMessages::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(listed.messages.len(), 1);
        let message = &listed.messages[0].message;
        assert_eq!(message.sender_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(message.sender_phone_number.as_deref(), Some(ADA));
        assert_eq!(message.mentions[0].name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(
            message.reactions[0].sender_name.as_deref(),
            Some("Ada Lovelace")
        );

        let chat = get_chat(
            store,
            &GetChat {
                chat_jid: GROUP.to_owned(),
                include_last_message: true,
            },
        )
        .await
        .unwrap()
        .chat
        .unwrap();
        let lid_jid = format!("{LID}@lid");
        assert_eq!(chat.last_sender.as_deref(), Some(lid_jid.as_str()));
        assert_eq!(chat.last_sender_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(chat.last_sender_phone_number.as_deref(), Some(ADA));

        let connecting = download(
            store,
            held.dir.paths().root(),
            &DownloadQuery {
                message_id: "PIC".to_owned(),
                chat_jid: format!("{ADA}@s.whatsapp.net"),
            },
            MediaLink::Connecting,
            |_download| async { Ok(Vec::new()) },
        )
        .await
        .unwrap_err();
        assert!(connecting.message.contains("still connecting"));
    }
}
