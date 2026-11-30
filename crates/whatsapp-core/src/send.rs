//! Sending a text, a file or a reaction, and waiting until WhatsApp acknowledges it.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use chrono::Utc;
use tokio::{sync::oneshot, time::timeout};
use whatsapp_rust::{
    MessageId, MessageRef, SendError, SendOptions, SendRequest, Server, UploadOptions,
    prelude::{Client, Jid, wa},
    wacore::{
        proto_helpers::{MessageBuilderExt, build_quote_context_with_info, build_reaction_message},
        types::message::AddressingMode,
    },
};

use crate::{
    media::{FileKind, MediaRef, OutgoingFile, file_message},
    message::Kind,
    tags,
};

/// How long a lookup of a number or a group's members may take.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// From handing a message to the library to WhatsApp acknowledging it.
const SEND_LIMIT: Duration = Duration::from_secs(20);
/// Taking a file of up to 16 MB to WhatsApp's servers.
const UPLOAD_LIMIT: Duration = Duration::from_secs(120);

/// The message a reply quotes.
#[derive(Debug)]
pub struct Quote {
    /// The quoted message's id.
    pub message_id: String,
    /// As WhatsApp addressed whoever wrote it.
    pub sender_jid: String,
    /// The quoted text, when it had some.
    pub text: Option<String>,
}

/// What a text carries beside its body.
#[derive(Debug, Default)]
pub struct Extras {
    /// The message it quotes.
    pub quote: Option<Quote>,
    /// The numbers it tags, each written as `@number` in the body.
    pub mentions: Vec<String>,
    /// A picture or file the body is the caption of.
    pub file: Option<OutgoingFile>,
}

/// Where a message goes.
#[derive(Debug)]
pub enum Recipient {
    /// A phone number's digits.
    Number(String),
    /// A phone number's digits, refused when WhatsApp has the person under another number.
    ExactNumber(String),
    /// A group's id.
    Group(String),
}

/// Why a message didn't go out.
///
/// The text shows in a delivery history, so it never carries the library's own errors, which name
/// numbers.
#[derive(Debug, thiserror::Error)]
pub enum SendFailure {
    /// The client isn't connected.
    #[error("WhatsApp wasn't connected")]
    Offline,
    /// WhatsApp wouldn't take the message.
    #[error("WhatsApp couldn't take this message")]
    Unreachable,
    /// No device is linked.
    #[error("WhatsApp isn't linked")]
    NotLinked,
    /// The account is paused.
    #[error("WhatsApp is paused")]
    Paused,
    /// The account was stopped.
    #[error("WhatsApp has stopped; reconnect it on the WhatsApp page")]
    Stopped,
    /// The number isn't registered on WhatsApp.
    #[error("This number isn't on WhatsApp")]
    NotOnWhatsApp,
    /// WhatsApp answered with a different number for the same person.
    #[error(
        "Not sent: WhatsApp has this person under a different number than the one given. A message \
         an agent sends goes only to a number written exactly as WhatsApp has it, so that the \
         chat's rules apply. Check the number saved for this contact."
    )]
    OtherNumber,
    /// WhatsApp rejected the message. The string is its error code.
    #[error("WhatsApp rejected this message (error {0})")]
    Rejected(String),
    /// No acknowledgement arrived, so the message may or may not have gone out.
    #[error("WhatsApp didn't confirm this message, so it may or may not have gone out")]
    Unconfirmed,
    /// The picture or file was no longer kept.
    #[error("Its picture or file was no longer kept, so it wasn't sent")]
    FileGone,
    /// The message a reaction names is no longer kept.
    #[error("The message it reacts to is no longer kept, so it wasn't sent")]
    TargetGone,
    /// Anything else, with nothing more to say.
    #[error("This message couldn't be sent")]
    Failed,
}

impl SendFailure {
    /// Whether another try could work, and can't repeat a message that went out.
    #[must_use]
    pub const fn can_retry(&self) -> bool {
        matches!(self, Self::Offline | Self::Unreachable)
    }

