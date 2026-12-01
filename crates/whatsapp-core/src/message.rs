//! What a WhatsApp message holds, and which chat and sender it names.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use whatsapp_rust::{
    Server,
    prelude::{Jid, wa},
    wacore::{
        proto_helpers::MessageExt,
        types::{events::InboundMessage, message::MessageSource},
    },
};

use crate::media::MediaRef;

/// The kind of a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Plain text.
    Text,
    /// A picture, with an optional caption.
    Image,
    /// A video, with an optional caption.
    Video,
    /// A voice note or an audio file.
    Audio,
    /// A file to download.
    Document,
    /// A sticker.
    Sticker,
    /// A place.
    Location,
    /// One or more contacts.
    Contact,
    /// A poll.
    Poll,
}

/// A chat as a message names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chat {
    /// A group's id, as WhatsApp addresses the group.
    Group(String),
    /// A person's phone number.
    Number(String),
    /// A direct chat whose number the message didn't carry. An address book may know it.
    Lid(String),
}

/// Someone's reaction to a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    /// As WhatsApp addressed whoever reacted. The account's own is its phone jid.
    pub sender_jid: String,
    /// Their phone number, when the message carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_number: Option<String>,
    /// Whether the account itself reacted.
    #[serde(default)]
    pub from_me: bool,
    /// The emoji. Empty when they took the reaction back.
    pub emoji: String,
}

/// Reactions one message keeps at most; a busy group's oldest go first.
const REACTIONS_MAX: usize = 256;

/// Puts `reaction` in place of the same person's earlier one. An empty emoji takes theirs back.
pub fn apply_reaction(reactions: &mut Vec<Reaction>, reaction: Reaction) {
    let same = |kept: &Reaction| {
        if reaction.from_me || kept.from_me {
            return reaction.from_me == kept.from_me;
        }
        kept.sender_jid == reaction.sender_jid
            || (kept.sender_number.is_some() && kept.sender_number == reaction.sender_number)
    };
    reactions.retain(|kept| !same(kept));
    if !reaction.emoji.is_empty() {
        reactions.insert(0, reaction);
        reactions.truncate(REACTIONS_MAX);
    }
}

/// A message's contents, before an app stores them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// As WhatsApp addressed the sender. A quoted reply needs this.
    pub sender_jid: String,
    /// The sender's phone number, when the message carried one.
    pub sender_number: Option<String>,
    /// The name the sender gave themselves.
    pub sender_name: Option<String>,
    /// What the message holds.
    pub kind: Kind,
    /// The text, or a caption.
    pub text: Option<String>,
    /// A document's file name.
    pub file_name: Option<String>,
    /// The id of the message this one answers.
    pub reply_to: Option<String>,
    /// Who it tags, as WhatsApp addressed them.
    pub mentions: Vec<String>,
    /// Whether the text was changed after it was sent.
    pub edited: bool,
    /// Where to fetch its picture or file from.
    pub media: Option<Box<MediaRef>>,
    /// One per person who reacted, the latest first.
    pub reactions: Vec<Reaction>,
}

impl Record {
    /// Puts `reaction` in place of the same person's earlier one. An empty emoji takes theirs back.
    pub fn react(&mut self, reaction: Reaction) {
        apply_reaction(&mut self.reactions, reaction);
    }
}

/// What a WhatsApp message is, once its bookkeeping is set aside.
#[derive(Debug, PartialEq, Eq)]
pub enum Content {
    /// A message to keep.
    Message {
        /// What it holds.
        kind: Kind,
        /// The text, or a caption.
        text: Option<String>,
        /// A document's file name.
        file_name: Option<String>,
        /// The id of the message this one answers.
        reply_to: Option<String>,
        /// Who it tags, as WhatsApp addressed them.
        mentions: Vec<String>,
        /// Where to fetch its picture or file from.
        media: Option<Box<MediaRef>>,
    },
    /// A change to the text of `message_id`.
    Edit {
        /// The message that changed.
        message_id: String,
        /// The new text. Empty when the edit cleared it.
        text: Option<String>,
        /// Who the new text tags.
        mentions: Vec<String>,
    },
    /// A deletion of `message_id` for everyone.
    Revoke {
        /// The message that was deleted.
        message_id: String,
    },
    /// A reaction to `message_id`. An empty emoji takes one back.
    Reaction {
        /// The message reacted to.
        message_id: String,
        /// The emoji, or empty to take a reaction back.
        emoji: String,
    },
    /// A view-once message, or what WhatsApp sends for its own bookkeeping.
    Nothing,
}

