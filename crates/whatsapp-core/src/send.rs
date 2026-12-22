//! Sending a text, a file or a reaction, and waiting until WhatsApp acknowledges it.

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, Read},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use tokio::{sync::oneshot, task::spawn_blocking, time::timeout};
use whatsapp_rust::{
    MessageId, MessageRef, SendError, SendOptions, SendRequest, Server, UploadOptions,
    bytes::Bytes,
    download::MediaType,
    futures::{StreamExt as _, stream::BoxStream},
    prelude::{Client, Jid, wa},
    protobuf::MessageField,
    wacore::{
        proto_helpers::{MessageBuilderExt, build_quote_context_with_info, build_reaction_message},
        types::message::AddressingMode,
        upload::{EncryptedMediaInfo, MediaEncryptor, UploadSource},
    },
};

use crate::{
    media::{
        FileData, FileKind, MediaRef, OutgoingFile, UploadedFile, file_message, mark_voice_note,
    },
    message::Kind,
    tags,
};

/// How long after a message WhatsApp still accepts an edit.
pub const EDIT_WINDOW: TimeDelta = TimeDelta::minutes(15);

/// How long a lookup of a number or a group's members may take.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// From handing a message to the library to WhatsApp acknowledging it.
const SEND_LIMIT: Duration = Duration::from_secs(20);
/// Taking a small file to WhatsApp's servers. A larger one gets a second more for every
/// [`UPLOAD_PACE`] bytes.
const UPLOAD_LIMIT: Duration = Duration::from_secs(120);
const UPLOAD_PACE: u64 = 256 * 1024;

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
    pub file: Option<Attached>,
}

/// A message's picture or file.
#[derive(Debug)]
pub enum Attached {
    /// Goes to WhatsApp's servers as the message does.
    File(OutgoingFile),
    /// Went there already, by [`upload_file`], so the message itself goes out at once.
    Uploaded(Box<UploadedFile>),
}

impl From<OutgoingFile> for Attached {
    fn from(file: OutgoingFile) -> Self {
        Self::File(file)
    }
}

impl From<UploadedFile> for Attached {
    fn from(file: UploadedFile) -> Self {
        Self::Uploaded(Box::new(file))
    }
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
    /// The picture or file couldn't be read whole.
    #[error("Its picture or file couldn't be read, so it wasn't sent")]
    FileUnreadable,
    /// The message a reaction names is no longer kept.
    #[error("The message it reacts to is no longer kept, so it wasn't sent")]
    TargetGone,
    /// A device is linked and the socket is still opening.
    #[error("WhatsApp is still connecting")]
    Connecting,
    /// Anything else, with nothing more to say.
    #[error("This message couldn't be sent")]
    Failed,
}

impl SendFailure {
    /// Whether another try could work, and can't repeat a message that went out.
    #[must_use]
    pub const fn can_retry(&self) -> bool {
        matches!(
            self,
            Self::Offline | Self::Unreachable | Self::Connecting | Self::FileUnreadable
        )
    }

