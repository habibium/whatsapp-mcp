//! WhatsApp actions behind [`Sender`], so a test can answer them without a connection.

use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc, time::Duration};

use tokio::{sync::watch, time::timeout};
use whatsapp_core::{
    media::MediaRef,
    message::{Chat, Kind, chat_of_jid},
    send::{
        self, Attached, Extras, Recipient, SendFailure, acknowledged, confirmed, contact_message,
        edit_message, location_message, react_and_confirm, registered, revoke_message,
        send_and_confirm, send_voice_and_confirm, upload_file,
    },
};
use whatsapp_rust::{
    ChatActivity, GroupCreateOptions, GroupDescription, GroupParticipantOptions, GroupSubject,
    MemberAddMode, MessageId, MessageRef, PreviousDescription, ProfilePictureRequest,
    ProfilePictureTarget, ProfilePictureType, TextStatusExpiry, mex_operation,
    prelude::{Client, Jid, Server},
    usync::{
        UsyncContext, UsyncMode, UsyncOutcome, UsyncProtocol, UsyncProtocolResult, UsyncQuery,
        UsyncUser, UsyncUserResult,
    },
    wacore::{iq::mex_operations::fetch_text_status_list, types::message::AddressingMode},
};

use crate::client::{self, LinkState, LinkWait};

/// An async result the [`Sender`] trait can return.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const REQUEST_LIMIT: Duration = Duration::from_secs(30);
const SEND_LIMIT: Duration = Duration::from_secs(20);

/// Why an action didn't happen.
#[derive(Debug, thiserror::Error)]
pub enum ActError {
    /// The send itself failed.
    #[error(transparent)]
    Send(#[from] SendFailure),
    /// A sentence for the agent.
    #[error("{0}")]
    Say(String),
}

/// One action on WhatsApp.
pub enum Op {
    /// A text, a file, or a voice note.
    Send {
        /// Where it goes.
        to: Recipient,
        /// The text, or a caption. Empty for a voice note.
        body: String,
        /// A quote, tags, or a file.
        extras: Extras,
        /// Send the file as a voice note.
        voice: bool,
        /// The message this one quotes.
        reply_to: Option<String>,
    },
    /// A reaction. An empty emoji takes it back.
    React {
        /// The chat.
        to: Recipient,
        /// The message.
        target: send::ReactTarget,
        /// The emoji, or empty.
        emoji: String,
    },
    /// An edit of the user's own message.
    Edit {
        /// The chat.
        to: Recipient,
        /// The message.
        message_id: String,
        /// The new text.
        body: String,
        /// Numbers tagged in the new text.
        mentions: Vec<String>,
    },
    /// Delete the user's own message for everyone.
    Revoke {
        /// The chat.
        to: Recipient,
        /// The message.
        message_id: String,
    },
    /// Delete a message on this account only.
    DeleteForMe {
        /// The chat jid.
        chat: String,
        /// The message.
        message_id: String,
        /// Who wrote it, in a group.
        sender: Option<String>,
        /// Whether the user wrote it.
        from_me: bool,
        /// When it was sent, in milliseconds.
        sent_at_ms: i64,
    },
    /// Read receipts.
    MarkRead {
        /// The chat jid.
        chat: String,
        /// Message id and, in a group, who wrote it.
        items: Vec<(String, Option<String>)>,
    },
    /// Typing, recording, or paused.
    Presence {
        /// The chat jid.
        chat: String,
        /// Which one.
        state: Presence,
    },
    /// A poll.
    Poll {
        /// The chat.
        to: Recipient,
        /// The question.
        question: String,
        /// The choices.
        options: Vec<String>,
        /// How many choices a person may pick.
        selectable: u32,
    },
    /// A location.
    Location {
        /// The chat.
        to: Recipient,
        /// Degrees north.
        latitude: f64,
        /// Degrees east.
        longitude: f64,
        /// A place name.
        name: Option<String>,
        /// A street address.
        address: Option<String>,
    },
    /// A contact card.
    Contact {
        /// The chat.
        to: Recipient,
        /// The person's name.
        name: String,
        /// Their phone number, as written on the card.
        phone: String,
    },
    /// Groups the user is in.
    ListGroups,
    /// One group's details.
    GroupInfo {
        /// The group jid.
        jid: String,
    },
    /// A new group.
    CreateGroup {
        /// Its name.
        name: String,
        /// Phone numbers to add.
        members: Vec<String>,
    },
    /// A group's name, description, or picture.
    UpdateGroup {
        /// The group jid.
        jid: String,
        /// A new name.
        name: Option<String>,
        /// A new description. Empty clears it.
        description: Option<String>,
        /// A JPEG.
        picture: Option<Vec<u8>>,
    },
    /// Add people to a group.
    AddParticipants {
        /// The group jid.
        jid: String,
        /// Phone numbers.
        members: Vec<String>,
    },
    /// Remove people from a group.
    RemoveParticipants {
        /// The group jid.
        jid: String,
        /// Phone numbers.
        members: Vec<String>,
    },
    /// Make people admins.
    PromoteAdmins {
        /// The group jid.
        jid: String,
        /// Phone numbers.
        members: Vec<String>,
    },
    /// Take admin away.
    DemoteAdmins {
        /// The group jid.
        jid: String,
        /// Phone numbers.
        members: Vec<String>,
    },
    /// Leave a group.
    LeaveGroup {
        /// The group jid.
        jid: String,
    },
    /// Block a contact. A phone number, or a `@lid` jid.
    Block {
        /// The phone number or lid jid.
        who: String,
    },
    /// Unblock a contact. A phone number, or a `@lid` jid.
    Unblock {
        /// The phone number or lid jid.
        who: String,
    },
    /// The account's block list.
    Blocklist,
    /// The user's profile.
    Profile,
    /// The user's about text.
    SetStatus {
        /// The text.
        text: String,
    },
}

/// Typing, recording a voice note, or clearing that.
#[derive(Clone, Copy, Debug)]
pub enum Presence {
    /// Typing.
    Typing,
    /// Recording a voice note.
    Recording,
    /// Neither.
    Paused,
}

/// A message WhatsApp accepted.
#[derive(Clone, Debug)]
pub struct Delivery {
    /// The chat it went to.
    pub chat: Chat,
    /// WhatsApp's id.
    pub message_id: String,
    /// The text, after tags were rewritten.
    pub text: String,
    /// Who it tags.
    pub mentions: Vec<String>,
    /// What kind of message it is.
    pub kind: Kind,
    /// A document's name.
    pub file_name: Option<String>,
    /// Where to fetch the file from later.
    pub media: Option<Box<MediaRef>>,
    /// The message it quotes.
    pub reply_to: Option<String>,
}

/// A group in a list.
#[derive(Clone, Debug)]
pub struct GroupHead {
    /// Its jid.
    pub jid: String,
    /// Its name.
    pub name: Option<String>,
}

/// One member.
#[derive(Clone, Debug)]
pub struct MemberFacts {
    /// As WhatsApp addresses them.
    pub jid: String,
    /// Their phone number, when it is known.
    pub number: Option<String>,
    /// Whether they are an admin.
    pub admin: bool,
}

/// A group's details.
#[derive(Clone, Debug)]
pub struct GroupFacts {
    /// Its jid.
    pub jid: String,
    /// Its name.
    pub name: Option<String>,
    /// Its description.
    pub description: Option<String>,
    /// Its members.
    pub members: Vec<MemberFacts>,
    /// Only admins can send.
    pub only_admins_send: bool,
    /// Only admins can change the group's info.
    pub only_admins_edit: bool,
    /// Joining needs approval.
    pub approval_to_join: bool,
    /// Who can add people.
    pub who_can_add: Option<String>,
    /// The invite link, when the user is an admin.
    pub invite_link: Option<String>,
    /// Why the invite link is missing, when asking for it failed.
    pub invite_link_reason: Option<String>,
}

/// The user's own profile.
#[derive(Clone, Debug)]
pub struct ProfileFacts {
    /// The name shown to other people.
    pub name: Option<String>,
    /// The about text.
    pub about: Option<String>,
    /// The profile picture's URL.
    pub picture_url: Option<String>,
}

/// What an action did.
#[derive(Clone, Debug)]
pub enum Outcome {
    /// A message WhatsApp accepted.
    Sent(Delivery),
    /// The groups the user is in.
    Groups(Vec<GroupHead>),
    /// One group.
    Group(GroupFacts),
    /// The user's profile.
    Profile(ProfileFacts),
    /// An action that isn't a new message. The string says what happened.
    Done(String),
    /// People the account has blocked.
    Blocklist(Vec<BlockedContact>),
}

/// One person on the block list, before a saved name is filled in.
#[derive(Clone, Debug)]
pub struct BlockedContact {
    /// As WhatsApp addresses them.
    pub jid: String,
    /// Their phone number, when the jid is a phone jid.
    pub number: Option<String>,
}

/// Sends and changes WhatsApp. Tests use a fake.
pub trait Sender: Send + Sync {
    /// Takes the file `op` sends, if it has one, to WhatsApp, so the message itself goes out at once.
    fn upload(&self, op: Op) -> BoxFuture<'_, Result<Op, ActError>>;