/// What a live message does in its chat.
#[derive(Debug, PartialEq, Eq)]
pub enum Live {
    /// A new message.
    Arrived {
        /// WhatsApp's id for it.
        message_id: String,
        /// Whether the account itself sent it.
        from_me: bool,
        /// When it was sent.
        sent_at: DateTime<Utc>,
        /// When a disappearing message ends.
        expires_at: Option<DateTime<Utc>>,
        /// What it holds.
        record: Record,
    },
    /// A change to a message's text.
    Edited {
        /// The message that changed.
        message_id: String,
        /// The new text.
        text: Option<String>,
        /// Who the new text tags.
        mentions: Vec<String>,
    },
    /// A reaction on a message.
    Reacted {
        /// The message reacted to.
        message_id: String,
        /// Who reacted, and with what.
        reaction: Reaction,
    },
    /// A message deleted for everyone.
    Removed {
        /// The message that was deleted.
        message_id: String,
    },
}

/// A chat from a bare JID. Statuses, channels and broadcast lists are not chats.
#[must_use]
pub fn chat_of_jid(jid: &Jid) -> Option<Chat> {
    if jid.server == Server::Group {
        Some(Chat::Group(jid.to_non_ad().to_string()))
    } else if jid.server.is_pn_family() {
        Some(Chat::Number(jid.user.to_string()))
    } else if jid.server.is_lid_family() {
        Some(Chat::Lid(jid.user.to_string()))
    } else {
        None
    }
}

/// The chat a message arrived in. A direct chat WhatsApp addressed by LID is the person's number
/// when the message carried one beside it.
#[must_use]
pub fn chat_of(source: &MessageSource) -> Option<Chat> {
    match chat_of_jid(&source.chat)? {
        Chat::Lid(lid) => {
            // The other person's number, when the message carried it beside their LID
            let other = if source.is_from_me {
                source.recipient_alt.as_ref()
            } else {
                source.sender_alt.as_ref()
            };
            Some(
                other
                    .filter(|jid| jid.server.is_pn_family())
                    .map_or(Chat::Lid(lid), |jid| Chat::Number(jid.user.to_string())),
            )
        }
        chat => Some(chat),
    }
}

/// The phone number a JID carries, when it is a phone-number JID.
#[must_use]
pub fn phone_number(jid: &Jid) -> Option<String> {
    jid.server.is_pn_family().then(|| jid.user.to_string())
}

fn phone_jid(jid: &Jid) -> Option<String> {
    let bare = jid.to_non_ad();
    phone_number(&bare).map(|number| format!("{number}@s.whatsapp.net"))
}

/// The account's phone jid on a message it sent, from the sender or its paired number.
fn own_phone(source: &MessageSource) -> Option<String> {
    phone_jid(&source.sender).or_else(|| source.sender_alt.as_ref().and_then(phone_jid))
}

/// The sender's phone number on a live message, and never the account's own.
#[must_use]
pub fn carried_number(source: &MessageSource) -> Option<String> {
    phone_number(&source.sender)
        .or_else(|| source.sender_alt.as_ref().and_then(phone_number))
        .filter(|_| !source.is_from_me)
}