    /// The refusal for a send the account can't take on: paused, stopped, or not linked.
    #[must_use]
    pub const fn unavailable(&self) -> &'static str {
        match self {
            Self::Paused => "WhatsApp is paused",
            Self::Stopped => "WhatsApp has stopped; reconnect it on the WhatsApp page",
            Self::Connecting => "WhatsApp is still connecting",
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

/// How many acknowledgements to keep when they arrive before anyone is waiting.
const SETTLED_MAX: usize = 128;

#[derive(Default)]
struct Book {
    pending: HashMap<String, oneshot::Sender<Option<String>>>,
    /// Acknowledgements that arrived before `expect`, keyed by message id.
    settled: HashMap<String, Option<String>>,
    order: VecDeque<String>,
}

/// Sends waiting for WhatsApp's acknowledgement, by message id.
///
/// `send` returning `Ok` proves nothing: the library resolves it even for a send WhatsApp goes on
/// to reject. An acknowledgement can also arrive before its id is known, as with a poll, and is
/// kept until something waits for it.
#[derive(Clone, Default)]
pub struct Acks(Arc<Mutex<Book>>);

impl Acks {
    /// Resolves with WhatsApp's error code, if it rejected the message.
    ///
    /// If that acknowledgement already arrived, the receiver is ready at once.
    #[must_use]
    pub fn expect(&self, id: &str) -> oneshot::Receiver<Option<String>> {
        let (settle, settled) = oneshot::channel();
        let mut book = self.lock();
        if let Some(error) = book.settled.remove(id) {
            let _ = settle.send(error);
            return settled;
        }
        book.pending.insert(id.to_owned(), settle);
        settled
    }

    /// Settles the send `id` names, with WhatsApp's error code when it rejected the message.
    pub fn settle(&self, id: &str, error: Option<String>) {
        let mut book = self.lock();
        if let Some(waiting) = book.pending.remove(id) {
            drop(book);
            let _ = waiting.send(error);
            return;
        }
        if book.settled.insert(id.to_owned(), error).is_none() {
            book.order.push_back(id.to_owned());
        }
        while book.order.len() > SETTLED_MAX {
            if let Some(old) = book.order.pop_front() {
                book.settled.remove(&old);
            }
        }
        drop(book);
    }

    /// Drops a send that is no longer being waited on.
    pub fn forget(&self, id: &str) {
        let mut book = self.lock();
        book.pending.remove(id);
        book.settled.remove(id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Book> {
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
    dispatch(client, acks, to, body, extras, false).await
}

/// Sends `extras`' audio as a voice note and waits until WhatsApp acknowledges it.
///
/// A voice note is the same upload with the push-to-talk flag set. That flag is not a field of
/// [`Extras`], so a caller that builds `Extras` by name is unchanged.
///
/// # Errors
/// Why it didn't go out, or may not have. [`SendFailure::Failed`] when `extras` has no file.
pub async fn send_voice_and_confirm(
    client: Arc<Client>,
    acks: Acks,
    to: Recipient,
    extras: Extras,
) -> Result<Sent, SendFailure> {
    dispatch(client, acks, to, String::new(), extras, true).await
}

async fn dispatch(
    client: Arc<Client>,
    acks: Acks,
    to: Recipient,
    body: String,
    extras: Extras,
    voice: bool,
) -> Result<Sent, SendFailure> {
    let jid = match to {
        Recipient::Number(number) => registered(&client, number, false).await?,
        Recipient::ExactNumber(number) => registered(&client, number, true).await?,
        Recipient::Group(id) => id.parse::<Jid>().map_err(|_| SendFailure::Failed)?,
    };

    // Before the acknowledgement is awaited, so a failed upload leaves nothing waiting for one
    let uploaded = match extras.file {
        Some(Attached::File(file)) => Some(upload_file(&client, file).await?),
        Some(Attached::Uploaded(file)) => Some(*file),
        None => None,
    };

    let (text, mentions) = tagged(&client, &jid, body, extras.mentions).await;
    let kind = uploaded
        .as_ref()
        .map_or(Kind::Text, |file| file.kind.into());
    // Only a document carries its name to WhatsApp
    let file_name = uploaded
        .as_ref()
        .filter(|file| file.kind == FileKind::Document)
        .and_then(|file| file.file_name.clone());
    let mut message = match uploaded {
        Some(file) => {
            let context = reply_context(&jid, extras.quote, mentions.clone());
            file_message(file, Some(text.clone()), context)
        }
        None if voice => return Err(SendFailure::Failed),
        None => text_message(&jid, text.clone(), extras.quote, mentions.clone()),
    };
    if voice {
        mark_voice_note(&mut message);
    }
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

/// Takes a file to WhatsApp's servers, ready for a message to carry.
///
/// # Errors
/// [`SendFailure::FileUnreadable`] when its bytes couldn't be read, or weren't as many as it said,
/// [`SendFailure::Unreachable`] when WhatsApp didn't take it in time.
pub async fn upload_file(client: &Client, file: OutgoingFile) -> Result<UploadedFile, SendFailure> {
    let OutgoingFile {
        kind,
        mime_type,
        file_name,
        data,
    } = file;
    let media_type = kind.media_type();
    let limit =
        |length: u64| UPLOAD_LIMIT.saturating_add(Duration::from_secs(length / UPLOAD_PACE));
    let uploading = match data {
        FileData::Whole(data) => {
            let limit = limit(data.len() as u64);
            timeout(limit, client.upload(data, media_type, UploadOptions::new())).await
        }
        FileData::Parts { size, parts } => {
            let (source, info) = encrypted(parts, size, media_type)
                .await
                .map_err(|_| SendFailure::FileUnreadable)?;
            timeout(
                limit(source.len()),
                client.upload_stream(source, info, media_type),
            )
            .await
        }
    };
    let upload = uploading
        .map_err(|_| SendFailure::Unreachable)?
        .map_err(|_| SendFailure::Unreachable)?;
    Ok(UploadedFile {
        kind,
        mime_type,
        file_name,
        upload,
    })
}

/// Encrypts `parts`, which must come to `size` bytes, into an unnamed temporary file.
async fn encrypted(
    mut parts: BoxStream<'static, io::Result<Bytes>>,
    size: u64,
    media_type: MediaType,
) -> io::Result<(Ciphertext, EncryptedMediaInfo)> {
    // What the library does itself for a file it holds whole
    let sidecar = matches!(
        media_type,
        MediaType::Audio | MediaType::Ptt | MediaType::Video | MediaType::Gif
    );
    let mut encryptor =
        MediaEncryptor::new_with_sidecar(media_type, sidecar).map_err(io::Error::other)?;
    let mut out = spawn_blocking(tempfile::tempfile).await??;
    let mut read = 0_u64;
    while let Some(part) = parts.next().await {
        let part = part?;
        read = read.saturating_add(part.len() as u64);
        if read > size {
            return Err(io::Error::other("the file has more bytes than it said"));
        }
        (encryptor, out) = spawn_blocking(move || {
            encryptor.update_to_writer(&part, &mut out)?;
            io::Result::Ok((encryptor, out))
        })
        .await??;
    }
    if read != size {
        return Err(io::Error::other("the file has fewer bytes than it said"));
    }
    spawn_blocking(move || {
        let info = encryptor
            .finalize_to_writer(&mut out)
            .map_err(io::Error::other)?;
        let length = out.metadata()?.len();
        Ok((
            Ciphertext {
                file: Arc::new(out),
                length,
            },
            info,
        ))
    })
    .await?
}

/// An encrypted file on disk, which a retried upload reads again from any point.
struct Ciphertext {
    file: Arc<File>,
    length: u64,
}

impl UploadSource for Ciphertext {
    fn len(&self) -> u64 {
        self.length
    }

    fn reader_from(&self, offset: u64) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(ReadAt {
            file: Arc::clone(&self.file),
            position: offset,
        }))
    }
}

/// Reads from its own place in a shared file, leaving the file's own position alone.
struct ReadAt {
    file: Arc<File>,
    position: u64,
}

impl Read for ReadAt {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(&*self.file, buffer, self.position)?;
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(&*self.file, buffer, self.position)?;
        self.position += read as u64;
        Ok(read)
    }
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

/// Waits for an acknowledgement that may already have arrived, as a poll's does.
///
/// # Errors
/// WhatsApp rejected it, or no acknowledgement arrived.
pub async fn acknowledged(acks: &Acks, id: &str) -> Result<(), SendFailure> {
    let waiting = acks.expect(id);
    let outcome = timeout(SEND_LIMIT, waiting).await;
    acks.forget(id);
    match outcome {
        Ok(Ok(None)) => Ok(()),
        Ok(Ok(Some(code))) => Err(SendFailure::Rejected(code)),
        Ok(Err(_)) | Err(_) => Err(SendFailure::Unconfirmed),
    }
}

/// Whether `sent_at` is still inside WhatsApp's edit window at `now`.
#[must_use]
pub fn within_edit_window(sent_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(sent_at) <= EDIT_WINDOW
}

/// A location pin.
#[must_use]
pub fn location_message(
    latitude: f64,
    longitude: f64,
    name: Option<String>,
    address: Option<String>,
) -> wa::Message {
    let mut location = wa::message::LocationMessage::default();
    location.degrees_latitude = Some(latitude);
    location.degrees_longitude = Some(longitude);
    location.name = name.filter(|name| !name.is_empty());
    location.address = address.filter(|address| !address.is_empty());
    let mut message = wa::Message::default();
    message.location_message = MessageField::some(location);
    message
}

/// A contact card for `name` at `phone`.
#[must_use]
pub fn contact_message(name: &str, phone: &str) -> wa::Message {
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    let shown = vcard_text(name);
    let vcard = format!(
        "BEGIN:VCARD\nVERSION:3.0\nFN:{shown}\nTEL;type=CELL;type=VOICE;waid={digits}:{phone}\nEND:VCARD\n"
    );
    let mut contact = wa::message::ContactMessage::default();
    contact.display_name = Some(name.to_owned());
    contact.vcard = Some(vcard);
    let mut message = wa::Message::default();
    message.contact_message = MessageField::some(contact);
    message
}

/// An edit of the user's own message `message_id`.
///
/// `participant` is the user's jid in a group, in the form that group addresses them by.
#[must_use]
pub fn edit_message(
    chat: &Jid,
    message_id: &str,
    participant: Option<String>,
    body: String,
    mentions: Vec<String>,
) -> wa::Message {
    use wa::message::protocol_message::Type;
    protocol_message(
        chat,
        message_id,
        participant,
        Type::MESSAGE_EDIT,
        Some(text_message(chat, body, None, mentions)),
    )
}

/// A deletion, for everyone, of the user's own message `message_id`.
#[must_use]
pub fn revoke_message(chat: &Jid, message_id: &str) -> wa::Message {
    use wa::message::protocol_message::Type;
    protocol_message(chat, message_id, None, Type::REVOKE, None)
}

fn protocol_message(
    chat: &Jid,
    message_id: &str,
    participant: Option<String>,
    kind: wa::message::protocol_message::Type,
    edited: Option<wa::Message>,
) -> wa::Message {
    let mut key = wa::MessageKey::default();
    key.remote_jid = Some(chat.to_string());
    key.from_me = Some(true);
    key.id = Some(message_id.to_owned());
    key.participant = participant;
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

fn vcard_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' | ';' | ',' => {
                out.push('\\');
                out.push(c);
            }
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out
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
    use whatsapp_rust::{futures::stream, wacore::download::DownloadUtils};

    use super::*;

    const ADA: &str = "8801700000001";
    const GROUP: &str = "120363000000000000@g.us";

    fn sample(length: usize) -> Vec<u8> {
        (0..=u8::MAX).cycle().take(length).collect()
    }

    /// Parts of an odd length, so none lines up with the cipher's blocks.
    fn parts(data: &[u8]) -> BoxStream<'static, io::Result<Bytes>> {
        let parts: Vec<_> = data
            .chunks(70_001)
            .map(|part| Ok(Bytes::copy_from_slice(part)))
            .collect();
        stream::iter(parts).boxed()
    }

    fn read_from(source: &Ciphertext, offset: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        source
            .reader_from(offset)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    #[tokio::test]
    async fn a_file_sent_in_parts_opens_as_it_was() {
        let data = sample(300_007);
        let size = data.len() as u64;
        let (source, info) = encrypted(parts(&data), size, MediaType::Video)
            .await
            .unwrap();
        assert_eq!(info.file_length, size);
        assert!(info.streaming_sidecar.is_some());

        let sealed = read_from(&source, 0);
        assert_eq!(sealed.len() as u64, source.len());
        let opened =
            DownloadUtils::verify_and_decrypt(&sealed, &info.media_key, MediaType::Video).unwrap();
        assert_eq!(opened, data);
        // A resumed upload reads only the rest, and a second reader isn't moved by the first
        assert_eq!(read_from(&source, 100_000), sealed[100_000..]);
        assert_eq!(read_from(&source, 0), sealed);
    }

    #[tokio::test]
    async fn a_file_with_more_or_fewer_bytes_than_it_said_isnt_sent() {
        let data = sample(1000);
        for size in [999, 1001] {
            assert!(
                encrypted(parts(&data), size, MediaType::Document)
                    .await
                    .is_err()
            );
        }
        let (source, info) = encrypted(parts(&data), 1000, MediaType::Document)
            .await
            .unwrap();
        assert!(info.streaming_sidecar.is_none());
        let sealed = read_from(&source, 0);
        assert_eq!(
            DownloadUtils::verify_and_decrypt(&sealed, &info.media_key, MediaType::Document)
                .unwrap(),
            data
        );
    }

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

    #[test]
    fn an_ack_that_arrives_before_its_id_is_known_is_kept() {
        let acks = Acks::default();
        acks.settle("m1", Some("463".to_owned()));
        let mut waiting = acks.expect("m1");
        assert_eq!(waiting.try_recv().unwrap().as_deref(), Some("463"));
    }

    #[test]
    fn an_ack_settles_the_send_that_is_waiting() {
        let acks = Acks::default();
        let mut waiting = acks.expect("m1");
        acks.settle("m1", None);
        assert_eq!(waiting.try_recv().unwrap(), None);
    }

    #[test]
    fn a_location_carries_its_degrees() {
        let message = location_message(
            23.8,
            90.4,
            Some("Home".to_owned()),
            Some("Dhaka".to_owned()),
        );
        let location = message.location_message.as_option().unwrap();
        assert_eq!(location.degrees_latitude, Some(23.8));
        assert_eq!(location.degrees_longitude, Some(90.4));
        assert_eq!(location.name.as_deref(), Some("Home"));
        assert_eq!(location.address.as_deref(), Some("Dhaka"));
    }

    #[test]
    fn a_contact_card_names_the_person_and_their_number() {
        let message = contact_message("Ada", "+8801700000001");
        let contact = message.contact_message.as_option().unwrap();
        assert_eq!(contact.display_name.as_deref(), Some("Ada"));
        let vcard = contact.vcard.as_deref().unwrap();
        assert!(vcard.contains("FN:Ada"));
        assert!(vcard.contains("waid=8801700000001"));
    }

    #[test]
    fn a_revoke_is_the_user_deleting_their_own_message() {
        use wa::message::protocol_message::Type;
        let chat = Jid::pn(ADA);
        let message = revoke_message(&chat, "A1");
        let protocol = message.protocol_message.as_option().unwrap();
        assert_eq!(protocol.r#type, Some(Type::REVOKE));
        let key = protocol.key.as_option().unwrap();
        assert_eq!(key.from_me, Some(true));
        assert_eq!(key.id.as_deref(), Some("A1"));
        assert_eq!(key.participant, None);
    }

    #[test]
    fn an_edit_carries_the_new_text() {
        use wa::message::protocol_message::Type;
        let chat = Jid::pn(ADA);
        let message = edit_message(&chat, "A1", None, "See you at 6".to_owned(), Vec::new());
        let protocol = message.protocol_message.as_option().unwrap();
        assert_eq!(protocol.r#type, Some(Type::MESSAGE_EDIT));
        let edited = protocol.edited_message.as_option().unwrap();
        assert_eq!(edited.conversation.as_deref(), Some("See you at 6"));
    }

    #[test]
    fn an_edit_is_refused_after_the_window() {
        let sent_at = Utc::now();
        assert!(within_edit_window(
            sent_at,
            sent_at + TimeDelta::minutes(14)
        ));
        assert!(!within_edit_window(
            sent_at,
            sent_at + TimeDelta::minutes(16)
        ));
    }

    #[test]
    fn a_voice_note_is_audio_with_the_push_to_talk_flag() {
        let mut audio = wa::message::AudioMessage::default();
        audio.mimetype = Some("audio/ogg; codecs=opus".to_owned());
        let mut message = wa::Message::default();
        message.audio_message = MessageField::some(audio);
        assert_eq!(message.audio_message.as_option().unwrap().ptt, None);
        crate::media::mark_voice_note(&mut message);
        assert_eq!(message.audio_message.as_option().unwrap().ptt, Some(true));
    }
}
