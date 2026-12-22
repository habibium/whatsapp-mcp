//! The tools that send or change WhatsApp. Each one goes through [`crate::gate`] first.

use std::{
    io::{self, Read as _, Seek as _},
    path::Path,
    time::Duration,
};

use chrono::{DateTime, Utc};
use rmcp::{
    model::{
        ElicitRequest, ElicitRequestParams, ElicitationAction, ElicitationSchema, InputRequest,
        InputRequests, InputRequiredResult,
    },
    service::{ElicitationMode, Peer, RoleServer},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt as _, sync::Mutex};
use tokio_util::io::ReaderStream;
use whatsapp_core::{
    media::{FILE_MAX, FileData, FileKind, OutgoingFile, SEND_MAX},
    message::Chat,
    send::{Extras, Quote, ReactTarget, Recipient, SendFailure},
    tags,
};
use whatsapp_rust::futures::StreamExt as _;

use crate::{
    audio::{self, AudioPlan},
    capture::Inbox,
    config::Config,
    confirm::{self, Sealer},
    fetch,
    gate::{self, Class, Gap, Policy, Verdict, Windows},
    store::{self, Store},
    wa::{ActError, Delivery, Op, Outcome, Presence, Sender},
};

/// How much of a file's start tells what it is.
const HEAD: usize = 4096;
/// How much of a file is read at a time.
const PART: usize = 1024 * 1024;
const VOICE_TOO_LARGE: &str = "A voice note can be at most 16 MB, so it wasn't sent.";

/// A refusal, or a send WhatsApp rejected or didn't confirm.
#[derive(Debug)]
pub enum ToolFail {
    /// A sentence for the agent.
    Sentence(String),
    /// `rejected` or `unconfirmed`, with the same shape as a success.
    Report(SendReport),
    /// The client has to confirm, then call the tool again.
    Pending(Box<InputRequiredResult>),
}

/// What a sending tool returns when WhatsApp answered.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SendReport {
    /// `sent`, `rejected`, or `unconfirmed`.
    pub status: String,
    /// What happened, and what to do next.
    pub message: String,
    /// WhatsApp's id, when the send was accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// `send_message`. `recipient` and `message` are the lharries inputs.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendMessage {
    /// A phone number or a jid.
    pub recipient: String,
    /// The text.
    pub message: String,
    /// A message id in that chat to quote.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// Phone numbers written as `@number` in the text. Groups only.
    #[serde(default)]
    pub mentions: Vec<String>,
}

/// `send_file`. `recipient` and `media_path` are the lharries inputs.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendFile {
    /// A phone number or a jid.
    pub recipient: String,
    /// A file on this computer.
    #[serde(default)]
    pub media_path: Option<String>,
    /// An https URL, instead of `media_path`.
    #[serde(default)]
    pub url: Option<String>,
    /// A caption. Audio can't have one.
    #[serde(default)]
    pub caption: Option<String>,
}

/// `send_audio_message`. `recipient` and `media_path` are the lharries inputs.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendAudio {
    /// A phone number or a jid.
    pub recipient: String,
    /// A recording on this computer.
    #[serde(default)]
    pub media_path: Option<String>,
    /// An https URL, instead of `media_path`.
    #[serde(default)]
    pub url: Option<String>,
}

/// `react_to_message`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReactInput {
    /// The chat's jid.
    pub chat_jid: String,
    /// The message.
    pub message_id: String,
    /// One emoji, or empty to take the user's reaction back.
    pub emoji: String,
}

/// `edit_message`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditInput {
    /// The chat's jid.
    pub chat_jid: String,
    /// The user's own message.
    pub message_id: String,
    /// The new text.
    pub message: String,
    /// Phone numbers written as `@number` in the new text. Groups only.
    #[serde(default)]
    pub mentions: Vec<String>,
}

/// `delete_message`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteInput {
    /// The chat's jid.
    pub chat_jid: String,
    /// The message.
    pub message_id: String,
    /// Delete it for everyone. Otherwise only on this account.
    pub for_everyone: bool,
}

/// `mark_as_read`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadInput {
    /// The chat's jid.
    pub chat_jid: String,
    /// One message. Absent, the latest unread messages in the chat.
    #[serde(default)]
    pub message_id: Option<String>,
}

/// `send_presence`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PresenceInput {
    /// The chat's jid.
    pub chat_jid: String,
    /// `typing`, `recording`, or `paused`.
    pub state: PresenceName,
}

/// Which presence to show.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PresenceName {
    /// Typing.
    Typing,
    /// Recording a voice note.
    Recording,
    /// Neither.
    Paused,
}

/// `send_poll`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PollInput {
    /// A phone number or a jid.
    pub recipient: String,
    /// The question.
    pub question: String,
    /// Two to twelve choices.
    pub options: Vec<String>,
    /// How many choices a person may pick. Defaults to 1.
    #[serde(default = "one")]
    pub selectable: u32,
}

/// `send_location`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LocationInput {
    /// A phone number or a jid.
    pub recipient: String,
    /// Degrees north, from -90 to 90.
    pub latitude: f64,
    /// Degrees east, from -180 to 180.
    pub longitude: f64,
    /// A place name.
    #[serde(default)]
    pub name: Option<String>,
    /// A street address.
    #[serde(default)]
    pub address: Option<String>,
}

/// `send_contact`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContactInput {
    /// A phone number or a jid.
    pub recipient: String,
    /// The person's name.
    pub name: String,
    /// Their phone number.
    pub phone: String,
}

/// `get_group_info`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GroupQuery {
    /// The group's jid.
    pub jid: String,
}

/// `create_group`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateGroup {
    /// The group's name.
    pub name: String,
    /// Phone numbers to add.
    #[serde(default)]
    pub members: Vec<String>,
}

/// `update_group`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateGroup {
    /// The group's jid.
    pub jid: String,
    /// A new name.
    #[serde(default)]
    pub name: Option<String>,
    /// A new description. Empty clears it.
    #[serde(default)]
    pub description: Option<String>,
    /// A JPEG, PNG, WebP, GIF, BMP, or HEIC file on this computer.
    #[serde(default)]
    pub picture: Option<String>,
}

/// `add_participants` and `remove_participants`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Participants {
    /// The group's jid.
    pub jid: String,
    /// Phone numbers.
    pub participants: Vec<String>,
}

/// `leave_group`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LeaveGroup {
    /// The group's jid.
    pub jid: String,
}

/// `block_contact` and `unblock_contact`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockContact {
    /// A phone number or a jid.
    pub jid: String,
}

/// `get_blocklist`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BlockList {
    /// People this account has blocked.
    pub blocked: Vec<BlockedPerson>,
    /// Whether anyone is blocked.
    pub message: String,
}

/// One blocked contact.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BlockedPerson {
    /// As WhatsApp addresses them.
    pub jid: String,
    /// Their phone number, when it is known.
    pub number: Option<String>,
    /// Their saved name, when there is one.
    pub name: Option<String>,
}

/// `set_status_text`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatusText {
    /// The about text.
    pub text: String,
}

/// Groups the user is in.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GroupList {
    /// Each group.
    pub groups: Vec<NamedJid>,
    /// Where the list came from.
    pub message: String,
}

/// A jid and a name.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NamedJid {
    /// The jid.
    pub jid: String,
    /// The name, when there is one.
    pub name: Option<String>,
}

/// One group.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GroupReport {
    /// The group's jid.
    pub jid: String,
    /// Its name.
    pub name: Option<String>,
    /// Its description.
    pub description: Option<String>,
    /// Its members.
    pub members: Vec<MemberReport>,
    /// Only admins can send.
    pub only_admins_can_send: bool,
    /// Only admins can change the group's info.
    pub only_admins_can_edit: bool,
    /// Joining needs approval.
    pub approval_to_join: bool,
    /// Who can add people.
    pub who_can_add: Option<String>,
    /// The invite link, when the user is an admin.
    pub invite_link: Option<String>,
    /// Why the invite link is missing, when asking for it failed.
    pub invite_link_reason: Option<String>,
}