    /// Runs `op`.
    fn perform(&self, op: Op) -> BoxFuture<'_, Result<Outcome, ActError>>;
}

/// The real client.
pub struct Live {
    clients: watch::Receiver<Option<Arc<Client>>>,
    status: watch::Receiver<LinkState>,
    acks: send::Acks,
}

impl Live {
    /// `clients` publishes the client. `status` says whether its socket is up. `acks` is the map the event handler settles.
    #[must_use]
    pub const fn new(
        clients: watch::Receiver<Option<Arc<Client>>>,
        status: watch::Receiver<LinkState>,
        acks: send::Acks,
    ) -> Self {
        Self {
            clients,
            status,
            acks,
        }
    }

    async fn client(&self) -> Result<Arc<Client>, ActError> {
        match client::wait_for_link(&self.status, client::CONNECT_WAIT).await {
            LinkWait::Ready => self
                .clients
                .borrow()
                .clone()
                .ok_or(ActError::Send(SendFailure::Offline)),
            LinkWait::StillConnecting => Err(ActError::Send(SendFailure::Connecting)),
            LinkWait::Unavailable => Err(ActError::Send(SendFailure::Offline)),
        }
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "the client stays for the whole WhatsApp call"
    )]
    async fn run(&self, op: Op) -> Result<Outcome, ActError> {
        let client = self.client().await?;
        let acks = self.acks.clone();
        match op {
            Op::Send {
                to,
                body,
                extras,
                voice,
                reply_to,
            } => send_one(client, acks, to, body, extras, voice, reply_to).await,
            Op::React { to, target, emoji } => react(client, acks, to, target, emoji).await,
            Op::Edit {
                to,
                message_id,
                body,
                mentions,
            } => edit(client, acks, to, message_id, body, mentions).await,
            Op::Revoke { to, message_id } => revoke(client, acks, to, message_id).await,
            Op::DeleteForMe {
                chat,
                message_id,
                sender,
                from_me,
                sent_at_ms,
            } => delete_for_me(&client, chat, message_id, sender, from_me, sent_at_ms).await,
            Op::MarkRead { chat, items } => mark_read(&client, chat, items).await,
            Op::Presence { chat, state } => presence(&client, chat, state).await,
            Op::Poll {
                to,
                question,
                options,
                selectable,
            } => poll(&client, acks, to, question, options, selectable).await,
            Op::Location {
                to,
                latitude,
                longitude,
                name,
                address,
            } => locate(&client, acks, to, latitude, longitude, name, address).await,
            Op::Contact { to, name, phone } => contact_card(&client, acks, to, name, phone).await,
            Op::ListGroups => list_groups(&client).await,
            Op::GroupInfo { jid } => group_info(&client, &jid).await,
            Op::CreateGroup { name, members } => create_group(&client, name, members).await,
            Op::UpdateGroup {
                jid,
                name,
                description,
                picture,
            } => update_group(&client, jid, name, description, picture).await,
            Op::AddParticipants { jid, members } => {
                change_members(&client, jid, members, true).await
            }
            Op::RemoveParticipants { jid, members } => {
                change_members(&client, jid, members, false).await
            }
            Op::PromoteAdmins { jid, members } => change_admins(&client, jid, members, true).await,
            Op::DemoteAdmins { jid, members } => change_admins(&client, jid, members, false).await,
            Op::LeaveGroup { jid } => leave_group(&client, jid).await,
            Op::Block { who } => set_blocked(&client, who, true).await,
            Op::Unblock { who } => set_blocked(&client, who, false).await,
            Op::Blocklist => blocklist(&client).await,
            Op::Profile => profile(&client).await,
            Op::SetStatus { text } => set_status(&client, text).await,
        }
    }
}

impl Sender for Live {
    fn upload(&self, op: Op) -> BoxFuture<'_, Result<Op, ActError>> {
        Box::pin(async move {
            let Op::Send {
                to,
                body,
                extras:
                    Extras {
                        quote,
                        mentions,
                        file: Some(Attached::File(file)),
                    },
                voice,
                reply_to,
            } = op
            else {
                return Ok(op);
            };
            let file = upload_file(&*self.client().await?, file).await?;
            Ok(Op::Send {
                to,
                body,
                extras: Extras {
                    quote,
                    mentions,
                    file: Some(file.into()),
                },
                voice,
                reply_to,
            })
        })
    }

    fn perform(&self, op: Op) -> BoxFuture<'_, Result<Outcome, ActError>> {
        Box::pin(self.run(op))
    }
}