/// What `message` holds: text, a file, an edit, a deletion or a reaction.
#[must_use]
pub fn content_of(message: &wa::Message) -> Content {
    use wa::message::protocol_message::Type;

    if message.is_view_once() {
        return Content::Nothing;
    }
    let base = message.get_base_message();
    let filled = |text: Option<&str>| {
        text.map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    if let Some(protocol) = base.protocol_message.as_option() {
        let target = protocol
            .key
            .as_option()
            .and_then(|key| key.id.clone())
            .filter(|id| !id.is_empty());
        return match target {
            Some(message_id) if protocol.r#type == Some(Type::REVOKE) => {
                Content::Revoke { message_id }
            }
            Some(message_id) if protocol.r#type == Some(Type::MESSAGE_EDIT) => {
                let edited = protocol.edited_message.as_option();
                Content::Edit {
                    message_id,
                    text: edited.and_then(|edited| {
                        filled(edited.text_content().or_else(|| edited.get_caption()))
                    }),
                    mentions: mentions_of(edited.and_then(MessageExt::context_info)),
                }
            }
            _ => Content::Nothing,
        };
    }
    if let Some(reaction) = base.reaction_message.as_option() {
        let target = reaction
            .key
            .as_option()
            .and_then(|key| key.id.clone())
            .filter(|id| !id.is_empty());
        return target.map_or(Content::Nothing, |message_id| Content::Reaction {
            message_id,
            emoji: reaction.text.as_deref().map_or("", str::trim).to_owned(),
        });
    }

    let text = filled(base.text_content().or_else(|| base.get_caption()));
    let mut file_name = None;
    let kind = if base.image_message.as_option().is_some() {
        Kind::Image
    } else if base.video_message.as_option().is_some() {
        Kind::Video
    } else if base.audio_message.as_option().is_some() {
        Kind::Audio
    } else if let Some(document) = base.document_message.as_option() {
        file_name = filled(document.file_name.as_deref());
        Kind::Document
    } else if base.sticker_message.as_option().is_some() {
        Kind::Sticker
    } else if base.location_message.as_option().is_some()
        || base.live_location_message.as_option().is_some()
    {
        Kind::Location
    } else if base.contact_message.as_option().is_some()
        || base.contacts_array_message.as_option().is_some()
    {
        Kind::Contact
    } else if base.poll_creation_message.as_option().is_some()
        || base.poll_creation_message_v3.as_option().is_some()
    {
        Kind::Poll
    } else if text.is_some() {
        Kind::Text
    } else {
        return Content::Nothing;
    };
    // A caption carries its context on the picture or file, not on a text
    let context = base.context_info();
    let reply_to = context
        .and_then(|context| context.stanza_id.clone())
        .filter(|id| !id.is_empty());
    Content::Message {
        kind,
        text,
        file_name,
        reply_to,
        mentions: mentions_of(context),
        media: MediaRef::of(base).map(Box::new),
    }
}

fn mentions_of(context: Option<&wa::ContextInfo>) -> Vec<String> {
    context.map_or_else(Vec::new, |context| {
        context
            .mentioned_jid
            .iter()
            .filter(|jid| !jid.is_empty())
            .cloned()
            .collect()
    })
}

/// A live message as its chat and what it does there.
///
/// `None` when it isn't a chat, or it carries nothing to keep, or it has no send time.
#[must_use]
pub fn read_live(message: &InboundMessage) -> Option<(Chat, Live)> {
    let info = &message.info;
    let chat = chat_of(&info.source)?;
    let source = &info.source;
    Some((
        chat,
        match content_of(&message.message) {
            Content::Message {
                kind,
                text,
                file_name,
                reply_to,
                mentions,
                media,
            } => {
                let name = info.push_name.trim();
                let sent_at = DateTime::from_timestamp_millis(info.timestamp.as_millis())?;
                Live::Arrived {
                    message_id: info.id.to_string(),
                    from_me: source.is_from_me,
                    sent_at,
                    expires_at: message
                        .ephemeral_expiration
                        .filter(|seconds| *seconds > 0)
                        .map(|seconds| sent_at + TimeDelta::seconds(i64::from(seconds))),
                    record: Record {
                        sender_jid: source.sender.to_non_ad().to_string(),
                        sender_number: carried_number(source),
                        sender_name: (!name.is_empty() && !source.is_from_me)
                            .then(|| name.to_owned()),
                        kind,
                        text,
                        file_name,
                        reply_to,
                        mentions,
                        edited: false,
                        media,
                        reactions: Vec::new(),
                    },
                }
            }
            Content::Edit {
                message_id,
                text,
                mentions,
            } => Live::Edited {
                message_id,
                text,
                mentions,
            },
            Content::Reaction { message_id, emoji } => {
                let (sender_jid, sender_number) = if source.is_from_me {
                    let sender_jid = own_phone(source).unwrap_or_default();
                    let sender_number = sender_jid
                        .strip_suffix("@s.whatsapp.net")
                        .map(str::to_owned);
                    (sender_jid, sender_number)
                } else {
                    (
                        source.sender.to_non_ad().to_string(),
                        carried_number(source),
                    )
                };
                Live::Reacted {
                    message_id,
                    reaction: Reaction {
                        sender_jid,
                        sender_number,
                        from_me: source.is_from_me,
                        emoji,
                    },
                }
            }
            Content::Revoke { message_id } => Live::Removed { message_id },
            Content::Nothing => return None,
        },
    ))
}