/// A group member.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MemberReport {
    /// As WhatsApp addresses them.
    pub jid: String,
    /// Their phone number.
    pub number: Option<String>,
    /// Their saved name.
    pub name: Option<String>,
    /// Whether they are an admin.
    pub admin: bool,
}

/// The user's profile.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ProfileReport {
    /// The name shown to other people.
    pub name: Option<String>,
    /// The about text.
    pub about: Option<String>,
    /// The profile picture's URL.
    pub picture_url: Option<String>,
}

/// Everything a tool needs, apart from its own inputs.
pub struct Act<'a> {
    /// The settings in force.
    pub config: &'a Config,
    /// Where those settings are written.
    pub config_path: &'a Path,
    /// The local database.
    pub store: &'a Store,
    /// Where a confirmed send is kept.
    pub inbox: &'a Inbox,
    /// WhatsApp, or a fake in tests.
    pub sender: &'a dyn Sender,
    /// One send at a time, so the gap and the limits hold.
    pub send_lock: &'a Mutex<()>,
    /// How long to wait between sends.
    pub gap: Gap,
    /// The client, which may be able to ask the user.
    pub peer: &'a Peer<RoleServer>,
    /// Signs the confirmation a 2026 client echoes back.
    pub sealer: &'a Sealer,
    /// The linked number, when it is known.
    pub number: Option<String>,
}

enum Target {
    Number(String),
    Group(String),
}

/// A file to send, still on disk.
struct Loaded {
    name: String,
    mime: String,
    size: u64,
    file: std::fs::File,
}

impl Loaded {
    fn new(
        name: String,
        hint: Option<&str>,
        size: u64,
        mut file: std::fs::File,
    ) -> io::Result<Self> {
        let mut head = [0; HEAD];
        let read = fill(&mut file, &mut head)?;
        file.rewind()?;
        let mime = mime_of(&name, &head[..read], hint);
        Ok(Self {
            name,
            mime,
            size,
            file,
        })
    }

    fn into_data(self) -> FileData {
        let file = tokio::fs::File::from_std(self.file);
        FileData::Parts {
            size: self.size,
            parts: ReaderStream::with_capacity(file, PART).boxed(),
        }
    }

    /// All of it, for what works on a recording or a picture in memory. `too_large` answers one
    /// over 16 MB.
    async fn into_bytes(self, too_large: &str) -> Result<Vec<u8>, ToolFail> {
        let limit = FILE_MAX as u64;
        let mut bytes = Vec::new();
        if self.size <= limit {
            tokio::fs::File::from_std(self.file)
                .take(limit + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| sentence(format!("Couldn't read {}.", self.name)))?;
        }
        if self.size > limit || bytes.len() > FILE_MAX {
            return Err(sentence(too_large));
        }
        Ok(bytes)
    }
}

const fn one() -> u32 {
    1
}