/// A sender that never connects. Reading tests use it.
#[cfg_attr(not(test), allow(dead_code, reason = "reading tests construct it"))]
pub struct Disconnected;

impl Sender for Disconnected {
    fn upload(&self, _op: Op) -> BoxFuture<'_, Result<Op, ActError>> {
        Box::pin(async { Err(ActError::Send(SendFailure::Offline)) })
    }

    fn perform(&self, _op: Op) -> BoxFuture<'_, Result<Outcome, ActError>> {
        Box::pin(async { Err(ActError::Send(SendFailure::Offline)) })
    }
}

/// Counts calls and answers with one fixed message. The integration test uses it.
#[cfg(test)]
pub struct Recorder {
    calls: std::sync::atomic::AtomicU32,
    picture: std::sync::Mutex<Option<Vec<u8>>>,
    group: std::sync::Mutex<Option<String>>,
}

#[cfg(test)]
impl Recorder {
    /// A recorder that has not been called.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            calls: std::sync::atomic::AtomicU32::new(0),
            picture: std::sync::Mutex::new(None),
            group: std::sync::Mutex::new(None),
        }
    }

    /// Answers `get_group_info` with this name.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            calls: std::sync::atomic::AtomicU32::new(0),
            picture: std::sync::Mutex::new(None),
            group: std::sync::Mutex::new(Some(name.into())),
        }
    }

    /// The JPEG from the last `update_group`, when it had one.
    #[must_use]
    pub fn picture(&self) -> Option<Vec<u8>> {
        self.picture.lock().ok().and_then(|guard| guard.clone())
    }

    /// How many actions it was asked to perform.
    #[must_use]
    pub fn calls(&self) -> u32 {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
impl Sender for Recorder {
    fn upload(&self, op: Op) -> BoxFuture<'_, Result<Op, ActError>> {
        Box::pin(async { Ok(op) })
    }

    fn perform(&self, op: Op) -> BoxFuture<'_, Result<Outcome, ActError>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Op::UpdateGroup {
            picture: Some(bytes),
            ..
        } = &op
            && let Ok(mut slot) = self.picture.lock()
        {
            *slot = Some(bytes.clone());
        }
        let group = self.group.lock().ok().and_then(|guard| guard.clone());
        Box::pin(async move {
            match op {
                Op::GroupInfo { jid } => Ok(Outcome::Group(GroupFacts {
                    jid,
                    name: group.filter(|name| !name.trim().is_empty()),
                    description: None,
                    members: Vec::new(),
                    only_admins_send: false,
                    only_admins_edit: false,
                    approval_to_join: false,
                    who_can_add: None,
                    invite_link: None,
                    invite_link_reason: None,
                })),
                Op::Send { to, body, .. } => Ok(Outcome::Sent(Delivery {
                    chat: chat_of_recipient(&to),
                    message_id: "M1".to_owned(),
                    text: body,
                    mentions: Vec::new(),
                    kind: Kind::Text,
                    file_name: None,
                    media: None,
                    reply_to: None,
                })),
                Op::Blocklist => Ok(Outcome::Blocklist(vec![BlockedContact {
                    jid: "8801700000001@s.whatsapp.net".to_owned(),
                    number: Some("8801700000001".to_owned()),
                }])),
                _ => Ok(Outcome::Done("Done.".to_owned())),
            }
        })
    }
}

#[cfg(test)]
fn chat_of_recipient(to: &Recipient) -> Chat {
    match to {
        Recipient::Group(id) => Chat::Group(id.clone()),
        Recipient::Number(number) | Recipient::ExactNumber(number) => Chat::Number(number.clone()),
    }
}

fn note_refusal(error: impl std::fmt::Display) -> String {
    let detail = error.to_string();
    tracing::warn!("{detail}");
    detail
}

fn refused(error: impl std::fmt::Display) -> ActError {
    let detail = note_refusal(error);
    ActError::Say(format!(
        "WhatsApp didn't accept that ({detail}). Check get_status, then try again."
    ))
}

fn unanswered() -> ActError {
    ActError::Say("WhatsApp didn't answer. Check get_status and try again.".to_owned())
}

async fn limited<T, F>(limit: Duration, work: F) -> Result<T, ActError>
where
    F: std::future::Future<Output = Result<T, ActError>>,
{
    timeout(limit, work).await.map_err(|_| unanswered())?
}

fn chat_of(jid: &Jid) -> Chat {
    chat_of_jid(jid).unwrap_or_else(|| Chat::Number(jid.user.to_string()))
}

async fn resolve(client: &Client, to: Recipient) -> Result<Jid, SendFailure> {
    match to {
        Recipient::Number(number) => registered(client, number, false).await,
        Recipient::ExactNumber(number) => registered(client, number, true).await,
        Recipient::Group(id) => id.parse().map_err(|_| SendFailure::Failed),
    }
}

async fn person(client: &Client, raw: &str) -> Result<Jid, ActError> {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if !(7..=15).contains(&digits.len()) {
        return Err(ActError::Say(format!("`{raw}` isn't a phone number.")));
    }
    registered(client, digits, false)
        .await
        .map_err(ActError::Send)
}

async fn own_participant(client: &Client, jid: &Jid) -> Result<Option<String>, SendFailure> {
    if jid.server != Server::Group {
        return Ok(None);
    }
    let routing = timeout(REQUEST_LIMIT, client.groups().routing_info(jid))
        .await
        .map_err(|_| SendFailure::Unreachable)?
        .map_err(|_| SendFailure::Unreachable)?;
    let own = match routing.addressing_mode {
        AddressingMode::Lid => client.lid(),
        AddressingMode::Pn => client.pn(),
    };
    Ok(Some(
        own.ok_or(SendFailure::Failed)?.to_non_ad().to_string(),
    ))
}

fn sent_delivery(sent: send::Sent, reply_to: Option<String>) -> Outcome {
    Outcome::Sent(Delivery {
        chat: chat_of(&sent.chat),
        message_id: sent.id,
        text: sent.text,
        mentions: sent.mentions,
        kind: sent.kind,
        file_name: sent.file_name,
        media: sent.media,
        reply_to,
    })
}

async fn send_one(
    client: Arc<Client>,
    acks: send::Acks,
    to: Recipient,
    body: String,
    extras: Extras,
    voice: bool,
    reply_to: Option<String>,
) -> Result<Outcome, ActError> {
    let sent = if voice {
        send_voice_and_confirm(client, acks, to, extras).await?
    } else {
        send_and_confirm(client, acks, to, body, extras).await?
    };
    Ok(sent_delivery(sent, reply_to))
}

