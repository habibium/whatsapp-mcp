//! Reading one chunk of a phone's history into plain records. Saving them is the app's job.

use chrono::{DateTime, TimeDelta, Utc};
use whatsapp_rust::{
    prelude::{Jid, wa},
    wacore::history_sync::{HistorySyncStream, MAX_DECOMPRESSED},
};

use crate::message::{Chat, Content, Reaction, Record, apply_reaction, chat_of_jid, content_of};

/// A message read from a chunk, before an app names its chat as it stores chats.
#[derive(Debug)]
pub struct Imported {
    /// The chat it belongs to.
    pub chat: Chat,
    /// Set when WhatsApp addressed the chat by LID, even if [`Imported::chat`] is a phone number.
    pub lid: Option<String>,
    /// WhatsApp's id for it.
    pub message_id: String,
    /// Whether the account itself sent it.
    pub from_me: bool,
    /// When it was sent.
    pub sent_at: DateTime<Utc>,
    /// When a disappearing message ends.
    pub expires_at: Option<DateTime<Utc>>,
    /// What it holds, edits and reactions in the same chunk already applied.
    pub body: Record,
}

/// The messages of one history chunk.
#[derive(Debug, Default)]
pub struct Parsed {
    /// The messages worth keeping, oldest first within each chat.
    pub messages: Vec<Imported>,
    /// From 0 to 100, how much of the history the phone has sent with this chunk.
    pub progress: Option<u32>,
    /// Edits, reactions and deletions whose message was not in this chunk.
    pub deferred: Vec<Deferred>,
}

/// A change this chunk applies to a message that arrived in another chunk.
#[derive(Debug)]
pub enum Deferred {
    /// A new text for `message_id`.
    Edit {
        /// The chat the message is in.
        chat: Chat,
        /// The LID WhatsApp used for the chat, when it addressed the chat that way.
        lid: Option<String>,
        /// The message that changed.
        message_id: String,
        /// The new text.
        text: Option<String>,
        /// Who the new text tags.
        mentions: Vec<String>,
    },
    /// A reaction on `message_id`.
    Reaction {
        /// The chat the message is in.
        chat: Chat,
        /// The LID WhatsApp used for the chat, when it addressed the chat that way.
        lid: Option<String>,
        /// The message reacted to.
        message_id: String,
        /// Who reacted, and with what.
        reaction: Reaction,
    },
    /// A deletion of `message_id`.
    Revoke {
        /// The chat the message is in.
        chat: Chat,
        /// The LID WhatsApp used for the chat, when it addressed the chat that way.
        lid: Option<String>,
        /// The message that was deleted.
        message_id: String,
    },
}