    /// The refusal for a send the account can't take on: paused, stopped, or not linked.
    #[must_use]
    pub const fn unavailable(&self) -> &'static str {
        match self {
            Self::Paused => "WhatsApp is paused",
            Self::Stopped => "WhatsApp has stopped; reconnect it on the WhatsApp page",
            _ => "WhatsApp isn't linked",
        }
    }
}

/// Every error here means the message never reached the wire, so trying again can't repeat it.
impl From<SendError> for SendFailure {
    fn from(error: SendError) -> Self {
        match error {
            SendError::Client(_) | SendError::NotLoggedIn => Self::Offline,
            SendError::Iq(_)
            | SendError::NoRecipientDevice(_)
            | SendError::PrimaryDeviceRejected(_) => Self::Unreachable,
            _ => Self::Failed,
        }
    }
}

/// The kept message a reaction is for.
#[derive(Debug)]
pub struct ReactTarget {
    /// The message's id.
    pub message_id: String,
    /// Whether the account itself wrote it.
    pub from_me: bool,
    /// As WhatsApp addressed whoever wrote it. A group needs this to tell whose it is.
    pub sender_jid: String,
}

/// Sends waiting for WhatsApp's acknowledgement, by message id.
///
/// `send` returning `Ok` proves nothing: the library resolves it even for a send WhatsApp goes on
/// to reject.
#[derive(Clone, Default)]
pub struct Acks(Arc<Mutex<HashMap<String, oneshot::Sender<Option<String>>>>>);

impl Acks {
    /// Resolves with WhatsApp's error code, if it rejected the message.
    #[must_use]
    pub fn expect(&self, id: &str) -> oneshot::Receiver<Option<String>> {
        let (settle, settled) = oneshot::channel();
        self.lock().insert(id.to_owned(), settle);
        settled
    }

    /// Settles the send `id` names, with WhatsApp's error code when it rejected the message.
    pub fn settle(&self, id: &str, error: Option<String>) {
        let waiting = self.lock().remove(id);
        if let Some(waiting) = waiting {
            let _ = waiting.send(error);
        }
    }