impl Act<'_> {
    /// Sends a text.
    ///
    /// # Errors
    /// The gate refused it, or WhatsApp didn't take it.
    pub async fn send_message(&self, input: SendMessage) -> Result<SendReport, ToolFail> {
        let target = parse_recipient(&input.recipient)?;
        if input.message.trim().is_empty() {
            return Err(sentence("The message is empty, so nothing was sent."));
        }
        let mentions = check_mentions(&input.message, &input.mentions, is_group(&target))?;
        let quote = self.quote(&target, input.reply_to.clone()).await?;
        let label = self.label(&target).await?;
        let prompt = gate::message_prompt(&label, &input.message);
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::Send {
                    to: recipient_of(&target),
                    body: input.message,
                    extras: Extras {
                        quote,
                        mentions,
                        file: None,
                    },
                    voice: false,
                    reply_to: input.reply_to,
                },
            )
            .await?;
        self.sent(&label, outcome, "Sent to")
    }

    /// Sends a picture, video, document, or audio file.
    ///
    /// # Errors
    /// The gate refused it, the file can't be read, or WhatsApp didn't take it.
    pub async fn send_file(&self, input: SendFile) -> Result<SendReport, ToolFail> {
        let target = parse_recipient(&input.recipient)?;
        self.will_send(Class::Send, &allow_key(&target))?;
        let loaded = load_source(input.media_path.as_deref(), input.url.as_deref()).await?;
        let mime = loaded.mime.clone();
        let kind = FileKind::sized(bare_mime(&mime), loaded.size);
        let caption = input.caption.filter(|caption| !caption.trim().is_empty());
        if kind == FileKind::Audio && caption.is_some() {
            return Err(sentence(
                "A voice note or audio file can't have a caption. Send the text as its own message.",
            ));
        }
        let label = self.label(&target).await?;
        let prompt = gate::file_prompt(
            &label,
            &loaded.name,
            &mime,
            &gate::size_text(loaded.size),
            caption.as_deref(),
        );
        let file_name = Some(loaded.name.clone());
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::Send {
                    to: recipient_of(&target),
                    body: caption.clone().unwrap_or_default(),
                    extras: Extras {
                        file: Some(
                            OutgoingFile {
                                kind,
                                mime_type: mime,
                                file_name,
                                data: loaded.into_data(),
                            }
                            .into(),
                        ),
                        ..Extras::default()
                    },
                    voice: false,
                    reply_to: None,
                },
            )
            .await?;
        self.sent(&label, outcome, "Sent the file to")
    }

    /// Sends a voice note.
    ///
    /// # Errors
    /// The gate refused it, `FFmpeg` is needed and missing, or WhatsApp didn't take it.
    pub async fn send_audio(&self, input: SendAudio) -> Result<SendReport, ToolFail> {
        let target = parse_recipient(&input.recipient)?;
        self.will_send(Class::Send, &allow_key(&target))?;
        let loaded = load_source(input.media_path.as_deref(), input.url.as_deref()).await?;
        let name = loaded.name.clone();
        let bytes = prepare_voice(loaded.into_bytes(VOICE_TOO_LARGE).await?).await?;
        let label = self.label(&target).await?;
        let mime = "audio/ogg; codecs=opus";
        let prompt = gate::voice_prompt(&label, &name, mime, &gate::size_text(bytes.len() as u64));
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::Send {
                    to: recipient_of(&target),
                    body: String::new(),
                    extras: Extras {
                        file: Some(
                            OutgoingFile {
                                kind: FileKind::Audio,
                                mime_type: mime.to_owned(),
                                file_name: Some(name),
                                data: bytes.into(),
                            }
                            .into(),
                        ),
                        ..Extras::default()
                    },
                    voice: true,
                    reply_to: None,
                },
            )
            .await?;
        self.sent(&label, outcome, "Sent the voice note to")
    }

    /// Reacts, or takes a reaction back when `emoji` is empty.
    ///
    /// # Errors
    /// The gate refused it, or WhatsApp didn't take it.
    pub async fn react(&self, input: ReactInput) -> Result<SendReport, ToolFail> {
        check_emoji(&input.emoji)?;
        let target = parse_chat(&input.chat_jid)?;
        let found = self.message_in(&target, &input.message_id).await?;
        let label = self.label(&target).await?;
        let prompt = if input.emoji.is_empty() {
            format!("Take your reaction back in {label}?")
        } else {
            format!("React in {label} with {}?", input.emoji)
        };
        let chat = as_chat(&target);
        let emoji = input.emoji.clone();
        let message_id = input.message_id.clone();
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::React {
                    to: recipient_of(&target),
                    target: ReactTarget {
                        message_id: input.message_id,
                        from_me: found.from_me,
                        sender_jid: found.sender_jid,
                    },
                    emoji: input.emoji,
                },
            )
            .await?;
        if let Outcome::Done(_) = &outcome {
            self.inbox.reacted(chat, message_id, emoji);
        }
        done(outcome)
    }

    /// Edits the user's own message.
    ///
    /// # Errors
    /// It isn't theirs, it's outside the edit window, or WhatsApp didn't take it.
    pub async fn edit(&self, input: EditInput) -> Result<SendReport, ToolFail> {
        if input.message.trim().is_empty() {
            return Err(sentence("The message is empty, so nothing was changed."));
        }
        let target = parse_chat(&input.chat_jid)?;
        let mentions = check_mentions(&input.message, &input.mentions, is_group(&target))?;
        let found = self.own_message(&target, &input.message_id).await?;
        let sent_at = DateTime::from_timestamp_millis(found.sent_at_ms).unwrap_or_else(Utc::now);
        if !whatsapp_core::send::within_edit_window(sent_at, Utc::now()) {
            return Err(sentence(
                "That message is older than 15 minutes, so WhatsApp won't let you edit it.",
            ));
        }
        let label = self.label(&target).await?;
        let prompt = format!("Edit your message in {label}?\n\n{}", input.message);
        let chat = as_chat(&target);
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::Edit {
                    to: recipient_of(&target),
                    message_id: input.message_id,
                    body: input.message,
                    mentions,
                },
            )
            .await?;
        let Outcome::Sent(delivery) = outcome else {
            return Err(sentence(
                "WhatsApp answered in a way this tool doesn't use.",
            ));
        };
        self.inbox.edited(
            chat,
            delivery.message_id.clone(),
            delivery.text,
            delivery.mentions,
        );
        Ok(SendReport {
            status: "sent".to_owned(),
            message: format!(
                "Edited the message in {label}. WhatsApp id: {}.",
                delivery.message_id
            ),
            message_id: Some(delivery.message_id),
        })
    }

    /// Deletes a message for the user, or for everyone.
    ///
    /// # Errors
    /// The gate refused it, it isn't theirs when deleting for everyone, or WhatsApp didn't take it.
    pub async fn delete(&self, input: DeleteInput) -> Result<SendReport, ToolFail> {
        let target = parse_chat(&input.chat_jid)?;
        let found = self.message_in(&target, &input.message_id).await?;
        if input.for_everyone && !found.from_me {
            return Err(sentence(
                "That message isn't yours, so it can't be deleted for everyone. for_everyone = false removes it on this account only.",
            ));
        }
        let label = self.label(&target).await?;
        let (class, prompt) = if input.for_everyone {
            (Class::Destructive, gate::delete_everyone_prompt(&label))
        } else {
            (
                Class::Send,
                format!(
                    "Delete this message for you in {label}?\n\nThis removes it from this account. Other people still have it."
                ),
            )
        };
        let chat = chat_from_jid(&found.chat_jid);
        let message_id = found.message_id.clone();
        let op = if input.for_everyone {
            Op::Revoke {
                to: recipient_of(&target),
                message_id: input.message_id,
            }
        } else {
            Op::DeleteForMe {
                chat: found.chat_jid.clone(),
                message_id: input.message_id,
                sender: (!input.for_everyone && is_group(&target))
                    .then(|| found.sender_jid.clone()),
                from_me: found.from_me,
                sent_at_ms: found.sent_at_ms,
            }
        };
        let outcome = self.go(class, &allow_key(&target), &prompt, op).await?;
        if let Outcome::Done(_) = &outcome {
            self.inbox.removed(chat, message_id);
        }
        done(outcome)
    }

    /// Sends read receipts.
    ///
    /// # Errors
    /// The gate refused it, or WhatsApp didn't take the receipt.
    pub async fn mark_read(&self, input: ReadInput) -> Result<SendReport, ToolFail> {
        let target = parse_chat(&input.chat_jid)?;
        let chats = self.chats_of(&target).await?;
        let (chat, items) = if let Some(message_id) = input.message_id.filter(|id| !id.is_empty()) {
            let found = self
                .store
                .find_message(message_id.clone(), chats)
                .await
                .map_err(|_| store_failed())?
                .ok_or_else(|| {
                    sentence(format!("There's no message {message_id} in this chat."))
                })?;
            if found.from_me {
                return Err(sentence("A read receipt is for someone else's message."));
            }
            (
                found.chat_jid.clone(),
                vec![(found.message_id.clone(), sender_for(&found))],
            )
        } else {
            let mut chosen = None;
            for chat in chats {
                let unread = self
                    .store
                    .unread(chat.clone())
                    .await
                    .map_err(|_| store_failed())?;
                if unread.is_empty() {
                    continue;
                }
                let items = unread
                    .into_iter()
                    .map(|item| {
                        let sender = chat.ends_with("@g.us").then_some(item.sender_jid);
                        (item.message_id, sender)
                    })
                    .collect();
                chosen = Some((chat, items));
                break;
            }
            let Some(chosen) = chosen else {
                return Ok(SendReport {
                    status: "sent".to_owned(),
                    message: "There were no unread messages in this chat.".to_owned(),
                    message_id: None,
                });
            };
            chosen
        };
        let label = self.label(&target).await?;
        let count = items.len();
        let ids: Vec<String> = items.iter().map(|(id, _)| id.clone()).collect();
        self.go(
            Class::Send,
            &allow_key(&target),
            &format!("Mark messages as read in {label}?"),
            Op::MarkRead {
                chat: chat.clone(),
                items,
            },
        )
        .await?;
        self.store
            .mark_read(chat, ids)
            .await
            .map_err(|_| store_failed())?;
        Ok(SendReport {
            status: "sent".to_owned(),
            message: format!("Marked {count} messages as read in {label}."),
            message_id: None,
        })
    }

    /// Shows typing, recording, or clears it. This does not ask and is not rate limited.
    ///
    /// # Errors
    /// WhatsApp didn't take it.
    pub async fn presence(&self, input: PresenceInput) -> Result<SendReport, ToolFail> {
        let target = parse_chat(&input.chat_jid)?;
        let state = match input.state {
            PresenceName::Typing => Presence::Typing,
            PresenceName::Recording => Presence::Recording,
            PresenceName::Paused => Presence::Paused,
        };
        let outcome = self
            .sender
            .perform(Op::Presence {
                chat: jid_of(&target),
                state,
            })
            .await
            .map_err(from_act)?;
        done(outcome)
    }

    /// Sends a poll.
    ///
    /// # Errors
    /// The gate refused it, the poll is invalid, or WhatsApp didn't take it.
    pub async fn poll(&self, input: PollInput) -> Result<SendReport, ToolFail> {
        if input.question.trim().is_empty() {
            return Err(sentence("The poll question is empty."));
        }
        if !(2..=12).contains(&input.options.len()) {
            return Err(sentence("A poll needs 2 to 12 options."));
        }
        if input.selectable < 1
            || input.selectable > u32::try_from(input.options.len()).unwrap_or(1)
        {
            return Err(sentence(
                "selectable is how many options a person may pick, from 1 up to the number of options.",
            ));
        }
        let target = parse_recipient(&input.recipient)?;
        let label = self.label(&target).await?;
        let prompt = format!(
            "Send this poll to {label}?\n\n{}\n{}",
            input.question,
            input.options.join("\n")
        );
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::Poll {
                    to: recipient_of(&target),
                    question: input.question,
                    options: input.options,
                    selectable: input.selectable,
                },
            )
            .await?;
        self.sent(&label, outcome, "Sent the poll to")
    }

    /// Sends a location.
    ///
    /// # Errors
    /// The gate refused it, the coordinates are out of range, or WhatsApp didn't take it.
    pub async fn location(&self, input: LocationInput) -> Result<SendReport, ToolFail> {
        if !(-90.0..=90.0).contains(&input.latitude) || !(-180.0..=180.0).contains(&input.longitude)
        {
            return Err(sentence(
                "latitude is from -90 to 90 and longitude is from -180 to 180.",
            ));
        }
        let target = parse_recipient(&input.recipient)?;
        let label = self.label(&target).await?;
        let prompt = gate::location_prompt(
            &label,
            input.latitude,
            input.longitude,
            input.name.as_deref(),
            input.address.as_deref(),
        );
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::Location {
                    to: recipient_of(&target),
                    latitude: input.latitude,
                    longitude: input.longitude,
                    name: input.name,
                    address: input.address,
                },
            )
            .await?;
        self.sent(&label, outcome, "Sent the location to")
    }

    /// Sends a contact card.
    ///
    /// # Errors
    /// The gate refused it, or WhatsApp didn't take it.
    pub async fn contact(&self, input: ContactInput) -> Result<SendReport, ToolFail> {
        if input.name.trim().is_empty() {
            return Err(sentence("The contact needs a name."));
        }
        let digits: String = input.phone.chars().filter(char::is_ascii_digit).collect();
        if !(7..=15).contains(&digits.len()) {
            return Err(sentence("`phone` should be a phone number."));
        }
        let target = parse_recipient(&input.recipient)?;
        let label = self.label(&target).await?;
        let prompt = format!(
            "Send this contact to {label}?\n\n{}\n{}",
            input.name, input.phone
        );
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::Contact {
                    to: recipient_of(&target),
                    name: input.name,
                    phone: input.phone,
                },
            )
            .await?;
        self.sent(&label, outcome, "Sent the contact to")
    }

    /// The groups the user is in. Falls back to the saved list when WhatsApp is offline.
    ///
    /// # Errors
    /// The database can't be read.
    pub async fn list_groups(&self) -> Result<GroupList, ToolFail> {
        match self.sender.perform(Op::ListGroups).await {
            Ok(Outcome::Groups(groups)) => Ok(GroupList {
                groups: groups
                    .into_iter()
                    .map(|group| NamedJid {
                        jid: group.jid,
                        name: group.name,
                    })
                    .collect(),
                message: "Groups you're in.".to_owned(),
            }),
            Err(ActError::Send(SendFailure::Offline)) => {
                let groups = self
                    .store
                    .saved_groups()
                    .await
                    .map_err(|_| store_failed())?;
                Ok(GroupList {
                    groups: groups
                        .into_iter()
                        .map(|(jid, name)| NamedJid { jid, name })
                        .collect(),
                    message: "WhatsApp isn't connected, so this is the saved list.".to_owned(),
                })
            }
            Err(error) => Err(from_act(error)),
            Ok(_) => Err(sentence(
                "WhatsApp answered in a way this tool doesn't use.",
            )),
        }
    }

    /// One group's name, members, settings, and invite link when the user is an admin.
    ///
    /// # Errors
    /// WhatsApp isn't connected, or the jid isn't a group.
    pub async fn group_info(&self, input: GroupQuery) -> Result<GroupReport, ToolFail> {
        let target = parse_chat(&input.jid)?;
        if !is_group(&target) {
            return Err(sentence("jid should be a group, like 1203...@g.us."));
        }
        let Outcome::Group(group) = self
            .sender
            .perform(Op::GroupInfo {
                jid: jid_of(&target),
            })
            .await
            .map_err(from_act)?
        else {
            return Err(sentence(
                "WhatsApp answered in a way this tool doesn't use.",
            ));
        };
        let mut members = Vec::with_capacity(group.members.len());
        for member in group.members {
            let name = match &member.number {
                Some(number) => self
                    .store
                    .name_for(number.clone())
                    .await
                    .map_err(|_| store_failed())?,
                None => None,
            };
            members.push(MemberReport {
                jid: member.jid,
                number: member.number,
                name,
                admin: member.admin,
            });
        }
        Ok(GroupReport {
            jid: group.jid,
            name: group.name,
            description: group.description,
            members,
            only_admins_can_send: group.only_admins_send,
            only_admins_can_edit: group.only_admins_edit,
            approval_to_join: group.approval_to_join,
            who_can_add: group.who_can_add,
            invite_link: group.invite_link,
            invite_link_reason: group.invite_link_reason,
        })
    }

    /// Creates a group.
    ///
    /// # Errors
    /// The gate refused it, or WhatsApp didn't create it.
    pub async fn create_group(&self, input: CreateGroup) -> Result<SendReport, ToolFail> {
        if input.name.trim().is_empty() {
            return Err(sentence("A group needs a name."));
        }
        let prompt = format!(
            "Create a group named {}?\n\n{}",
            input.name.trim(),
            self.people_lines(&input.members).await?
        );
        let outcome = self
            .go(
                Class::Send,
                "",
                &prompt,
                Op::CreateGroup {
                    name: input.name.trim().to_owned(),
                    members: input.members,
                },
            )
            .await?;
        done(outcome)
    }

    /// Changes a group's name, description, or picture.
    ///
    /// # Errors
    /// The gate refused it, the picture can't be read, or WhatsApp didn't take it.
    pub async fn update_group(&self, input: UpdateGroup) -> Result<SendReport, ToolFail> {
        if input.name.is_none() && input.description.is_none() && input.picture.is_none() {
            return Err(sentence(
                "Say what to change: name, description, or picture.",
            ));
        }
        if input
            .name
            .as_ref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err(sentence("A group's name can't be empty."));
        }
        let target = parse_chat(&input.jid)?;
        if !is_group(&target) {
            return Err(sentence("jid should be a group, like 1203...@g.us."));
        }
        self.will_send(Class::Send, &allow_key(&target))?;
        let picture = match input.picture {
            Some(path) => {
                let bytes = load_path(Path::new(&path))?
                    .into_bytes("A group picture can be at most 16 MB, so it wasn't changed.")
                    .await?;
                let jpeg =
                    tokio::task::spawn_blocking(move || whatsapp_core::picture::prepare(&bytes))
                        .await
                        .map_err(|_| sentence("Couldn't read that picture."))?
                        .map_err(|error| sentence(error.to_string()))?;
                Some(jpeg)
            }
            None => None,
        };
        let label = self.label(&target).await?;
        let prompt = format!("Update the group {label}?");
        let outcome = self
            .go(
                Class::Send,
                &allow_key(&target),
                &prompt,
                Op::UpdateGroup {
                    jid: jid_of(&target),
                    name: input.name,
                    description: input.description,
                    picture,
                },
            )
            .await?;
        done(outcome)
    }

    /// Adds people to a group.
    ///
    /// # Errors
    /// The gate refused it, or WhatsApp didn't take it.
    pub async fn add_participants(&self, input: Participants) -> Result<SendReport, ToolFail> {
        self.members(input, true).await
    }

    /// Removes people from a group. This always asks.
    ///
    /// # Errors
    /// Destructive actions are off, the user declines, or WhatsApp didn't take it.
    pub async fn remove_participants(&self, input: Participants) -> Result<SendReport, ToolFail> {
        self.members(input, false).await
    }

    /// Makes people admins. This always asks.
    ///
    /// # Errors
    /// The user declines, or WhatsApp didn't take it.
    pub async fn promote_admins(&self, input: Participants) -> Result<SendReport, ToolFail> {
        self.admins(input, true).await
    }

    /// Takes admin away. This always asks.
    ///
    /// # Errors
    /// Destructive actions are off, the user declines, or WhatsApp didn't take it.
    pub async fn demote_admins(&self, input: Participants) -> Result<SendReport, ToolFail> {
        self.admins(input, false).await
    }

    /// Leaves a group. This always asks.
    ///
    /// # Errors
    /// Destructive actions are off, the user declines, or WhatsApp didn't take it.
    pub async fn leave_group(&self, input: LeaveGroup) -> Result<SendReport, ToolFail> {
        let target = parse_chat(&input.jid)?;
        if !is_group(&target) {
            return Err(sentence("jid should be a group, like 1203...@g.us."));
        }
        self.will_send(Class::Destructive, &allow_key(&target))?;
        let label = self.label(&target).await?;
        let outcome = self
            .go(
                Class::Destructive,
                &allow_key(&target),
                &gate::leave_prompt(&label),
                Op::LeaveGroup {
                    jid: jid_of(&target),
                },
            )
            .await?;
        done(outcome)
    }

    /// Blocks a contact. This always asks.
    ///
    /// # Errors
    /// Destructive actions are off, the user declines, or WhatsApp didn't take it.
    pub async fn block_contact(&self, input: BlockContact) -> Result<SendReport, ToolFail> {
        self.set_blocked(input, true).await
    }

    /// Unblocks a contact. This always asks.
    ///
    /// # Errors
    /// The user declines, or WhatsApp didn't take it.
    pub async fn unblock_contact(&self, input: BlockContact) -> Result<SendReport, ToolFail> {
        self.set_blocked(input, false).await
    }

    /// People this account has blocked.
    ///
    /// # Errors
    /// WhatsApp isn't connected, or it didn't answer.
    pub async fn blocklist(&self) -> Result<BlockList, ToolFail> {
        let Outcome::Blocklist(entries) =
            self.sender.perform(Op::Blocklist).await.map_err(from_act)?
        else {
            return Err(sentence(
                "WhatsApp answered in a way this tool doesn't use.",
            ));
        };
        let mut blocked = Vec::with_capacity(entries.len());
        for entry in entries {
            let face = self
                .store
                .face(entry.jid.clone(), entry.number.clone())
                .await
                .map_err(|_| store_failed())?;
            blocked.push(BlockedPerson {
                jid: entry.jid,
                number: face.number.or(entry.number),
                name: face.name,
            });
        }
        let message = if blocked.is_empty() {
            "Nobody is blocked."
        } else {
            "People you've blocked."
        };
        Ok(BlockList {
            blocked,
            message: message.to_owned(),
        })
    }

    /// The user's name, about text, and picture URL.
    ///
    /// # Errors
    /// WhatsApp isn't connected.
    pub async fn profile(&self) -> Result<ProfileReport, ToolFail> {
        match self.sender.perform(Op::Profile).await.map_err(from_act)? {
            Outcome::Profile(profile) => Ok(ProfileReport {
                name: profile.name,
                about: profile.about,
                picture_url: profile.picture_url,
            }),
            _ => Err(sentence(
                "WhatsApp answered in a way this tool doesn't use.",
            )),
        }
    }

    /// Sets the user's about text.
    ///
    /// # Errors
    /// The gate refused it, or WhatsApp didn't take it.
    pub async fn set_status(&self, input: StatusText) -> Result<SendReport, ToolFail> {
        let text = input.text.trim();
        if text.is_empty() {
            return Err(sentence("The about text is empty."));
        }
        if text.chars().count() > 139 {
            return Err(sentence("An about text can be at most 139 characters."));
        }
        let prompt = format!("Set your about text?\n\n{text}");
        let outcome = self
            .go(
                Class::Send,
                "",
                &prompt,
                Op::SetStatus {
                    text: text.to_owned(),
                },
            )
            .await?;
        done(outcome)
    }

    async fn members(&self, input: Participants, add: bool) -> Result<SendReport, ToolFail> {
        if input.participants.is_empty() {
            return Err(sentence("Say who."));
        }
        let target = parse_chat(&input.jid)?;
        if !is_group(&target) {
            return Err(sentence("jid should be a group, like 1203...@g.us."));
        }
        let class = if add { Class::Send } else { Class::Destructive };
        self.will_send(class, &allow_key(&target))?;
        let label = self.label(&target).await?;
        let people = self.people_lines(&input.participants).await?;
        let (prompt, op) = if add {
            (
                format!("Add these people to {label}?\n\n{people}"),
                Op::AddParticipants {
                    jid: jid_of(&target),
                    members: input.participants,
                },
            )
        } else {
            (
                gate::remove_prompt(&label, &people),
                Op::RemoveParticipants {
                    jid: jid_of(&target),
                    members: input.participants,
                },
            )
        };
        let outcome = self.go(class, &allow_key(&target), &prompt, op).await?;
        done(outcome)
    }

    async fn admins(&self, input: Participants, promote: bool) -> Result<SendReport, ToolFail> {
        if input.participants.is_empty() {
            return Err(sentence("Say who."));
        }
        let target = parse_chat(&input.jid)?;
        if !is_group(&target) {
            return Err(sentence("jid should be a group, like 1203...@g.us."));
        }
        let class = if promote {
            Class::Ask
        } else {
            Class::Destructive
        };
        self.will_send(class, &allow_key(&target))?;
        let label = self.label(&target).await?;
        let people = self.people_lines(&input.participants).await?;
        let (prompt, op) = if promote {
            (
                gate::promote_prompt(&label, &people),
                Op::PromoteAdmins {
                    jid: jid_of(&target),
                    members: input.participants,
                },
            )
        } else {
            (
                gate::demote_prompt(&label, &people),
                Op::DemoteAdmins {
                    jid: jid_of(&target),
                    members: input.participants,
                },
            )
        };
        let outcome = self.go(class, &allow_key(&target), &prompt, op).await?;
        done(outcome)
    }

    async fn people_lines(&self, participants: &[String]) -> Result<String, ToolFail> {
        let mut lines = Vec::with_capacity(participants.len());
        for raw in participants {
            let line = match parse_chat(raw) {
                Ok(Target::Number(number)) => self.label(&Target::Number(number)).await?,
                _ => raw.trim().to_owned(),
            };
            lines.push(line);
        }
        Ok(lines.join("\n"))
    }

    async fn set_blocked(&self, input: BlockContact, block: bool) -> Result<SendReport, ToolFail> {
        let contact = parse_person(&input.jid)?;
        let label = self.contact_label(&contact).await?;
        let (class, prompt, op) = if block {
            (
                Class::Destructive,
                gate::block_prompt(&label),
                Op::Block { who: contact.who() },
            )
        } else {
            (
                Class::Ask,
                gate::unblock_prompt(&label),
                Op::Unblock { who: contact.who() },
            )
        };
        let outcome = self.go(class, &contact.who(), &prompt, op).await?;
        done(outcome)
    }

    async fn contact_label(&self, contact: &ContactRef) -> Result<String, ToolFail> {
        match contact {
            ContactRef::Number(number) => self.label(&Target::Number(number.clone())).await,
            ContactRef::Lid(jid) => {
                let face = self
                    .store
                    .face(jid.clone(), None)
                    .await
                    .map_err(|_| store_failed())?;
                let fallback = jid.trim_end_matches("@lid");
                let number = face.number.unwrap_or_else(|| fallback.to_owned());
                Ok(gate::chat_label(
                    face.name.as_deref(),
                    Some(number.as_str()),
                    false,
                ))
            }
        }
    }

    fn will_send(&self, class: Class, recipient: &str) -> Result<(), ToolFail> {
        match screen(self, class, recipient) {
            Verdict::Stop(message) => Err(ToolFail::Sentence(message)),
            Verdict::Ask | Verdict::Open => Ok(()),
        }
    }

    async fn go(
        &self,
        class: Class,
        recipient: &str,
        prompt: &str,
        op: Op,
    ) -> Result<Outcome, ToolFail> {
        match screen(self, class, recipient) {
            Verdict::Stop(message) => return Err(ToolFail::Sentence(message)),
            Verdict::Ask => self.confirm(prompt).await?,
            Verdict::Open => {}
        }
        // Before its turn, so a long upload doesn't hold up other messages
        self.next_send().await?;
        let op = self.sender.upload(op).await.map_err(from_act)?;
        let _guard = self.send_lock.lock().await;
        let wait = self.next_send().await?;
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        self.store
            .record_send(Utc::now().timestamp_millis())
            .await
            .map_err(|_| store_failed())?;
        self.sender.perform(op).await.map_err(from_act)
    }

    /// How long the next message has to wait, or why it can't go out at all.
    async fn next_send(&self) -> Result<Duration, ToolFail> {
        let now = Utc::now();
        let counts = self
            .store
            .send_counts(now.timestamp_millis())
            .await
            .map_err(|_| store_failed())?;
        gate::next_send(
            now,
            windows_of(counts),
            self.config.max_sends_per_minute,
            self.config.max_sends_per_day,
            self.gap.duration(),
        )
        .map_err(|block| ToolFail::Sentence(block.message()))
    }

    async fn confirm(&self, prompt: &str) -> Result<(), ToolFail> {
        match confirm::ROUND.try_with(Clone::clone) {
            Ok(round) if round.channel == confirm::Channel::Mrtr => {
                self.ask_mrtr(prompt, &round).await
            }
            Ok(round) if round.channel == confirm::Channel::CantAsk => Err(self.cant_ask()),
            Ok(_) | Err(_) => self.elicit(prompt).await,
        }
    }

    async fn ask_mrtr(&self, prompt: &str, round: &confirm::Round) -> Result<(), ToolFail> {
        let state = round.state.as_deref().filter(|state| !state.is_empty());
        let response = round
            .responses
            .as_ref()
            .and_then(|responses| responses.get(confirm::REQUEST_KEY));
        match (state, response) {
            (None, None) => self.fresh_ask(prompt, round),
            (Some(state), Some(raw)) => self.resume(state, raw, round).await,
            _ => Err(sentence(gate::NOT_VALID)),
        }
    }

    fn fresh_ask(&self, prompt: &str, round: &confirm::Round) -> Result<(), ToolFail> {
        let params = self.form_params(prompt)?;
        let state = self
            .sealer
            .issue(&round.tool, &round.arguments)
            .map_err(|_| sentence("Couldn't ask for confirmation."))?;
        let mut requests = InputRequests::new();
        requests.insert(
            confirm::REQUEST_KEY.to_owned(),
            InputRequest::Elicitation(ElicitRequest::new(params)),
        );
        Err(ToolFail::Pending(Box::new(InputRequiredResult::new(
            Some(requests),
            Some(state),
        ))))
    }

    async fn resume(
        &self,
        state: &str,
        raw: &serde_json::Value,
        round: &confirm::Round,
    ) -> Result<(), ToolFail> {
        let id = match self.sealer.open(state, &round.tool, &round.arguments) {
            Ok(id) => id,
            Err(error) => {
                tracing::debug!("confirmation state rejected: {error}");
                return Err(sentence(gate::NOT_VALID));
            }
        };
        let action = match serde_json::from_value::<rmcp::model::ElicitResult>(raw.clone()) {
            Ok(result) => result.action,
            Err(_) => return Err(sentence(gate::NOT_VALID)),
        };
        let now = Utc::now().timestamp_millis();
        let fresh = self
            .store
            .spend_confirmation(id, now.saturating_add(confirm::TTL_MS), now)
            .await
            .map_err(|_| store_failed())?;
        if !fresh {
            return Err(sentence(gate::ALREADY_USED));
        }
        decided(&action)
    }

    async fn elicit(&self, prompt: &str) -> Result<(), ToolFail> {
        if !legacy_form(self.peer) {
            return Err(self.cant_ask());
        }
        let params = self.form_params(prompt)?;
        let result = self
            .peer
            .create_elicitation(params)
            .await
            .map_err(|_| self.cant_ask())?;
        decided(&result.action)
    }

    fn form_params(&self, prompt: &str) -> Result<ElicitRequestParams, ToolFail> {
        let schema = ElicitationSchema::builder()
            .optional_bool("go_ahead", false)
            .build()
            .map_err(|_| self.cant_ask())?;
        Ok(ElicitRequestParams::FormElicitationParams {
            meta: None,
            message: prompt.to_owned(),
            requested_schema: schema,
        })
    }

    fn cant_ask(&self) -> ToolFail {
        ToolFail::Sentence(gate::needs_confirmation(
            &self.config_path.display().to_string(),
        ))
    }

    async fn label(&self, target: &Target) -> Result<String, ToolFail> {
        let (jid, number) = match target {
            Target::Number(number) => (format!("{number}@s.whatsapp.net"), Some(number.clone())),
            Target::Group(id) => (id.clone(), None),
        };
        let face = self
            .store
            .face(jid.clone(), number.clone())
            .await
            .map_err(|_| store_failed())?;
        if is_group(target) {
            let stored = face.name.filter(|name| !name.trim().is_empty());
            let name = match stored {
                Some(name) => Some(name),
                None => self.group_name(&jid).await,
            };
            return Ok(gate::chat_label(name.as_deref(), Some(&jid), true));
        }
        let number = face.number.or(number);
        Ok(gate::chat_label(
            face.name.as_deref(),
            number.as_deref(),
            false,
        ))
    }

    /// The name WhatsApp has for a group that isn't in the local store.
    async fn group_name(&self, jid: &str) -> Option<String> {
        let outcome = self
            .sender
            .perform(Op::GroupInfo {
                jid: jid.to_owned(),
            })
            .await
            .ok()?;
        let Outcome::Group(facts) = outcome else {
            return None;
        };
        facts.name.filter(|name| !name.trim().is_empty())
    }

    async fn quote(
        &self,
        target: &Target,
        reply_to: Option<String>,
    ) -> Result<Option<Quote>, ToolFail> {
        let Some(message_id) = reply_to.filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        let found = self.message_in(target, &message_id).await?;
        Ok(Some(Quote {
            message_id,
            sender_jid: found.sender_jid,
            text: found.body,
        }))
    }

    async fn message_in(
        &self,
        target: &Target,
        message_id: &str,
    ) -> Result<store::KeptMessage, ToolFail> {
        let chats = self.chats_of(target).await?;
        self.store
            .find_message(message_id.to_owned(), chats)
            .await
            .map_err(|_| store_failed())?
            .ok_or_else(|| sentence(format!("There's no message {message_id} in this chat.")))
    }

    async fn own_message(
        &self,
        target: &Target,
        message_id: &str,
    ) -> Result<store::KeptMessage, ToolFail> {
        let found = self.message_in(target, message_id).await?;
        if !found.from_me {
            return Err(sentence("That message isn't yours, so it can't be edited."));
        }
        Ok(found)
    }

    async fn chats_of(&self, target: &Target) -> Result<Vec<String>, ToolFail> {
        match target {
            Target::Group(id) => Ok(vec![id.clone()]),
            Target::Number(number) => self
                .store
                .chat_jids(number.clone())
                .await
                .map_err(|_| store_failed()),
        }
    }

    fn sent(&self, label: &str, outcome: Outcome, verb: &str) -> Result<SendReport, ToolFail> {
        let Outcome::Sent(delivery) = outcome else {
            return Err(sentence(
                "WhatsApp answered in a way this tool doesn't use.",
            ));
        };
        self.remember(&delivery);
        Ok(SendReport {
            status: "sent".to_owned(),
            message: format!("{verb} {label}. WhatsApp id: {}.", delivery.message_id),
            message_id: Some(delivery.message_id),
        })
    }

    fn remember(&self, delivery: &Delivery) {
        let sender_jid = self.number.as_deref().map_or_else(
            || "me".to_owned(),
            |number| format!("{number}@s.whatsapp.net"),
        );
        self.inbox.sent(store::Sent {
            chat: delivery.chat.clone(),
            message_id: delivery.message_id.clone(),
            sender_jid,
            text: delivery.text.clone(),
            reply_to: delivery.reply_to.clone(),
            mentions: delivery.mentions.clone(),
            at: Utc::now(),
            kind: delivery.kind,
            file_name: delivery.file_name.clone(),
            media: delivery.media.clone(),
        });
    }
}