/// Reads a chunk's messages no older than `since`.
///
/// `own` is how the owner is addressed, for quoting their messages. Edits, reactions and deletions
/// in the same chunk are applied. One whose message came in another chunk is left in
/// [`Parsed::deferred`].
///
/// # Errors
/// The bytes aren't a history sync, or they don't decompress.
pub fn parse(compressed: &[u8], since: Option<DateTime<Utc>>, own: &str) -> Result<Parsed, String> {
    let mut stream = HistorySyncStream::new(compressed, MAX_DECOMPRESSED);
    let mut conversation = wa::Conversation::default();
    let mut messages = Vec::new();
    let mut deferred = Vec::new();
    let now = Utc::now();
    while stream
        .next_conversation_into(&mut conversation)
        .map_err(|error| error.to_string())?
    {
        let Some((chat, lid)) = conversation_chat(&conversation) else {
            continue;
        };
        let mut kept: Vec<Imported> = Vec::new();
        let mut edits = Vec::new();
        let mut reactions = Vec::new();
        let mut removed = Vec::new();
        for entry in &conversation.messages {
            let Some(info) = entry.message.as_option() else {
                continue;
            };
            match read_entry(info, &conversation.id, own) {
                Some(Entry::Message(message)) => {
                    let too_old = since.is_some_and(|since| message.sent_at < since);
                    let gone = message
                        .expires_at
                        .is_some_and(|expires_at| expires_at <= now);
                    if !too_old && !gone {
                        let mut imported = *message;
                        imported.chat = chat.clone();
                        imported.lid.clone_from(&lid);
                        kept.push(imported);
                    }
                }
                Some(Entry::Edit(message_id, text, mentions)) => {
                    edits.push((message_id, text, mentions));
                }
                Some(Entry::Revoke(message_id)) => removed.push(message_id),
                Some(Entry::Reaction(message_id, reaction)) => {
                    reactions.push((message_id, reaction));
                }
                None => {}
            }
        }
        for (message_id, text, mentions) in edits {
            if let Some(message) = kept
                .iter_mut()
                .find(|message| message.message_id == message_id)
            {
                message.body.text = text;
                message.body.mentions = mentions;
                message.body.edited = true;
            } else {
                deferred.push(Deferred::Edit {
                    chat: chat.clone(),
                    lid: lid.clone(),
                    message_id,
                    text,
                    mentions,
                });
            }
        }
        for (message_id, reaction) in reactions {
            if let Some(message) = kept
                .iter_mut()
                .find(|message| message.message_id == message_id)
            {
                message.body.react(reaction);
            } else {
                deferred.push(Deferred::Reaction {
                    chat: chat.clone(),
                    lid: lid.clone(),
                    message_id,
                    reaction,
                });
            }
        }
        for message_id in removed {
            if let Some(index) = kept
                .iter()
                .position(|message| message.message_id == message_id)
            {
                kept.remove(index);
            } else {
                deferred.push(Deferred::Revoke {
                    chat: chat.clone(),
                    lid: lid.clone(),
                    message_id,
                });
            }
        }
        messages.extend(kept);
    }
    let rest = stream.remainder().map_err(|error| error.to_string())?;
    Ok(Parsed {
        messages,
        progress: rest.progress,
        deferred,
    })
}

enum Entry {
    /// Its chat is filled in by the caller.
    Message(Box<Imported>),
    Edit(String, Option<String>, Vec<String>),
    Revoke(String),
    /// The id of the message reacted to, and the reaction.
    Reaction(String, Reaction),
}

/// Who a message or reaction in a conversation came from: the owner, or the participant a group
/// names, or the person a direct chat is with.
fn author(from_me: bool, participant: Option<&str>, chat_jid: &str, own: &str) -> String {
    if from_me {
        return own.to_owned();
    }
    participant
        .filter(|jid| !jid.is_empty())
        .unwrap_or(chat_jid)
        .parse::<Jid>()
        .map_or_default(|jid| jid.to_non_ad().to_string())
}

fn number_in(jid: &str) -> Option<String> {
    jid.strip_suffix("@s.whatsapp.net").map(str::to_owned)
}

/// The reactions WhatsApp gives with a message, latest first.
fn reactions_of(info: &wa::WebMessageInfo, chat_jid: &str, own: &str) -> Vec<Reaction> {
    let mut reactions = Vec::new();
    let mut given: Vec<&wa::Reaction> = info.reactions.iter().collect();
    given.sort_by_key(|reaction| reaction.sender_timestamp_ms.unwrap_or_default());
    for reaction in given {
        let Some(key) = reaction.key.as_option() else {
            continue;
        };
        let from_me = key.from_me.unwrap_or(false);
        let sender_jid = author(from_me, key.participant.as_deref(), chat_jid, own);
        apply_reaction(
            &mut reactions,
            Reaction {
                sender_number: number_in(&sender_jid),
                sender_jid,
                from_me,
                emoji: reaction.text.as_deref().map_or("", str::trim).to_owned(),
            },
        );
    }
    reactions
}