async fn react(
    client: Arc<Client>,
    acks: send::Acks,
    to: Recipient,
    target: send::ReactTarget,
    emoji: String,
) -> Result<Outcome, ActError> {
    react_and_confirm(&client, &acks, to, target, &emoji).await?;
    let message = if emoji.is_empty() {
        "Took the reaction back."
    } else {
        "Sent the reaction."
    };
    Ok(Outcome::Done(message.to_owned()))
}

async fn edit(
    client: Arc<Client>,
    acks: send::Acks,
    to: Recipient,
    message_id: String,
    body: String,
    mentions: Vec<String>,
) -> Result<Outcome, ActError> {
    let jid = resolve(&client, to).await?;
    let (text, mentions) = send::tagged(&client, &jid, body, mentions).await;
    let participant = own_participant(&client, &jid).await?;
    let message = edit_message(
        &jid,
        &message_id,
        participant,
        text.clone(),
        mentions.clone(),
    );
    confirmed(&client, &acks, &jid, message).await?;
    Ok(Outcome::Sent(Delivery {
        chat: chat_of(&jid),
        message_id,
        text,
        mentions,
        kind: Kind::Text,
        file_name: None,
        media: None,
        reply_to: None,
    }))
}

async fn revoke(
    client: Arc<Client>,
    acks: send::Acks,
    to: Recipient,
    message_id: String,
) -> Result<Outcome, ActError> {
    let jid = resolve(&client, to).await?;
    confirmed(&client, &acks, &jid, revoke_message(&jid, &message_id)).await?;
    Ok(Outcome::Done(
        "Deleted the message for everyone.".to_owned(),
    ))
}

async fn delete_for_me(
    client: &Client,
    chat: String,
    message_id: String,
    sender: Option<String>,
    from_me: bool,
    sent_at_ms: i64,
) -> Result<Outcome, ActError> {
    let chat = parse_jid(&chat)?;
    let id = MessageId::new(&message_id)
        .map_err(|_| ActError::Say("That message id isn't one WhatsApp uses.".to_owned()))?;
    let sender = sender.and_then(|sender| sender.parse().ok());
    let target = MessageRef::new(&chat, id, sender.as_ref(), from_me)
        .map_err(|_| ActError::Say("That message can't be deleted from here.".to_owned()))?;
    limited(REQUEST_LIMIT, async {
        client
            .chat_actions()
            .delete_message_for_me(&target, true, Some(sent_at_ms))
            .await
            .map_err(refused)
    })
    .await?;
    Ok(Outcome::Done(
        "Deleted the message on this account.".to_owned(),
    ))
}

async fn mark_read(
    client: &Client,
    chat: String,
    items: Vec<(String, Option<String>)>,
) -> Result<Outcome, ActError> {
    let jid = parse_jid(&chat)?;
    let mut grouped: HashMap<Option<String>, Vec<String>> = HashMap::new();
    for (id, sender) in items {
        grouped.entry(sender).or_default().push(id);
    }
    for (sender, ids) in grouped {
        let sender = sender.and_then(|sender| sender.parse().ok());
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        limited(REQUEST_LIMIT, async {
            client
                .mark_as_read(&jid, sender.as_ref(), &refs)
                .await
                .map_err(refused)
        })
        .await?;
    }
    Ok(Outcome::Done("Marked the messages as read.".to_owned()))
}

async fn presence(client: &Client, chat: String, state: Presence) -> Result<Outcome, ActError> {
    let jid = parse_jid(&chat)?;
    let activity = match state {
        Presence::Typing => ChatActivity::Typing,
        Presence::Recording => ChatActivity::RecordingAudio,
        Presence::Paused => ChatActivity::Idle,
    };
    limited(SEND_LIMIT, async {
        client
            .chatstate()
            .send(&jid, activity)
            .await
            .map_err(refused)
    })
    .await?;
    Ok(Outcome::Done(match state {
        Presence::Typing => "Showing typing.".to_owned(),
        Presence::Recording => "Showing recording.".to_owned(),
        Presence::Paused => "Cleared typing.".to_owned(),
    }))
}

async fn poll(
    client: &Client,
    acks: send::Acks,
    to: Recipient,
    question: String,
    options: Vec<String>,
    selectable: u32,
) -> Result<Outcome, ActError> {
    let jid = resolve(client, to).await?;
    let created = limited(SEND_LIMIT, async {
        client
            .polls()
            .create(jid.clone(), &question, &options, selectable)
            .await
            .map_err(refused)
    })
    .await?;
    let message_id = created.send_result().message_id.as_str().to_owned();
    acknowledged(&acks, &message_id).await?;
    Ok(Outcome::Sent(Delivery {
        chat: chat_of(&jid),
        message_id,
        text: question,
        mentions: Vec::new(),
        kind: Kind::Poll,
        file_name: None,
        media: None,
        reply_to: None,
    }))
}

async fn locate(
    client: &Client,
    acks: send::Acks,
    to: Recipient,
    latitude: f64,
    longitude: f64,
    name: Option<String>,
    address: Option<String>,
) -> Result<Outcome, ActError> {
    let jid = resolve(client, to).await?;
    let text = name
        .clone()
        .unwrap_or_else(|| format!("{latitude}, {longitude}"));
    let message = location_message(latitude, longitude, name, address);
    let message_id = confirmed(client, &acks, &jid, message).await?;
    Ok(Outcome::Sent(Delivery {
        chat: chat_of(&jid),
        message_id,
        text,
        mentions: Vec::new(),
        kind: Kind::Location,
        file_name: None,
        media: None,
        reply_to: None,
    }))
}

async fn contact_card(
    client: &Client,
    acks: send::Acks,
    to: Recipient,
    name: String,
    phone: String,
) -> Result<Outcome, ActError> {
    let jid = resolve(client, to).await?;
    let message = contact_message(&name, &phone);
    let message_id = confirmed(client, &acks, &jid, message).await?;
    Ok(Outcome::Sent(Delivery {
        chat: chat_of(&jid),
        message_id,
        text: name,
        mentions: Vec::new(),
        kind: Kind::Contact,
        file_name: None,
        media: None,
        reply_to: None,
    }))
}

async fn list_groups(client: &Client) -> Result<Outcome, ActError> {
    let groups = limited(REQUEST_LIMIT, async {
        client.groups().list_participating().await.map_err(refused)
    })
    .await?;
    let groups = groups
        .into_iter()
        .map(|group| GroupHead {
            jid: group.id.to_non_ad().to_string(),
            name: group.subject.filter(|name| !name.trim().is_empty()),
        })
        .collect();
    Ok(Outcome::Groups(groups))
}