fn done(outcome: Outcome) -> Result<SendReport, ToolFail> {
    match outcome {
        Outcome::Done(message) => Ok(SendReport {
            status: "sent".to_owned(),
            message,
            message_id: None,
        }),
        _ => Err(sentence(
            "WhatsApp answered in a way this tool doesn't use.",
        )),
    }
}

fn screen(act: &Act<'_>, class: Class, recipient: &str) -> Verdict {
    let path = act.config_path.display().to_string();
    gate::screen(&Policy {
        mode: act.config.send,
        destructive: act.config.destructive,
        allow: &act.config.allow_send_to,
        recipient,
        class,
        can_ask: ask_channel(act).can_ask(),
        config_path: &path,
    })
}

fn ask_channel(act: &Act<'_>) -> confirm::Channel {
    confirm::ROUND
        .try_with(|round| round.channel)
        .unwrap_or_else(|_| {
            let info = act.peer.peer_info();
            confirm::channel(
                info.as_ref().map(|info| &info.protocol_version),
                info.as_ref().map(|info| &info.capabilities),
            )
        })
}

fn legacy_form(peer: &Peer<RoleServer>) -> bool {
    peer.supported_elicitation_modes()
        .contains(&ElicitationMode::Form)
}

fn decided(action: &ElicitationAction) -> Result<(), ToolFail> {
    match action {
        ElicitationAction::Accept => Ok(()),
        ElicitationAction::Decline => Err(sentence(gate::DECLINED)),
        ElicitationAction::Cancel => Err(sentence(gate::CANCELLED)),
        _ => Err(sentence(gate::NOT_VALID)),
    }
}