    /// Drops a send that is no longer being waited on.
    pub fn forget(&self, id: &str) {
        self.lock().remove(id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, oneshot::Sender<Option<String>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A text WhatsApp took, as it went out.
pub struct Sent {
    /// The chat it went to.
    pub chat: Jid,
    /// The id WhatsApp was given.
    pub id: String,
    /// The text, after tags were rewritten for the chat.
    pub text: String,
    /// Who it tags, as the chat addresses them.
    pub mentions: Vec<String>,
    /// Text, or what its picture or file went as.
    pub kind: Kind,
    /// A document's file name.
    pub file_name: Option<String>,
    /// Where the sent file can be fetched from again.
    pub media: Option<Box<MediaRef>>,
}

/// `body` as a text message, quoting `quote` when it has one that can be addressed.
#[must_use]
pub fn text_message(
    chat: &Jid,
    body: String,
    quote: Option<Quote>,
    mentions: Vec<String>,
) -> wa::Message {
    match reply_context(chat, quote, mentions) {
        Some(context) => wa::Message::text_with_context(body, context),
        None => wa::Message::text(body),
    }
}

/// What a message quotes and whom it tags, as WhatsApp carries them.
///
/// `None` when it quotes nothing and tags no one.
#[must_use]
pub fn reply_context(
    chat: &Jid,
    quote: Option<Quote>,
    mentions: Vec<String>,
) -> Option<wa::ContextInfo> {
    let mut context = quote.and_then(|quote| {
        let sender = quote.sender_jid.parse::<Jid>().ok()?;
        let quoted = wa::Message::text(quote.text.unwrap_or_default());
        Some(build_quote_context_with_info(
            quote.message_id,
            &sender,
            chat,
            chat,
            &quoted,
        ))
    });
    if !mentions.is_empty() {
        context
            .get_or_insert_with(wa::ContextInfo::default)
            .mentioned_jid = mentions;
    }
    context
}

/// The body and mentions in the form the chat knows the people tagged by.
///
/// A group that hides numbers is asked for its members. Without an answer, a tag by number still
/// goes out.
pub async fn tagged(
    client: &Client,
    chat: &Jid,
    body: String,
    numbers: Vec<String>,
) -> (String, Vec<String>) {
    if numbers.is_empty() {
        return (body, Vec::new());
    }
    let mut lids = HashMap::new();
    if chat.server == Server::Group {
        let asked = timeout(REQUEST_LIMIT, client.groups().fetch_metadata(chat)).await;
        // Without the members, a tag by number still reaches the person
        if let Ok(Ok(mut group)) = asked
            && group.addressing_mode == AddressingMode::Lid
        {
            client
                .groups()
                .resolve_participant_addresses(&mut group)
                .await;
            lids = tags::lids_of(&group.participants);
        }
    }
    tags::retag(body, numbers, &lids)
}

/// Sends `body` to `to`, with `extras`, and waits until WhatsApp acknowledges it.
///
/// # Errors
/// Why it didn't go out, or may not have.
pub async fn send_and_confirm(
    client: Arc<Client>,
    acks: Acks,
    to: Recipient,
    body: String,
    extras: Extras,
) -> Result<Sent, SendFailure> {
    let jid = match to {
        Recipient::Number(number) => registered(&client, number, false).await?,
        Recipient::ExactNumber(number) => registered(&client, number, true).await?,
        Recipient::Group(id) => id.parse::<Jid>().map_err(|_| SendFailure::Failed)?,
    };

    // Before the acknowledgement is awaited, so a failed upload leaves nothing waiting for one
    let uploaded = match extras.file {
        Some(file) => {
            let upload = timeout(
                UPLOAD_LIMIT,
                client.upload(
                    file.data.clone(),
                    file.kind.media_type(),
                    UploadOptions::new(),
                ),
            )
            .await
            .map_err(|_| SendFailure::Unreachable)?
            .map_err(|_| SendFailure::Unreachable)?;
            Some((file, upload))
        }
        None => None,
    };

    let (text, mentions) = tagged(&client, &jid, body, extras.mentions).await;
    let kind = uploaded
        .as_ref()
        .map_or(Kind::Text, |(file, _)| file.kind.into());
    // Only a document carries its name to WhatsApp
    let file_name = uploaded
        .as_ref()
        .filter(|(file, _)| file.kind == FileKind::Document)
        .and_then(|(file, _)| file.file_name.clone());
    let message = match uploaded {
        Some((file, upload)) => {
            let context = reply_context(&jid, extras.quote, mentions.clone());
            file_message(&file, upload, Some(text.clone()), context)
        }
        None => text_message(&jid, text.clone(), extras.quote, mentions.clone()),
    };
    let media = MediaRef::of(&message).map(Box::new);
    let id = confirmed(&client, &acks, &jid, message).await?;
    Ok(Sent {
        chat: jid,
        id,
        text,
        mentions,
        kind,
        file_name,
        media,
    })
}

/// Sends `message` and waits for WhatsApp to acknowledge it, giving its id.
///
/// # Errors
/// WhatsApp rejected it, or no acknowledgement arrived.
pub async fn confirmed(
    client: &Client,
    acks: &Acks,
    jid: &Jid,
    message: wa::Message,
) -> Result<String, SendFailure> {
    // Set up before sending, since the acknowledgement can beat `send`'s return
    let id = client.generate_message_id();
    let acknowledged = acks.expect(id.as_str());
    let key = id.as_str().to_owned();
    let request =
        SendRequest::new(jid, message).with_options(SendOptions::default().with_message_id(id));
    let outcome = timeout(SEND_LIMIT, async {
        client.send(request).await?;
        Ok::<_, SendFailure>(acknowledged.await)
    })
    .await;
    acks.forget(&key);
    match outcome {
        Ok(Ok(Ok(None))) => Ok(key),
        Ok(Ok(Ok(Some(code)))) => Err(SendFailure::Rejected(code)),
        Ok(Err(failure)) => Err(failure),
        Ok(Ok(Err(_))) | Err(_) => Err(SendFailure::Unconfirmed),
    }
}

/// Reacts to `target` in the chat `to` names, giving that chat.
///
/// # Errors
/// Why the reaction didn't go out, or may not have.
pub async fn react_and_confirm(
    client: &Client,
    acks: &Acks,
    to: Recipient,
    target: ReactTarget,
    emoji: &str,
) -> Result<Jid, SendFailure> {
    let jid = match to {
        Recipient::Number(number) => registered(client, number, false).await?,
        Recipient::ExactNumber(number) => registered(client, number, true).await?,
        Recipient::Group(id) => id.parse::<Jid>().map_err(|_| SendFailure::Failed)?,
    };
    let mut key = wa::MessageKey::default();
    key.remote_jid = Some(jid.to_string());
    key.from_me = Some(target.from_me);
    key.id = Some(target.message_id.clone());
    if jid.server == Server::Group {
        let routing = timeout(REQUEST_LIMIT, client.groups().routing_info(&jid))
            .await
            .map_err(|_| SendFailure::Unreachable)?
            .map_err(|_| SendFailure::Unreachable)?;
        // A community's announcement group takes only reactions sealed with the message's own
        // secret, which the library holds; it picks the id, so no acknowledgement is waited for
        if routing.is_community_announce == Some(true) {
            let id = MessageId::new(&target.message_id).map_err(|_| SendFailure::Failed)?;
            let sender = target.sender_jid.parse::<Jid>().ok();
            let reference = MessageRef::new(&jid, id, sender.as_ref(), target.from_me)
                .map_err(|_| SendFailure::Failed)?;
            timeout(SEND_LIMIT, client.send_reaction(&reference, emoji))
                .await
                .map_err(|_| SendFailure::Unconfirmed)??;
            return Ok(jid);
        }
        // A group names whose message it is, the owner's in the form the group addresses them by
        key.participant = if target.from_me {
            let own = match routing.addressing_mode {
                AddressingMode::Lid => client.lid(),
                AddressingMode::Pn => client.pn(),
            };
            Some(own.ok_or(SendFailure::Failed)?.to_non_ad().to_string())
        } else {
            Some(target.sender_jid)
        };
    }
    let message = build_reaction_message(key, emoji, Utc::now().timestamp_millis());
    confirmed(client, acks, &jid, message).await?;
    Ok(jid)
}

/// The address WhatsApp has for `number`.
///
/// Without this check a send to a number that isn't on WhatsApp looks like it worked. WhatsApp may
/// answer with another number for the same person, a country's old and new numbering. `exact`
/// refuses that.
///
/// # Errors
/// The number isn't on WhatsApp, the lookup didn't answer, or `exact` and the number differs.
pub async fn registered(client: &Client, number: String, exact: bool) -> Result<Jid, SendFailure> {
    let asked = [Jid::pn(number.clone())];
    let answers = timeout(REQUEST_LIMIT, client.contacts().is_on_whatsapp(&asked))
        .await
        .map_err(|_| SendFailure::Unreachable)?
        .map_err(|_| SendFailure::Unreachable)?;
    let answer = answers
        .into_iter()
        .find(|answer| answer.is_registered)
        .ok_or(SendFailure::NotOnWhatsApp)?;
    if exact {
        same_number(&number, &answer.jid, answer.pn_jid.as_ref())?;
    }
    Ok(answer.jid)
}

/// Refuses an answer naming another number than `number`.
///
/// One that names none, an account known only by its LID, passes: nothing shows it's another
/// person.
///
/// # Errors
/// [`SendFailure::OtherNumber`] when the answer names a different number.
pub fn same_number(number: &str, jid: &Jid, pn_jid: Option<&Jid>) -> Result<(), SendFailure> {
    let known = if jid.is_pn() { Some(jid) } else { pn_jid };
    match known {
        Some(known) if known.user != number => Err(SendFailure::OtherNumber),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADA: &str = "8801700000001";
    const GROUP: &str = "120363000000000000@g.us";

    #[test]
    fn a_reply_quotes_the_kept_message() {
        let chat = Jid::pn(ADA);
        let quote = Quote {
            message_id: "A1".to_owned(),
            sender_jid: "99887766@lid".to_owned(),
            text: Some("Can we meet at 5?".to_owned()),
        };
        let reply = text_message(
            &chat,
            "Yes, see you then".to_owned(),
            Some(quote),
            Vec::new(),
        );
        let text = reply.extended_text_message.as_option().unwrap();
        assert_eq!(text.text.as_deref(), Some("Yes, see you then"));
        let context = text.context_info.as_option().unwrap();
        assert_eq!(context.stanza_id.as_deref(), Some("A1"));
        assert_eq!(context.participant.as_deref(), Some("99887766@lid"));
        assert_eq!(context.remote_jid, None);
        let quoted = context.quoted_message.as_option().unwrap();
        assert_eq!(quoted.conversation.as_deref(), Some("Can we meet at 5?"));

        let plain = text_message(&chat, "Hello".to_owned(), None, Vec::new());
        assert_eq!(plain.conversation.as_deref(), Some("Hello"));
        // A sender that can't be addressed leaves an ordinary message rather than a failed send
        let unaddressed = Quote {
            message_id: "A1".to_owned(),
            sender_jid: String::new(),
            text: None,
        };
        let fallback = text_message(&chat, "Hello".to_owned(), Some(unaddressed), Vec::new());
        assert_eq!(fallback.conversation.as_deref(), Some("Hello"));
    }

    #[test]
    fn a_tag_goes_in_the_message_s_mentions() {
        let group: Jid = GROUP.parse().unwrap();
        let tagging = text_message(
            &group,
            "@111 can you check?".to_owned(),
            None,
            vec!["111@lid".to_owned()],
        );
        let text = tagging.extended_text_message.as_option().unwrap();
        assert_eq!(text.text.as_deref(), Some("@111 can you check?"));
        let context = text.context_info.as_option().unwrap();
        assert_eq!(context.mentioned_jid, ["111@lid"]);
        assert_eq!(context.stanza_id, None);

        // Answering someone else's message and tagging them
        let quote = Quote {
            message_id: "G1".to_owned(),
            sender_jid: "111@lid".to_owned(),
            text: Some("Who has the file?".to_owned()),
        };
        let answer = text_message(
            &group,
            "@111 I do".to_owned(),
            Some(quote),
            vec!["111@lid".to_owned()],
        );
        let context = answer
            .extended_text_message
            .as_option()
            .and_then(|text| text.context_info.as_option())
            .unwrap();
        assert_eq!(context.stanza_id.as_deref(), Some("G1"));
        assert_eq!(context.participant.as_deref(), Some("111@lid"));
        assert_eq!(context.mentioned_jid, ["111@lid"]);
    }

    #[test]
    fn an_exact_send_refuses_another_number_for_the_same_person() {
        let asked = "5511912345678";
        assert!(same_number(asked, &Jid::pn(asked), None).is_ok());

        let other = same_number(asked, &Jid::pn("551112345678"), None).unwrap_err();
        assert!(matches!(other, SendFailure::OtherNumber));
        assert!(!other.can_retry());
        assert!(!other.to_string().chars().any(|c| c.is_ascii_digit()));

        let lid = Jid::lid("100000001");
        assert!(same_number(asked, &lid, Some(&Jid::pn(asked))).is_ok());
        assert!(same_number(asked, &lid, Some(&Jid::pn("551112345678"))).is_err());
        assert!(same_number(asked, &lid, None).is_ok());
    }
}