/// One message of the conversation `chat_jid` names.
fn read_entry(info: &wa::WebMessageInfo, chat_jid: &str, own: &str) -> Option<Entry> {
    let key = info.key.as_option()?;
    let message_id = key.id.as_deref().filter(|id| !id.is_empty())?;
    let message = info.message.as_option()?;
    let sent_at = info
        .message_timestamp
        .and_then(|seconds| i64::try_from(seconds).ok())
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0))?;
    let from_me = key.from_me.unwrap_or(false);
    let (kind, text, file_name, reply_to, mentions, media) = match content_of(message) {
        Content::Message {
            kind,
            text,
            file_name,
            reply_to,
            mentions,
            media,
        } => (kind, text, file_name, reply_to, mentions, media),
        Content::Edit {
            message_id,
            text,
            mentions,
        } => return Some(Entry::Edit(message_id, text, mentions)),
        Content::Revoke { message_id } => return Some(Entry::Revoke(message_id)),
        Content::Reaction {
            message_id: target,
            emoji,
        } => {
            let participant = key.participant.as_deref().or(info.participant.as_deref());
            let sender_jid = author(from_me, participant, chat_jid, own);
            return Some(Entry::Reaction(
                target,
                Reaction {
                    sender_number: number_in(&sender_jid),
                    sender_jid,
                    from_me,
                    emoji,
                },
            ));
        }
        Content::Nothing => return None,
    };
    let participant = key.participant.as_deref().or(info.participant.as_deref());
    let sender = author(from_me, participant, chat_jid, own);
    let sender_number = (!from_me).then(|| number_in(&sender)).flatten();
    let name = info.push_name.as_deref().map_or("", str::trim);
    Some(Entry::Message(Box::new(Imported {
        chat: Chat::Number(String::new()),
        lid: None,
        message_id: message_id.to_owned(),
        from_me,
        sent_at,
        expires_at: expiry(info, sent_at),
        body: Record {
            sender_jid: sender,
            sender_number,
            sender_name: (!name.is_empty() && !from_me).then(|| name.to_owned()),
            kind,
            text,
            file_name,
            reply_to,
            mentions,
            edited: false,
            media,
            reactions: reactions_of(info, chat_jid, own),
        },
    })))
}

/// The chat a conversation is with, and the LID when WhatsApp addressed it that way.
///
/// A direct chat named by LID becomes the phone number when the chunk carried one beside it.
fn conversation_chat(conversation: &wa::Conversation) -> Option<(Chat, Option<String>)> {
    let jid = conversation.id.parse::<Jid>().ok()?;
    let lid = jid.server.is_lid_family().then(|| jid.user.to_string());
    let chat = match chat_of_jid(&jid)? {
        Chat::Lid(lid) => conversation
            .pn_jid
            .as_deref()
            .and_then(|pn| pn.parse::<Jid>().ok())
            .filter(|pn| pn.server.is_pn_family())
            .map_or(Chat::Lid(lid), |pn| Chat::Number(pn.user.to_string())),
        chat => chat,
    };
    Some((chat, lid))
}