fn windows_of(counts: store::SendCounts) -> Windows {
    Windows {
        last: counts.last_ms.and_then(DateTime::from_timestamp_millis),
        minute_count: counts.minute_count,
        minute_oldest: counts
            .minute_oldest_ms
            .and_then(DateTime::from_timestamp_millis),
        day_count: counts.day_count,
        day_oldest: counts
            .day_oldest_ms
            .and_then(DateTime::from_timestamp_millis),
    }
}

fn from_act(error: ActError) -> ToolFail {
    match error {
        ActError::Send(SendFailure::Rejected(code)) => ToolFail::Report(SendReport {
            status: "rejected".to_owned(),
            message: format!(
                "WhatsApp rejected this (error {code}). It was not sent. Check the chat, then try a different message."
            ),
            message_id: None,
        }),
        ActError::Send(SendFailure::Unconfirmed) => ToolFail::Report(SendReport {
            status: "unconfirmed".to_owned(),
            message: "WhatsApp didn't confirm this, so it may or may not have gone out. Check the chat before sending it again.".to_owned(),
            message_id: None,
        }),
        ActError::Send(other) => ToolFail::Sentence(explain(&other)),
        ActError::Say(text) => ToolFail::Sentence(text),
    }
}

fn explain(error: &SendFailure) -> String {
    match error {
        SendFailure::Offline => {
            "WhatsApp isn't connected. Wait until get_status says connected, then try again."
                .to_owned()
        }
        SendFailure::Connecting => {
            "WhatsApp is still connecting. Try again in a few seconds.".to_owned()
        }
        SendFailure::NotLinked => {
            "WhatsApp isn't linked. Run `whatsapp-mcp login` in a terminal.".to_owned()
        }
        SendFailure::Unreachable | SendFailure::Failed => {
            format!("{error} Check get_status and try again.")
        }
        other => other.to_string(),
    }
}