async fn group_info(client: &Client, jid: &str) -> Result<Outcome, ActError> {
    let jid = parse_jid(jid)?;
    let mut meta = limited(REQUEST_LIMIT, async {
        client.groups().fetch_metadata(&jid).await.map_err(refused)
    })
    .await?;
    client
        .groups()
        .resolve_participant_addresses(&mut meta)
        .await;
    let (invite_link, invite_link_reason) = if user_is_admin(client, &meta) {
        let fetched =
            match timeout(REQUEST_LIMIT, client.groups().get_invite_link(&jid, false)).await {
                Ok(Ok(link)) => Ok(link),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err("WhatsApp didn't answer.".to_owned()),
            };
        invite_link_result(fetched)
    } else {
        (None, None)
    };
    let members = meta
        .participants
        .iter()
        .map(|member| MemberFacts {
            jid: member.jid.to_non_ad().to_string(),
            number: member
                .phone_number
                .as_ref()
                .filter(|phone| phone.is_pn())
                .or_else(|| member.jid.is_pn().then_some(&member.jid))
                .map(|phone| phone.user.to_string()),
            admin: member.is_admin(),
        })
        .collect();
    Ok(Outcome::Group(GroupFacts {
        jid: meta.id.to_non_ad().to_string(),
        name: meta.subject.filter(|name| !name.trim().is_empty()),
        description: meta.description.filter(|text| !text.trim().is_empty()),
        members,
        only_admins_send: meta.is_announcement,
        only_admins_edit: meta.is_locked,
        approval_to_join: meta.membership_approval,
        who_can_add: meta.member_add_mode.map(|mode| match mode {
            MemberAddMode::AdminAdd => "only admins".to_owned(),
            MemberAddMode::AllMemberAdd => "anyone".to_owned(),
        }),
        invite_link,
        invite_link_reason,
    }))
}

fn invite_link_result(
    fetched: Result<String, impl std::fmt::Display>,
) -> (Option<String>, Option<String>) {
    match fetched {
        Ok(link) => (Some(link), None),
        Err(error) => (None, Some(note_refusal(error))),
    }
}

// Members are device 0. The account jid carries its companion device, and a
// member may be a phone jid, a lid, or both.
fn same_person(left: &Jid, right: &Jid) -> bool {
    left.user == right.user && left.server == right.server
}

fn jid_is_account(jid: &Jid, pn: Option<&Jid>, lid: Option<&Jid>) -> bool {
    pn.is_some_and(|own| same_person(jid, own)) || lid.is_some_and(|own| same_person(jid, own))
}

fn account_is_admin(
    pn: Option<&Jid>,
    lid: Option<&Jid>,
    participants: &[whatsapp_rust::GroupParticipant],
) -> bool {
    participants.iter().any(|member| {
        member.is_admin()
            && (jid_is_account(&member.jid, pn, lid)
                || member
                    .phone_number
                    .as_ref()
                    .is_some_and(|phone| jid_is_account(phone, pn, lid))
                || member
                    .lid
                    .as_ref()
                    .is_some_and(|member_lid| jid_is_account(member_lid, pn, lid)))
    })
}

fn user_is_admin(client: &Client, meta: &whatsapp_rust::GroupMetadata) -> bool {
    let pn = client.pn();
    let lid = client.lid();
    account_is_admin(pn.as_ref(), lid.as_ref(), &meta.participants)
}

async fn create_group(
    client: &Client,
    name: String,
    members: Vec<String>,
) -> Result<Outcome, ActError> {
    let mut participants = Vec::with_capacity(members.len());
    for member in &members {
        participants.push(GroupParticipantOptions::from_phone(
            person(client, member).await?,
        ));
    }
    let options = GroupCreateOptions::builder()
        .subject(name.clone())
        .participants(participants)
        .build();
    let created = limited(REQUEST_LIMIT, async {
        client.groups().create_group(options).await.map_err(refused)
    })
    .await?;
    let jid = created.metadata.id.to_non_ad().to_string();
    Ok(Outcome::Done(format!(
        "Created the group {name}. Its jid is {jid}."
    )))
}

#[derive(Debug)]
enum DescriptionChange {
    Set(GroupDescription),
    Clear,
}

#[derive(Debug)]
struct PreparedGroup {
    name: Option<GroupSubject>,
    description: Option<DescriptionChange>,
    picture: Option<Vec<u8>>,
}

enum GroupStep {
    Name(GroupSubject),
    Description(DescriptionChange),
    Picture(Vec<u8>),
}

enum StepFault {
    Unanswered,
    Refused(String),
}

/// Checks the name, description and picture before any of them is sent.
fn prepare_group_edit(
    name: Option<String>,
    description: Option<String>,
    picture: Option<Vec<u8>>,
) -> Result<PreparedGroup, ActError> {
    let name = name
        .map(|name| {
            GroupSubject::new(name)
                .map_err(|_| ActError::Say("That name is too long for a group.".to_owned()))
        })
        .transpose()?;
    let description = description
        .map(|description| {
            if description.is_empty() {
                Ok(DescriptionChange::Clear)
            } else {
                GroupDescription::new(description)
                    .map(DescriptionChange::Set)
                    .map_err(|_| ActError::Say("That description is too long.".to_owned()))
            }
        })
        .transpose()?;
    Ok(PreparedGroup {
        name,
        description,
        picture,
    })
}