/// When a disappearing message's timer ends.
fn expiry(info: &wa::WebMessageInfo, sent_at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let seconds = info.ephemeral_duration.filter(|seconds| *seconds > 0)?;
    let started = info
        .ephemeral_start_timestamp
        .and_then(|start| i64::try_from(start).ok())
        .filter(|start| *start > 0)
        .and_then(|start| DateTime::from_timestamp(start, 0))
        .unwrap_or(sent_at);
    Some(started + TimeDelta::seconds(i64::from(seconds)))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use chrono::{TimeDelta, Utc};
    use flate2::{Compression, write::ZlibEncoder};
    use whatsapp_rust::{prelude::wa, waproto};

    use super::{Deferred, parse};
    use crate::message::{Chat, Kind};

    const ADA: &str = "8801700000001";
    const BOB: &str = "8801700000002";
    const GROUP: &str = "120363000000000000@g.us";
    const OWN: &str = "8801700000009";

    fn text(body: &str) -> wa::Message {
        let mut message = wa::Message::default();
        message.conversation = Some(body.to_owned());
        message
    }

    fn protocol(
        kind: wa::message::protocol_message::Type,
        target: &str,
        edited: Option<&str>,
    ) -> wa::Message {
        let mut key = wa::MessageKey::default();
        key.id = Some(target.to_owned());
        let mut protocol = wa::message::ProtocolMessage::default();
        protocol.key = key.into();
        protocol.r#type = Some(kind);
        if let Some(edited) = edited {
            protocol.edited_message = text(edited).into();
        }
        let mut message = wa::Message::default();
        message.protocol_message = protocol.into();
        message
    }

    fn entry(
        id: &str,
        from_me: bool,
        participant: Option<&str>,
        sent_at: chrono::DateTime<Utc>,
        message: Option<wa::Message>,
    ) -> wa::HistorySyncMsg {
        let mut key = wa::MessageKey::default();
        key.id = Some(id.to_owned());
        key.from_me = Some(from_me);
        key.participant = participant.map(str::to_owned);
        let mut info = wa::WebMessageInfo::default();
        info.key = key.into();
        info.message_timestamp = u64::try_from(sent_at.timestamp()).ok();
        info.push_name = (!from_me).then(|| "Ada L".to_owned());
        if let Some(message) = message {
            info.message = message.into();
        }
        let mut entry = wa::HistorySyncMsg::default();
        entry.message = info.into();
        entry
    }

    fn conversation(
        id: &str,
        pn: Option<&str>,
        messages: Vec<wa::HistorySyncMsg>,
    ) -> wa::Conversation {
        let mut conversation = wa::Conversation::default();
        conversation.id = id.to_owned();
        conversation.pn_jid = pn.map(str::to_owned);
        conversation.messages = messages;
        conversation
    }

    fn compressed(conversations: Vec<wa::Conversation>, progress: u32) -> Vec<u8> {
        let mut history = wa::HistorySync::default();
        history.conversations = conversations;
        history.progress = Some(progress);
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&waproto::codec::history_sync_to_vec(&history))
            .unwrap();
        encoder.finish().unwrap()
    }

    /// Ada's chat, a chat WhatsApp names by LID, a group and a status update.
    fn chunk(now: chrono::DateTime<Utc>) -> Vec<u8> {
        use wa::message::protocol_message::Type;

        let ago = |days| now - TimeDelta::days(days);
        compressed(
            vec![
                conversation(
                    &format!("{ADA}@s.whatsapp.net"),
                    None,
                    vec![
                        entry("A1", false, None, ago(3), Some(text("Hello Habib"))),
                        entry("A2", true, None, ago(3), Some(text("Hi Ada"))),
                        entry("A3", false, None, ago(2), Some(text("Wrong chat, sorry"))),
                        entry(
                            "A4",
                            false,
                            None,
                            ago(2),
                            Some(protocol(Type::REVOKE, "A3", None)),
                        ),
                        entry(
                            "A5",
                            true,
                            None,
                            ago(1),
                            Some(protocol(
                                Type::MESSAGE_EDIT,
                                "A2",
                                Some("Hi Ada, how are you?"),
                            )),
                        ),
                        // Older than the owner keeps
                        entry("A6", false, None, ago(400), Some(text("Long ago"))),
                        // A system notice carries no message
                        entry("A7", false, None, ago(1), None),
                    ],
                ),
                conversation(
                    "111@lid",
                    Some(&format!("{BOB}@s.whatsapp.net")),
                    vec![entry(
                        "B1",
                        false,
                        None,
                        ago(5),
                        Some(text("Gold price crash")),
                    )],
                ),
                conversation(
                    GROUP,
                    None,
                    vec![entry(
                        "G1",
                        false,
                        Some("222@lid"),
                        ago(4),
                        Some(text("Meeting at 5")),
                    )],
                ),
                conversation(
                    "status@broadcast",
                    None,
                    vec![entry(
                        "S1",
                        false,
                        Some(&format!("{ADA}@s.whatsapp.net")),
                        ago(1),
                        Some(text("My status")),
                    )],
                ),
            ],
            40,
        )
    }

    #[test]
    fn reads_each_chats_messages_with_their_edits_and_deletions() {
        let now = Utc::now();
        let since = Some(now - TimeDelta::days(365));
        let parsed = parse(&chunk(now), since, &format!("{OWN}@s.whatsapp.net")).unwrap();

        assert_eq!(parsed.progress, Some(40));
        let ids: Vec<_> = parsed
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect();
        assert_eq!(ids, ["A1", "A2", "B1", "G1"]);

        let [hello, hi, gold, meeting] = &parsed.messages[..] else {
            unreachable!();
        };
        assert_eq!(hello.chat, Chat::Number(ADA.to_owned()));
        assert!(!hello.from_me);
        assert_eq!(hello.body.sender_number.as_deref(), Some(ADA));
        assert_eq!(hello.body.sender_name.as_deref(), Some("Ada L"));
        assert_eq!(hello.body.kind, Kind::Text);

        assert!(hi.from_me);
        assert_eq!(hi.body.sender_jid, format!("{OWN}@s.whatsapp.net"));
        assert_eq!(hi.body.text.as_deref(), Some("Hi Ada, how are you?"));
        assert!(hi.body.edited);
        assert_eq!(hi.body.sender_name, None);

        // WhatsApp named the chat by LID and gave the number beside it
        assert_eq!(gold.chat, Chat::Number(BOB.to_owned()));
        assert_eq!(gold.lid.as_deref(), Some("111"));
        assert_eq!(hello.lid, None);
        assert_eq!(meeting.chat, Chat::Group(GROUP.to_owned()));
        assert_eq!(meeting.lid, None);
        assert_eq!(meeting.body.sender_jid, "222@lid");
        assert_eq!(meeting.body.sender_number, None);
    }

    #[test]
    fn keeping_everything_reads_every_age() {
        let now = Utc::now();
        let parsed = parse(&chunk(now), None, "").unwrap();
        assert!(
            parsed
                .messages
                .iter()
                .any(|message| message.message_id == "A6")
        );
    }

    #[test]
    fn a_revoke_for_another_chunk_is_kept_aside() {
        use wa::message::protocol_message::Type;

        let now = Utc::now();
        let chunk = compressed(
            vec![conversation(
                &format!("{ADA}@s.whatsapp.net"),
                None,
                vec![entry(
                    "R1",
                    false,
                    None,
                    now,
                    Some(protocol(Type::REVOKE, "EARLIER", None)),
                )],
            )],
            10,
        );
        let parsed = parse(&chunk, None, "").unwrap();
        assert!(parsed.messages.is_empty());
        assert!(matches!(
            parsed.deferred.as_slice(),
            [Deferred::Revoke { message_id, .. }] if message_id == "EARLIER"
        ));
    }

    #[test]
    fn a_chunk_that_isnt_history_fails_to_parse() {
        assert!(parse(b"not zlib at all", None, "").is_err());
    }

    #[test]
    fn reads_the_reactions_a_message_comes_with_and_those_in_the_same_chunk() {
        let now = Utc::now();
        let mut first = entry("A1", false, None, now, Some(text("Lunch at one?")));
        let given = |from_me: bool, participant: Option<&str>, emoji: &str, at: i64| {
            let mut key = wa::MessageKey::default();
            key.from_me = Some(from_me);
            key.participant = participant.map(str::to_owned);
            let mut reaction = wa::Reaction::default();
            reaction.key = key.into();
            reaction.text = Some(emoji.to_owned());
            reaction.sender_timestamp_ms = Some(at);
            reaction
        };
        let info = first.message.as_option_mut().unwrap();
        info.reactions = vec![given(true, None, "👍", 2), given(false, None, "😂", 1)];
        let mut key = wa::MessageKey::default();
        key.id = Some("A1".to_owned());
        let mut reaction = wa::message::ReactionMessage::default();
        reaction.key = key.into();
        reaction.text = Some("❤️".to_owned());
        let mut later = wa::Message::default();
        later.reaction_message = reaction.into();
        let chunk = compressed(
            vec![conversation(
                &format!("{ADA}@s.whatsapp.net"),
                None,
                vec![first, entry("R1", false, None, now, Some(later))],
            )],
            10,
        );

        let own = format!("{OWN}@s.whatsapp.net");
        let ada = format!("{ADA}@s.whatsapp.net");
        let parsed = parse(&chunk, None, &own).unwrap();
        assert_eq!(parsed.messages.len(), 1);
        let reactions = &parsed.messages[0].body.reactions;
        // Ada's ❤️ in the chunk replaced her 😂; the owner's 👍 stays
        let seen: Vec<(&str, bool, &str, Option<&str>)> = reactions
            .iter()
            .map(|reaction| {
                (
                    reaction.emoji.as_str(),
                    reaction.from_me,
                    reaction.sender_jid.as_str(),
                    reaction.sender_number.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("❤️", false, ada.as_str(), Some(ADA)),
                ("👍", true, own.as_str(), Some(OWN)),
            ]
        );
    }
}