fn sentence(text: impl Into<String>) -> ToolFail {
    ToolFail::Sentence(text.into())
}

fn store_failed() -> ToolFail {
    sentence("Couldn't read the local database. Try again.")
}

fn parse_recipient(raw: &str) -> Result<Target, ToolFail> {
    parse_chat(raw).map_err(|_| sentence("recipient is a phone number or a jid like 1203...@g.us."))
}

/// A contact a block tool can name. A group is refused before this exists.
#[derive(Debug)]
enum ContactRef {
    Number(String),
    Lid(String),
}

impl ContactRef {
    fn who(&self) -> String {
        match self {
            Self::Number(number) | Self::Lid(number) => number.clone(),
        }
    }
}

fn parse_person(raw: &str) -> Result<ContactRef, ToolFail> {
    let raw = raw.trim();
    if raw.ends_with("@g.us") || raw.ends_with("@broadcast") || raw.ends_with("@newsletter") {
        return Err(sentence(
            "Give a phone number or a contact jid, not a group.",
        ));
    }
    if let Some(id) = raw.strip_suffix("@lid") {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            return Err(sentence(
                "That isn't a contact jid. It looks like 123...@lid.",
            ));
        }
        return Ok(ContactRef::Lid(format!("{id}@lid")));
    }
    match parse_chat(raw)? {
        Target::Number(number) => Ok(ContactRef::Number(number)),
        Target::Group(_) => Err(sentence(
            "Give a phone number or a contact jid, not a group.",
        )),
    }
}