#[cfg(test)]
mod tests {
    use whatsapp_rust::{
        prelude::wa, protobuf::MessageField, wacore::proto_helpers::MessageBuilderExt,
    };

    use super::*;

    const BOB: &str = "8801700000002";

    fn protocol(
        kind: wa::message::protocol_message::Type,
        target: &str,
        edited: Option<wa::Message>,
    ) -> wa::Message {
        let mut key = wa::MessageKey::default();
        key.id = Some(target.to_owned());
        let mut protocol = wa::message::ProtocolMessage::default();
        protocol.r#type = Some(kind);
        protocol.key = MessageField::some(key);
        if let Some(edited) = edited {
            protocol.edited_message = MessageField::some(edited);
        }
        let mut message = wa::Message::default();
        message.protocol_message = MessageField::some(protocol);
        message
    }

    fn reacting(target: &str, emoji: &str) -> wa::Message {
        let mut key = wa::MessageKey::default();
        key.id = Some(target.to_owned());
        let mut reaction = wa::message::ReactionMessage::default();
        reaction.key = MessageField::some(key);
        reaction.text = Some(emoji.to_owned());
        let mut message = wa::Message::default();
        message.reaction_message = MessageField::some(reaction);
        message
    }

    fn someone(jid: &str, emoji: &str) -> Reaction {
        Reaction {
            sender_jid: jid.to_owned(),
            sender_number: None,
            from_me: false,
            emoji: emoji.to_owned(),
        }
    }

    #[test]
    fn reads_what_a_message_holds() {
        use wa::message::protocol_message::Type;

        let text = |text: &str, reply_to: Option<&str>| Content::Message {
            kind: Kind::Text,
            text: Some(text.to_owned()),
            file_name: None,
            reply_to: reply_to.map(str::to_owned),
            mentions: Vec::new(),
            media: None,
        };
        assert_eq!(
            content_of(&wa::Message::text("  Hello  ")),
            text("Hello", None)
        );

        let mut context = wa::ContextInfo::default();
        context.stanza_id = Some("Q1".to_owned());
        assert_eq!(
            content_of(&wa::Message::text_with_context("Yes", context)),
            text("Yes", Some("Q1"))
        );

        let mut context = wa::ContextInfo::default();
        context.mentioned_jid = vec!["111@lid".to_owned(), format!("{BOB}@s.whatsapp.net")];
        assert_eq!(
            content_of(&wa::Message::text_with_context(
                "@111 and @bob, look",
                context
            )),
            Content::Message {
                kind: Kind::Text,
                text: Some("@111 and @bob, look".to_owned()),
                file_name: None,
                reply_to: None,
                mentions: vec!["111@lid".to_owned(), format!("{BOB}@s.whatsapp.net")],
                media: None,
            }
        );

        let mut image = wa::message::ImageMessage::default();
        image.caption = Some("The receipt".to_owned());
        let mut picture = wa::Message::default();
        picture.image_message = MessageField::some(image.clone());
        assert_eq!(
            content_of(&picture),
            Content::Message {
                kind: Kind::Image,
                text: Some("The receipt".to_owned()),
                file_name: None,
                reply_to: None,
                mentions: Vec::new(),
                media: None,
            }
        );

        // A captioned picture that answers a message and tags someone carries both on the picture
        let mut answering = image.clone();
        let mut context = wa::ContextInfo::default();
        context.stanza_id = Some("Q2".to_owned());
        context.mentioned_jid = vec!["111@lid".to_owned()];
        answering.context_info = MessageField::some(context);
        let mut reply = wa::Message::default();
        reply.image_message = MessageField::some(answering);
        assert!(matches!(
            content_of(&reply),
            Content::Message { reply_to: Some(id), mentions, .. } if id == "Q2" && mentions == ["111@lid"]
        ));

        let mut document = wa::message::DocumentMessage::default();
        document.file_name = Some("invoice.pdf".to_owned());
        let mut file = wa::Message::default();
        file.document_message = MessageField::some(document);
        assert!(matches!(
            content_of(&file),
            Content::Message { kind: Kind::Document, file_name: Some(name), .. } if name == "invoice.pdf"
        ));

        // View-once pictures are never kept
        image.view_once = Some(true);
        let mut once = wa::Message::default();
        once.image_message = MessageField::some(image);
        assert_eq!(content_of(&once), Content::Nothing);

        assert_eq!(content_of(&wa::Message::default()), Content::Nothing);

        assert_eq!(
            content_of(&protocol(Type::REVOKE, "A1", None)),
            Content::Revoke {
                message_id: "A1".to_owned()
            }
        );
        let edit = protocol(
            Type::MESSAGE_EDIT,
            "A1",
            Some(wa::Message::text("Hello there")),
        );
        assert_eq!(
            content_of(&edit),
            Content::Edit {
                message_id: "A1".to_owned(),
                text: Some("Hello there".to_owned()),
                mentions: Vec::new(),
            }
        );
    }