fn join_words(words: &[&str]) -> String {
    match words {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// What to tell the agent when a later part of a group edit fails at WhatsApp.
fn group_change_error(applied: &[&str], failed: &str, skipped: &[&str], detail: &str) -> String {
    use std::fmt::Write as _;

    let mut text = String::new();
    if !applied.is_empty() {
        let _ = write!(text, "Updated the {}. ", join_words(applied));
    }
    let _ = write!(text, "WhatsApp didn't accept the {failed} ({detail}).");
    if !skipped.is_empty() {
        let verb = if skipped.len() == 1 { "was" } else { "were" };
        let _ = write!(text, " The {} {verb} not changed.", join_words(skipped));
    }
    text.push_str(" Check get_status, then try again.");
    text
}

async fn attempt<F>(work: F) -> Result<(), StepFault>
where
    F: Future<Output = Result<(), String>>,
{
    match timeout(REQUEST_LIMIT, work).await {
        Err(_) => Err(StepFault::Unanswered),
        Ok(Ok(())) => Ok(()),
        Ok(Err(detail)) => Err(StepFault::Refused(detail)),
    }
}

async fn update_group(
    client: &Client,
    jid: String,
    name: Option<String>,
    description: Option<String>,
    picture: Option<Vec<u8>>,
) -> Result<Outcome, ActError> {
    let jid = parse_jid(&jid)?;
    let prepared = prepare_group_edit(name, description, picture)?;
    let mut steps = Vec::new();
    if let Some(name) = prepared.name {
        steps.push(("name", GroupStep::Name(name)));
    }
    if let Some(description) = prepared.description {
        steps.push(("description", GroupStep::Description(description)));
    }
    if let Some(picture) = prepared.picture {
        steps.push(("picture", GroupStep::Picture(picture)));
    }
    let labels: Vec<&str> = steps.iter().map(|(label, _)| *label).collect();
    let mut applied = Vec::new();
    for (index, (label, step)) in steps.into_iter().enumerate() {
        let result = match step {
            GroupStep::Name(subject) => {
                attempt(async {
                    client
                        .groups()
                        .set_subject(&jid, subject)
                        .await
                        .map_err(note_refusal)
                })
                .await
            }
            GroupStep::Description(change) => {
                let description = match change {
                    DescriptionChange::Set(description) => Some(description),
                    DescriptionChange::Clear => None,
                };
                attempt(async {
                    client
                        .groups()
                        .set_description(&jid, description, PreviousDescription::Resolve)
                        .await
                        .map_err(note_refusal)
                })
                .await
            }
            GroupStep::Picture(picture) => {
                attempt(async {
                    client
                        .groups()
                        .set_profile_picture(&jid, picture)
                        .await
                        .map(|_| ())
                        .map_err(note_refusal)
                })
                .await
            }
        };
        match result {
            Ok(()) => applied.push(label),
            Err(StepFault::Unanswered) => return Err(unanswered()),
            Err(StepFault::Refused(detail)) => {
                return Err(ActError::Say(group_change_error(
                    &applied,
                    label,
                    &labels[index + 1..],
                    &detail,
                )));
            }
        }
    }
    Ok(Outcome::Done("Updated the group.".to_owned()))
}

async fn change_members(
    client: &Client,
    jid: String,
    members: Vec<String>,
    add: bool,
) -> Result<Outcome, ActError> {
    let jid = parse_jid(&jid)?;
    let mut people = Vec::with_capacity(members.len());
    for member in &members {
        people.push(person(client, member).await?);
    }
    limited(REQUEST_LIMIT, async {
        if add {
            client
                .groups()
                .add_participants(&jid, &people)
                .await
                .map(|_| ())
                .map_err(refused)
        } else {
            client
                .groups()
                .remove_participants(&jid, &people)
                .await
                .map(|_| ())
                .map_err(refused)
        }
    })
    .await?;
    let message = if add {
        "Added them to the group."
    } else {
        "Removed them from the group."
    };
    Ok(Outcome::Done(message.to_owned()))
}

async fn blocklist(client: &Client) -> Result<Outcome, ActError> {
    let entries = limited(REQUEST_LIMIT, async {
        client.blocking().get_blocklist().await.map_err(refused)
    })
    .await?;
    let blocked = entries
        .into_iter()
        .map(|entry| {
            let jid = entry.jid.to_non_ad();
            let number = jid.is_pn().then(|| jid.user.to_string());
            BlockedContact {
                jid: jid.to_string(),
                number,
            }
        })
        .collect();
    Ok(Outcome::Blocklist(blocked))
}

async fn set_blocked(client: &Client, who: String, block: bool) -> Result<Outcome, ActError> {
    let jid = contact_jid(client, &who).await?;
    limited(REQUEST_LIMIT, async {
        let result = if block {
            client.blocking().block(&jid).await
        } else {
            client.blocking().unblock(&jid).await
        };
        result.map_err(|error| block_refused(error, block))
    })
    .await?;
    let message = if block {
        "Blocked them."
    } else {
        "Unblocked them."
    };
    Ok(Outcome::Done(message.to_owned()))
}

fn block_refused(error: whatsapp_rust::BlockingError, block: bool) -> ActError {
    if let whatsapp_rust::BlockingError::InvalidJid(_) = error {
        let verb = if block { "block" } else { "unblock" };
        return ActError::Say(format!(
            "WhatsApp can't {verb} that contact yet. Open the chat once, then try again."
        ));
    }
    refused(error)
}

async fn contact_jid(client: &Client, who: &str) -> Result<Jid, ActError> {
    if who.ends_with("@lid") {
        let jid = parse_jid(who)?;
        if jid.is_lid() {
            return Ok(jid);
        }
        return Err(ActError::Say(
            "That isn't a contact jid. It looks like 123...@lid.".to_owned(),
        ));
    }
    person(client, who).await
}

async fn change_admins(
    client: &Client,
    jid: String,
    members: Vec<String>,
    promote: bool,
) -> Result<Outcome, ActError> {
    let jid = parse_jid(&jid)?;
    let mut people = Vec::with_capacity(members.len());
    for member in &members {
        people.push(person(client, member).await?);
    }
    limited(REQUEST_LIMIT, async {
        if promote {
            client
                .groups()
                .promote_participants(&jid, &people)
                .await
                .map(|_| ())
                .map_err(refused)
        } else {
            client
                .groups()
                .demote_participants(&jid, &people)
                .await
                .map(|_| ())
                .map_err(refused)
        }
    })
    .await?;
    let message = if promote {
        "Promoted them."
    } else {
        "Demoted them."
    };
    Ok(Outcome::Done(message.to_owned()))
}

async fn leave_group(client: &Client, jid: String) -> Result<Outcome, ActError> {
    let jid = parse_jid(&jid)?;
    limited(REQUEST_LIMIT, async {
        client.groups().leave(&jid).await.map_err(refused)
    })
    .await?;
    Ok(Outcome::Done("Left the group.".to_owned()))
}

async fn profile(client: &Client) -> Result<Outcome, ActError> {
    let name = {
        let name = client.push_name();
        (!name.trim().is_empty()).then_some(name)
    };
    let Some(own) = client.pn() else {
        return Ok(Outcome::Profile(ProfileFacts {
            name,
            about: None,
            picture_url: None,
        }));
    };
    let about = about_of(client, &own).await;
    let picture_url = timeout(
        REQUEST_LIMIT,
        client.pictures().lookup(ProfilePictureRequest::new(
            ProfilePictureTarget::Contact(&own),
            ProfilePictureType::Full,
        )),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(whatsapp_rust::ProfilePictureLookup::into_found)
    .map(|picture| picture.url);
    Ok(Outcome::Profile(ProfileFacts {
        name,
        about,
        picture_url,
    }))
}

async fn set_status(client: &Client, text: String) -> Result<Outcome, ActError> {
    limited(REQUEST_LIMIT, async {
        client
            .profile()
            .set_text_status(&text, None, TextStatusExpiry::Never)
            .await
            .map_err(refused)
    })
    .await?;
    Ok(Outcome::Done("Updated the about text.".to_owned()))
}

fn filled(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn text_status_of(user: &UsyncUserResult) -> Option<String> {
    user.protocols.iter().find_map(|protocol| {
        let UsyncProtocolResult::TextStatus(UsyncOutcome::Value(status)) = protocol else {
            return None;
        };
        filled(status.text.as_deref())
    })
}

fn legacy_status_of(user: &UsyncUserResult) -> Option<String> {
    user.protocols.iter().find_map(|protocol| {
        let UsyncProtocolResult::Status(UsyncOutcome::Value(status)) = protocol else {
            return None;
        };
        filled(status.status.as_deref())
    })
}

fn about_from(users: &[UsyncUserResult]) -> Option<String> {
    users
        .iter()
        .find_map(text_status_of)
        .or_else(|| users.iter().find_map(legacy_status_of))
}

async fn about_of(client: &Client, own: &Jid) -> Option<String> {
    if let Some(text) = mex_about(client, own).await {
        return Some(text);
    }
    match usync_about(client, own).await {
        Ok(Some(text)) => Some(text),
        Ok(None) | Err(()) => legacy_about(client, own).await,
    }
}

// A null last_update_time asks for the current text. WhatsApp Web sends the
// same shape for `WAWebMexFetchTextStatusListJobQuery`.
fn text_status_variables(jids: &[String]) -> serde_json::Value {
    serde_json::json!({
        "input": jids
            .iter()
            .map(|jid| serde_json::json!({ "jid": jid, "last_update_time": null }))
            .collect::<Vec<_>>()
    })
}

fn about_from_text_status_list(data: &serde_json::Value) -> Option<String> {
    data.get("xwa2_text_status_list")?
        .as_array()?
        .iter()
        .find_map(|item| filled(item.get("text").and_then(serde_json::Value::as_str)))
}

async fn mex_about(client: &Client, own: &Jid) -> Option<String> {
    let mut jids = vec![own.to_non_ad().to_string()];
    if let Some(lid) = client.lid() {
        let lid = lid.to_non_ad().to_string();
        if !jids.contains(&lid) {
            jids.push(lid);
        }
    }
    let variables = text_status_variables(&jids);
    let response = match timeout(
        REQUEST_LIMIT,
        client
            .mex()
            .execute(mex_operation!(fetch_text_status_list).raw_request(&variables)),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            tracing::warn!("couldn't read the about text: {error}");
            return None;
        }
        Err(_) => {
            tracing::warn!("couldn't read the about text: WhatsApp didn't answer");
            return None;
        }
    };
    let Some(data) = response.data.as_ref() else {
        tracing::debug!("the text status list had no data");
        return None;
    };
    about_from_text_status_list(data)
}

async fn usync_about(client: &Client, own: &Jid) -> Result<Option<String>, ()> {
    let mut users = vec![UsyncUser::from_jid(own.to_non_ad())];
    if let Some(lid) = client.lid() {
        let lid = lid.to_non_ad();
        if &lid != own {
            users.push(UsyncUser::from_jid(lid));
        }
    }
    // `ephemeral_duration_sec="-1"` is not a u64, so asking for `text_status`
    // makes the parser drop the status text in the same reply.
    let query = UsyncQuery::new(
        UsyncMode::Query,
        UsyncContext::Interactive,
        vec![UsyncProtocol::Status],
        users,
    )
    .map_err(|error| {
        tracing::warn!("couldn't read the about text: {error}");
    })?;
    let response = match timeout(REQUEST_LIMIT, client.query_usync(query)).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            tracing::warn!("couldn't read the about text: {error}");
            return Err(());
        }
        Err(_) => {
            tracing::warn!("couldn't read the about text: WhatsApp didn't answer");
            return Err(());
        }
    };
    Ok(about_from(&response.users))
}

fn about_for_jid<'a>(
    own: &Jid,
    rows: impl IntoIterator<Item = (&'a Jid, Option<&'a str>)>,
) -> Option<String> {
    let own = own.to_non_ad();
    rows.into_iter().find_map(|(jid, status)| {
        let jid = jid.to_non_ad();
        (jid.user == own.user && jid.server == own.server)
            .then(|| filled(status))
            .flatten()
    })
}