fn parse_chat(raw: &str) -> Result<Target, ToolFail> {
    let raw = raw.trim();
    if let Some(id) = raw.strip_suffix("@g.us") {
        if id.is_empty() || id.contains('@') {
            return Err(sentence(
                "That isn't a group jid. It looks like 1203...@g.us.",
            ));
        }
        return Ok(Target::Group(format!("{id}@g.us")));
    }
    if raw.ends_with("@lid") {
        return Err(sentence(
            "Give a phone number or a group jid. A hidden id can't be used here.",
        ));
    }
    let source = raw.strip_suffix("@s.whatsapp.net").unwrap_or(raw);
    let digits: String = source.chars().filter(char::is_ascii_digit).collect();
    let phone_chars = source
        .chars()
        .all(|c| c.is_ascii_digit() || c == '+' || c == ' ' || c == '-');
    if (7..=15).contains(&digits.len()) && phone_chars {
        return Ok(Target::Number(digits));
    }
    Err(sentence("Give a phone number or a jid like 1203...@g.us."))
}

const fn is_group(target: &Target) -> bool {
    matches!(target, Target::Group(_))
}

fn allow_key(target: &Target) -> String {
    match target {
        Target::Number(number) => number.clone(),
        Target::Group(id) => id.clone(),
    }
}

fn jid_of(target: &Target) -> String {
    match target {
        Target::Number(number) => format!("{number}@s.whatsapp.net"),
        Target::Group(id) => id.clone(),
    }
}

fn recipient_of(target: &Target) -> Recipient {
    match target {
        Target::Number(number) => Recipient::Number(number.clone()),
        Target::Group(id) => Recipient::Group(id.clone()),
    }
}

fn as_chat(target: &Target) -> Chat {
    match target {
        Target::Number(number) => Chat::Number(number.clone()),
        Target::Group(id) => Chat::Group(id.clone()),
    }
}

fn chat_from_jid(jid: &str) -> Chat {
    if jid.ends_with("@g.us") {
        Chat::Group(jid.to_owned())
    } else if let Some(user) = jid.strip_suffix("@s.whatsapp.net") {
        Chat::Number(user.to_owned())
    } else if let Some(user) = jid.strip_suffix("@lid") {
        Chat::Lid(user.to_owned())
    } else {
        Chat::Group(jid.to_owned())
    }
}

fn sender_for(found: &store::KeptMessage) -> Option<String> {
    found
        .chat_jid
        .ends_with("@g.us")
        .then(|| found.sender_jid.clone())
}

fn check_mentions(body: &str, mentions: &[String], group: bool) -> Result<Vec<String>, ToolFail> {
    if mentions.is_empty() {
        return Ok(Vec::new());
    }
    if !group {
        return Err(sentence(
            "Mentions only work in a group. Write the message without them, or send it to a group.",
        ));
    }
    if mentions.len() > 50 {
        return Err(sentence("A message can mention at most 50 people."));
    }
    let mut out = Vec::with_capacity(mentions.len());
    for mention in mentions {
        let digits: String = mention.chars().filter(char::is_ascii_digit).collect();
        if !(7..=15).contains(&digits.len()) {
            return Err(sentence(format!(
                "`{mention}` isn't a phone number. Mentions are numbers written as @number in the text."
            )));
        }
        if !tags::written(body, &digits) {
            return Err(sentence(format!(
                "`@{digits}` has to appear in the message text."
            )));
        }
        out.push(digits);
    }
    Ok(out)
}

fn check_emoji(emoji: &str) -> Result<(), ToolFail> {
    if emoji.is_empty() {
        return Ok(());
    }
    if emoji.chars().count() > 16
        || emoji
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_alphanumeric())
    {
        return Err(sentence(
            "A reaction is one emoji, or empty to take yours back.",
        ));
    }
    Ok(())
}