    #[test]
    fn a_reaction_names_the_message_it_is_for() {
        let mut reaction = wa::Message::default();
        reaction.reaction_message = MessageField::some(wa::message::ReactionMessage::default());
        assert_eq!(content_of(&reaction), Content::Nothing);
        assert_eq!(
            content_of(&reacting("A1", "👍")),
            Content::Reaction {
                message_id: "A1".to_owned(),
                emoji: "👍".to_owned(),
            }
        );
    }

    #[test]
    fn the_owners_live_reaction_uses_their_phone_jid() {
        use std::sync::Arc;

        use whatsapp_rust::wacore::{
            time::Timestamp,
            types::{events::InboundMessage, message::MessageInfo},
        };

        let live = |sender: &str, alt: Option<&str>| {
            let mut info = MessageInfo::default();
            info.source.chat = "120363000000000000@g.us".parse().unwrap();
            info.source.is_group = true;
            info.source.is_from_me = true;
            info.source.sender = sender.parse().unwrap();
            info.source.sender_alt = alt.map(|jid| jid.parse().unwrap());
            info.timestamp = Timestamp::from_secs(1_700_000_000).unwrap();
            info.id = "R1".into();
            let message = InboundMessage::builder()
                .message(Arc::new(reacting("A1", "👍")))
                .info(Arc::new(info))
                .build();
            let Live::Reacted { reaction, .. } = read_live(&message).unwrap().1 else {
                panic!("a reaction");
            };
            reaction
        };

        let phone = format!("{BOB}@s.whatsapp.net");
        let from_phone = live(&phone, None);
        assert_eq!(from_phone.sender_jid, phone);
        assert_eq!(from_phone.sender_number.as_deref(), Some(BOB));

        let from_lid = live("111@lid", Some(&phone));
        assert_eq!(from_lid.sender_jid, phone);
        assert_eq!(from_lid.sender_number.as_deref(), Some(BOB));

        let unknown = live("111@lid", None);
        assert!(unknown.sender_jid.is_empty(), "{}", unknown.sender_jid);
    }

    #[test]
    fn each_person_keeps_one_reaction_and_an_empty_one_takes_it_back() {
        let mut reactions = Vec::new();
        apply_reaction(&mut reactions, someone("111@lid", "👍"));
        apply_reaction(&mut reactions, someone("222@lid", "😂"));
        // A new reaction from the same person replaces theirs, and comes first
        apply_reaction(&mut reactions, someone("111@lid", "❤️"));
        let mine = Reaction {
            sender_jid: String::new(),
            sender_number: None,
            from_me: true,
            emoji: "🙏".to_owned(),
        };
        apply_reaction(&mut reactions, mine.clone());
        let emoji: Vec<&str> = reactions.iter().map(|kept| kept.emoji.as_str()).collect();
        assert_eq!(emoji, ["🙏", "❤️", "😂"]);

        apply_reaction(
            &mut reactions,
            Reaction {
                emoji: String::new(),
                ..mine
            },
        );
        apply_reaction(&mut reactions, someone("222@lid", ""));
        assert_eq!(reactions, [someone("111@lid", "❤️")]);
    }
}