async fn legacy_about(client: &Client, own: &Jid) -> Option<String> {
    let info = match timeout(
        REQUEST_LIMIT,
        client.contacts().get_user_info(std::slice::from_ref(own)),
    )
    .await
    {
        Ok(Ok(info)) => info,
        Ok(Err(error)) => {
            tracing::warn!("couldn't read the about text: {error}");
            return None;
        }
        Err(_) => {
            tracing::warn!("couldn't read the about text: WhatsApp didn't answer");
            return None;
        }
    };
    // The account jid includes its companion device. The reply is keyed by device 0.
    about_for_jid(
        own,
        info.iter()
            .map(|(jid, entry)| (jid, entry.status.as_deref())),
    )
}

fn parse_jid(raw: &str) -> Result<Jid, ActError> {
    raw.parse()
        .map_err(|_| ActError::Say("That isn't a phone number or a group jid.".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_keeps_the_sentence_and_names_the_whatsapp_error() {
        let ActError::Say(text) = refused(
            "received a server error response: code=406, text=not-acceptable, class=None, backoff=None",
        ) else {
            panic!("a refusal is a sentence");
        };
        assert!(text.starts_with("WhatsApp didn't accept that ("), "{text}");
        assert!(text.contains("code=406"), "{text}");
        assert!(text.contains("not-acceptable"), "{text}");
        assert!(
            text.ends_with("). Check get_status, then try again."),
            "{text}"
        );
    }

    #[test]
    fn a_group_edit_is_rejected_before_any_part_would_be_sent() {
        let err = prepare_group_edit(Some("x".repeat(101)), Some("Fine".to_owned()), None)
            .expect_err("a name past WhatsApp's limit");
        let ActError::Say(text) = err else {
            panic!("a bad name is a sentence");
        };
        assert_eq!(text, "That name is too long for a group.");

        let err = prepare_group_edit(Some("Fine".to_owned()), Some("y".repeat(2049)), None)
            .expect_err("a description past WhatsApp's limit");
        let ActError::Say(text) = err else {
            panic!("a bad description is a sentence");
        };
        assert_eq!(text, "That description is too long.");

        let prepared =
            prepare_group_edit(Some("Fine".to_owned()), Some(String::new()), None).unwrap();
        assert!(prepared.name.is_some());
        assert!(matches!(
            prepared.description,
            Some(DescriptionChange::Clear)
        ));
    }

    #[test]
    fn a_partial_group_change_says_what_stuck_and_what_did_not() {
        let detail = "received a server error response: code=406, text=not-acceptable";
        assert_eq!(
            group_change_error(&["name", "description"], "picture", &[], detail),
            format!(
                "Updated the name and description. WhatsApp didn't accept the picture ({detail}). Check get_status, then try again."
            )
        );
        assert_eq!(
            group_change_error(&[], "name", &["description", "picture"], detail),
            format!(
                "WhatsApp didn't accept the name ({detail}). The description and picture were not changed. Check get_status, then try again."
            )
        );
        assert_eq!(
            group_change_error(&["name"], "description", &["picture"], detail),
            format!(
                "Updated the name. WhatsApp didn't accept the description ({detail}). The picture was not changed. Check get_status, then try again."
            )
        );
    }

    fn user_result(protocol: &str) -> whatsapp_rust::usync::UsyncUserResult {
        serde_json::from_str(&format!(r#"{{"protocols":[{protocol}]}}"#)).unwrap()
    }

    fn text_status(text: &str) -> String {
        format!(
            r#"{{"type":"text_status","data":{{"type":"value","data":{{"text":{text},"emoji":null,"ephemeral_duration_seconds":null,"last_update_time":null}}}}}}"#
        )
    }

    fn legacy_status(text: &str) -> String {
        format!(
            r#"{{"type":"status","data":{{"type":"value","data":{{"status":{text},"timestamp":null}}}}}}"#
        )
    }

    #[test]
    fn the_about_text_comes_from_text_status_and_falls_back_to_the_old_status() {
        let text = serde_json::to_string("At the office").unwrap();
        assert_eq!(
            about_from(std::slice::from_ref(&user_result(&text_status(&text)))).as_deref(),
            Some("At the office")
        );
        let blank = serde_json::to_string("  ").unwrap();
        let old = serde_json::to_string("Legacy").unwrap();
        let preferred = format!("{},{}", text_status(&text), legacy_status(&old));
        assert_eq!(
            about_from(std::slice::from_ref(&user_result(&preferred))).as_deref(),
            Some("At the office")
        );
        let both = format!("{},{}", text_status(&blank), legacy_status(&old));
        assert_eq!(
            about_from(std::slice::from_ref(&user_result(&both))).as_deref(),
            Some("Legacy")
        );
        assert_eq!(
            about_from(std::slice::from_ref(&user_result(&text_status(&blank)))).as_deref(),
            None
        );
    }

    #[test]
    fn the_about_text_comes_from_the_text_status_list() {
        let data = serde_json::json!({
            "xwa2_text_status_list": [
                {
                    "jid": "15555550199@lid",
                    "text": "  ",
                    "emoji": { "content": "👋" },
                    "ephemeral_duration_sec": "-1",
                    "last_update_time": 1
                },
                {
                    "jid": "15555550100@s.whatsapp.net",
                    "text": " At the office ",
                    "last_update_time": 2
                }
            ]
        });
        assert_eq!(
            about_from_text_status_list(&data).as_deref(),
            Some("At the office")
        );
        let empty = serde_json::json!({ "xwa2_text_status_list": [] });
        assert_eq!(about_from_text_status_list(&empty), None);
        let missing = serde_json::json!({});
        assert_eq!(about_from_text_status_list(&missing), None);
        let blank = serde_json::json!({
            "xwa2_text_status_list": [
                { "jid": "15555550100@s.whatsapp.net", "text": " " }
            ]
        });
        assert_eq!(about_from_text_status_list(&blank), None);
    }

    #[test]
    fn the_about_text_matches_the_account_without_its_device() {
        let own = Jid::pn("15555550100").with_device(44);
        let stored = Jid::pn("15555550100");
        let other = Jid::pn("15555550199");
        assert_eq!(
            about_for_jid(
                &own,
                [
                    (&stored, Some("At the office")),
                    (&other, Some("Elsewhere"))
                ]
            )
            .as_deref(),
            Some("At the office")
        );
        assert_eq!(
            about_for_jid(&own, [(&stored, Some("  "))]).as_deref(),
            None
        );
        assert_eq!(
            about_for_jid(&own, [(&other, Some("Elsewhere"))]).as_deref(),
            None
        );

        let asked = text_status_variables(&[
            "15555550100@s.whatsapp.net".to_owned(),
            "15555550199@lid".to_owned(),
        ]);
        assert_eq!(
            asked,
            serde_json::json!({
                "input": [
                    { "jid": "15555550100@s.whatsapp.net", "last_update_time": null },
                    { "jid": "15555550199@lid", "last_update_time": null }
                ]
            })
        );
    }

    fn admin(jid: Jid) -> whatsapp_rust::GroupParticipant {
        let mut member = whatsapp_rust::GroupParticipant::new(jid);
        member.participant_type = whatsapp_rust::ParticipantType::Admin;
        member
    }

    #[test]
    fn an_admin_matches_across_a_phone_jid_and_a_lid_ignoring_the_device() {
        let pn = Jid::pn("15555550100").with_device(44);
        let lid = Jid::lid("100000000000001").with_device(44);
        let mut as_lid = admin(Jid::lid("100000000000001"));
        assert!(account_is_admin(
            Some(&pn),
            Some(&lid),
            std::slice::from_ref(&as_lid)
        ));

        let mut as_phone = admin(Jid::pn("15555550100"));
        assert!(account_is_admin(
            Some(&pn),
            None,
            std::slice::from_ref(&as_phone)
        ));

        as_lid.jid = Jid::lid("999");
        as_lid.phone_number = Some(Jid::pn("15555550100"));
        assert!(account_is_admin(
            Some(&pn),
            Some(&lid),
            std::slice::from_ref(&as_lid)
        ));

        as_phone.jid = Jid::pn("15555550199");
        as_phone.lid = Some(Jid::lid("100000000000001"));
        as_phone.participant_type = whatsapp_rust::ParticipantType::SuperAdmin;
        assert!(account_is_admin(
            None,
            Some(&lid),
            std::slice::from_ref(&as_phone)
        ));

        let member = whatsapp_rust::GroupParticipant::new(Jid::lid("100000000000001"));
        assert!(!account_is_admin(
            Some(&pn),
            Some(&lid),
            std::slice::from_ref(&member)
        ));
        let stranger = admin(Jid::lid("100000000000002"));
        assert!(!account_is_admin(
            Some(&pn),
            Some(&lid),
            std::slice::from_ref(&stranger)
        ));
    }

    #[test]
    fn a_failed_invite_link_stays_null_and_keeps_the_reason() {
        let (link, reason) = invite_link_result(Ok::<String, &str>(
            "https://chat.whatsapp.com/abc".to_owned(),
        ));
        assert_eq!(link.as_deref(), Some("https://chat.whatsapp.com/abc"));
        assert_eq!(reason, None);
        let (link, reason) = invite_link_result(Err("code=403, text=forbidden"));
        assert_eq!(link, None);
        assert_eq!(reason.as_deref(), Some("code=403, text=forbidden"));
    }
}