async fn load_source(path: Option<&str>, url: Option<&str>) -> Result<Loaded, ToolFail> {
    match (
        path.filter(|path| !path.is_empty()),
        url.filter(|url| !url.is_empty()),
    ) {
        (Some(_), Some(_)) => Err(sentence("Give media_path or url, not both.")),
        (None, None) => Err(sentence("Give media_path or url.")),
        (Some(path), None) => load_path(Path::new(path)),
        (None, Some(url)) => {
            let fetched = fetch::file(url).await.map_err(sentence)?;
            let name = fetched.name.unwrap_or_else(|| "file".to_owned());
            Loaded::new(name, fetched.mime.as_deref(), fetched.size, fetched.file)
                .map_err(|_| sentence("Couldn't read the downloaded file."))
        }
    }
}

fn load_path(path: &Path) -> Result<Loaded, ToolFail> {
    let unopened = |_| sentence(format!("Couldn't open {}. Check the path.", path.display()));
    let file = std::fs::File::open(path).map_err(unopened)?;
    let meta = file.metadata().map_err(unopened)?;
    if !meta.is_file() {
        return Err(sentence(format!("{} isn't a file.", path.display())));
    }
    if meta.len() > SEND_MAX {
        return Err(sentence(fetch::TOO_LARGE));
    }
    if meta.len() == 0 {
        return Err(sentence("The file is empty, so it wasn't sent."));
    }
    let name = path.file_name().map_or_else(
        || "file".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    Loaded::new(name, None, meta.len(), file).map_err(unopened)
}

/// Reads into `buffer` until it's full or the file ends, giving how much it read.
fn fill(file: &mut std::fs::File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

async fn prepare_voice(bytes: Vec<u8>) -> Result<Vec<u8>, ToolFail> {
    let ffmpeg = audio::ffmpeg_on_path(std::env::var("PATH").ok().as_deref());
    match audio::audio_plan(audio::is_ogg_opus(&bytes), ffmpeg) {
        AudioPlan::Send => Ok(bytes),
        AudioPlan::NeedFfmpeg => Err(sentence(audio::ffmpeg_needed())),
        AudioPlan::Convert => {
            let converted = tokio::task::spawn_blocking(move || audio::convert_to_opus(&bytes))
                .await
                .map_err(|_| sentence(audio::ffmpeg_needed()))?
                .map_err(sentence)?;
            if converted.len() > FILE_MAX {
                return Err(sentence(VOICE_TOO_LARGE));
            }
            Ok(converted)
        }
    }
}

fn mime_of(name: &str, bytes: &[u8], hinted: Option<&str>) -> String {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg".to_owned();
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png".to_owned();
    }
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf".to_owned();
    }
    if audio::is_ogg_opus(bytes) {
        return "audio/ogg".to_owned();
    }
    if let Some(hint) = hinted.map(bare_mime).filter(|hint| !hint.is_empty()) {
        return hint.to_owned();
    }
    extension_mime(name).to_owned()
}

fn bare_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

fn extension_mime(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("mp4") => "video/mp4",
        Some("3gp") => "video/3gpp",
        Some("ogg" | "opus") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("aac") => "audio/aac",
        Some("amr") => "audio/amr",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("csv") => "text/csv",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("ppt") => "application/vnd.ms-powerpoint",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lharries_parameter_names_deserialize() {
        let message: SendMessage =
            serde_json::from_str(r#"{"recipient":"15551230000","message":"hi"}"#).unwrap();
        assert_eq!(message.recipient, "15551230000");
        assert_eq!(message.message, "hi");
        assert!(message.reply_to.is_none());
        assert_eq!(message.mentions, Vec::<String>::new());

        let file: SendFile =
            serde_json::from_str(r#"{"recipient":"15551230000","media_path":"/tmp/a.png"}"#)
                .unwrap();
        assert_eq!(file.media_path.as_deref(), Some("/tmp/a.png"));
        assert!(file.url.is_none());

        let audio: SendAudio =
            serde_json::from_str(r#"{"recipient":"15551230000","media_path":"/tmp/a.ogg"}"#)
                .unwrap();
        assert_eq!(audio.media_path.as_deref(), Some("/tmp/a.ogg"));
    }

    fn temporary(name: &str, contents: &[u8], length: u64) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("whatsapp-mcp-{}-{name}", std::process::id()));
        let mut file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut file, contents).unwrap();
        file.set_len(length).unwrap();
        path
    }

    fn told(result: Result<Loaded, ToolFail>) -> String {
        match result {
            Err(ToolFail::Sentence(text)) => text,
            _ => panic!("the file should have been refused"),
        }
    }

    #[test]
    fn a_file_s_start_then_its_name_say_its_type() {
        let word = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        assert_eq!(mime_of("scan", b"%PDF-1.7", None), "application/pdf");
        assert_eq!(mime_of("Report.DOCX", b"PK", None), word);
        assert_eq!(
            mime_of("photo.txt", b"\x89PNG\r\n\x1a\n", None),
            "image/png"
        );
        assert_eq!(mime_of("notes", b"hello", None), "application/octet-stream");
    }

    #[tokio::test]
    async fn a_file_is_read_from_disk_in_parts() {
        let mut contents = b"\x89PNG\r\n\x1a\n".to_vec();
        contents.extend((0..=u8::MAX).cycle().take(PART * 2 + 5));
        let path = temporary("photo.bin", &contents, contents.len() as u64);
        let loaded = load_path(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(loaded.mime, "image/png");
        assert_eq!(loaded.size, contents.len() as u64);
        let FileData::Parts { size, mut parts } = loaded.into_data() else {
            panic!("a file on disk is read in parts");
        };
        assert_eq!(size, contents.len() as u64);
        let mut read = Vec::new();
        while let Some(part) = parts.next().await {
            read.extend_from_slice(&part.unwrap());
        }
        assert_eq!(read, contents);
    }

    #[tokio::test]
    async fn what_cant_be_sent_is_refused_before_it_is_read() {
        let directory = told(load_path(&std::env::temp_dir()));
        assert!(directory.contains("isn't a file") || directory.contains("Couldn't open"));
        assert!(told(load_path(Path::new("/no/such/file"))).contains("Check the path"));

        let empty = temporary("empty.txt", b"", 0);
        assert!(told(load_path(&empty)).contains("empty"));
        std::fs::remove_file(&empty).unwrap();

        let recording = temporary("long.ogg", b"OggS", FILE_MAX as u64 + 1);
        let loaded = load_path(&recording).unwrap();
        std::fs::remove_file(&recording).unwrap();
        let refused = loaded.into_bytes(VOICE_TOO_LARGE).await;
        assert!(matches!(refused, Err(ToolFail::Sentence(text)) if text == VOICE_TOO_LARGE));
    }

    #[test]
    fn a_mention_has_to_be_written_in_the_text_and_only_in_a_group() {
        let number = "8801700000001";
        assert_eq!(
            check_mentions(&format!("hi @{number}"), &[number.to_owned()], true).unwrap(),
            vec![number]
        );
        assert!(check_mentions("hi", &[number.to_owned()], true).is_err());
        assert!(check_mentions(&format!("hi @{number}"), &[number.to_owned()], false).is_err());
        assert!(check_mentions(&format!("hi @{number}0"), &[number.to_owned()], true).is_err());
    }

    #[test]
    fn an_empty_reaction_is_taking_it_back_and_text_is_not_an_emoji() {
        assert!(check_emoji("").is_ok());
        assert!(check_emoji("👍").is_ok());
        assert!(check_emoji("ok").is_err());
        assert!(check_emoji("👍 x").is_err());
    }

    #[test]
    fn a_block_target_is_a_phone_or_a_lid_and_not_a_group() {
        assert!(matches!(
            parse_person("8801700000001").unwrap(),
            ContactRef::Number(number) if number == "8801700000001"
        ));
        assert!(matches!(
            parse_person("8801700000001@s.whatsapp.net").unwrap(),
            ContactRef::Number(number) if number == "8801700000001"
        ));
        assert!(matches!(
            parse_person("15551230000@lid").unwrap(),
            ContactRef::Lid(jid) if jid == "15551230000@lid"
        ));
        let ToolFail::Sentence(group) = parse_person("120363000000000000@g.us").unwrap_err() else {
            panic!("a group should be a sentence");
        };
        assert!(group.contains("not a group"), "{group}");
    }
}
