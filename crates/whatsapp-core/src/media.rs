//! Pictures and files: what's kept to fetch a received one later, and the message that carries one
//! being sent.

use std::{fmt, io};

use anyhow::{Context as _, anyhow};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use whatsapp_rust::{
    MediaRetryResult, MediaReuploadRequest, MessageId, MessageRef,
    bytes::Bytes,
    download::{ClientDownloadError, DownloadLimits, MediaType},
    futures::stream::BoxStream,
    prelude::{Client, Jid, wa},
    upload::UploadResponse,
    wacore::download::MediaDecryptionError,
};

use crate::message::Kind;

/// The largest received file this layer opens. Base64 makes one about a third larger in an answer.
pub const FILE_MAX: usize = 16 * 1024 * 1024;

/// The largest file that can be sent: WhatsApp's own limit for a document.
pub const SEND_MAX: u64 = 2_000_000_000;

/// WhatsApp takes a video of up to 64 MB everywhere, and up to 100 MB on a fast connection.
const VIDEO_MAX: u64 = 64_000_000;

/// WhatsApp doesn't publish a limit for a picture or audio, so these keep to the one it had for
/// all media.
const INLINE_MAX: u64 = FILE_MAX as u64;

/// What WhatsApp needs to hand over a received file again: where it is and the key that opens it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRef {
    /// Where WhatsApp stored the file.
    pub direct_path: String,
    /// Base64.
    pub media_key: String,
    /// Base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_sha256: Option<String>,
    /// Base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_enc_sha256: Option<String>,
    /// The file's size, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_length: Option<u64>,
    /// The file's media type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

impl MediaRef {
    /// The reference a message's picture, video, voice note, file or sticker carries.
    ///
    /// `None` for any other message, or one whose file can't be fetched.
    #[must_use]
    pub fn of(message: &wa::Message) -> Option<Self> {
        let encode = |bytes: Option<&Vec<u8>>| bytes.map(|bytes| BASE64_STANDARD.encode(bytes));
        macro_rules! reference {
            ($media:expr) => {{
                let media = $media;
                Some(Self {
                    direct_path: media.direct_path.clone().filter(|path| !path.is_empty())?,
                    media_key: encode(media.media_key.as_ref())?,
                    file_sha256: encode(media.file_sha256.as_ref()),
                    file_enc_sha256: encode(media.file_enc_sha256.as_ref()),
                    file_length: media.file_length,
                    mime_type: media.mimetype.clone(),
                })
            }};
        }
        if let Some(image) = message.image_message.as_option() {
            reference!(image)
        } else if let Some(video) = message.video_message.as_option() {
            reference!(video)
        } else if let Some(audio) = message.audio_message.as_option() {
            reference!(audio)
        } else if let Some(document) = message.document_message.as_option() {
            reference!(document)
        } else if let Some(sticker) = message.sticker_message.as_option() {
            reference!(sticker)
        } else {
            None
        }
    }

    /// A message the library can download from, of the kind the kept message was.
    ///
    /// # Errors
    /// A stored key or hash isn't base64, or the kind carries no file.
    pub fn downloadable(&self, kind: Kind) -> Result<Box<dyn Downloadable>, &'static str> {
        let decode = |text: &str| {
            BASE64_STANDARD
                .decode(text)
                .map_err(|_| "a stored key is damaged")
        };
        let key = decode(&self.media_key)?;
        let sha = self.file_sha256.as_deref().map(decode).transpose()?;
        let enc = self.file_enc_sha256.as_deref().map(decode).transpose()?;
        let path = Some(self.direct_path.clone());
        macro_rules! message {
            ($type:ty) => {{
                let mut media = <$type>::default();
                media.direct_path = path;
                media.media_key = Some(key);
                media.file_sha256 = sha;
                media.file_enc_sha256 = enc;
                media.file_length = self.file_length;
                media.mimetype = self.mime_type.clone();
                Box::new(media) as Box<dyn Downloadable>
            }};
        }
        Ok(match kind {
            Kind::Image => message!(wa::message::ImageMessage),
            Kind::Video => message!(wa::message::VideoMessage),
            Kind::Audio => message!(wa::message::AudioMessage),
            Kind::Document => message!(wa::message::DocumentMessage),
            Kind::Sticker => message!(wa::message::StickerMessage),
            Kind::Text | Kind::Location | Kind::Contact | Kind::Poll => {
                return Err("this message has no file");
            }
        })
    }

    /// The media key, as asking the phone to upload the file again needs it.
    #[must_use]
    pub fn key(&self) -> Option<[u8; 32]> {
        BASE64_STANDARD
            .decode(&self.media_key)
            .ok()?
            .try_into()
            .ok()
    }
}

/// A file the library can download.
pub use whatsapp_rust::wacore::download::Downloadable;

/// WhatsApp dropped a file and the phone couldn't hand back a copy that opens.
#[derive(Debug, thiserror::Error)]
pub enum FileGone {
    /// The phone no longer has it.
    #[error("the phone no longer has the file")]
    NotOnPhone,
    /// The phone sent a copy under a key it doesn't share: it does this for older files.
    #[error("the phone sent a copy that doesn't open")]
    Rekeyed,
    /// The phone didn't answer, as when it's offline.
    #[error("the phone didn't answer: {0}")]
    NoAnswer(String),
}

/// What a file an agent sends goes out as
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "text", rename_all = "lowercase"))]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    /// A picture WhatsApp shows inline.
    Image,
    /// A video WhatsApp shows inline.
    Video,
    /// Audio, including a voice note.
    Audio,
    /// Anything else, sent as a file to download.
    Document,
}

impl FileKind {
    /// A picture WhatsApp shows inline only as JPEG or PNG, a video only as MP4; anything else
    /// goes as a file to download.
    #[must_use]
    pub fn of(mime_type: &str) -> Self {
        match mime_type {
            "image/jpeg" | "image/png" => Self::Image,
            "video/mp4" | "video/3gpp" => Self::Video,
            "audio/ogg" | "audio/mpeg" | "audio/mp4" | "audio/aac" | "audio/amr" => Self::Audio,
            _ => Self::Document,
        }
    }

    /// As [`FileKind::of`], but a picture, video or audio too large to show in the chat goes as a
    /// file to download.
    #[must_use]
    pub fn sized(mime_type: &str, size: u64) -> Self {
        let kind = Self::of(mime_type);
        let largest = match kind {
            Self::Video => VIDEO_MAX,
            Self::Image | Self::Audio => INLINE_MAX,
            Self::Document => return kind,
        };
        if size > largest { Self::Document } else { kind }
    }

    /// The kind as stored: `image`, `video`, `audio` or `document`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Document => "document",
        }
    }

    /// The library's upload type for this kind.
    #[must_use]
    pub const fn media_type(self) -> MediaType {
        match self {
            Self::Image => MediaType::Image,
            Self::Video => MediaType::Video,
            Self::Audio => MediaType::Audio,
            Self::Document => MediaType::Document,
        }
    }
}

impl From<FileKind> for Kind {
    fn from(kind: FileKind) -> Self {
        match kind {
            FileKind::Image => Self::Image,
            FileKind::Video => Self::Video,
            FileKind::Audio => Self::Audio,
            FileKind::Document => Self::Document,
        }
    }
}

/// The bytes of a file on its way out.
pub enum FileData {
    /// All of them.
    Whole(Vec<u8>),
    /// Read once, in order, so a large file never sits in memory whole.
    Parts {
        /// How many bytes `parts` gives. Any more or fewer fail the send.
        size: u64,
        /// The bytes, in parts of any length.
        parts: BoxStream<'static, io::Result<Bytes>>,
    },
}

impl FileData {
    /// How many bytes the file has.
    #[must_use]
    pub const fn size(&self) -> u64 {
        match self {
            Self::Whole(data) => data.len() as u64,
            Self::Parts { size, .. } => *size,
        }
    }
}

impl From<Vec<u8>> for FileData {
    fn from(data: Vec<u8>) -> Self {
        Self::Whole(data)
    }
}

impl fmt::Debug for FileData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Whole(_) => "Whole",
            Self::Parts { .. } => "Parts",
        };
        f.debug_struct(name).field("size", &self.size()).finish()
    }
}

/// A file on its way out.
#[derive(Debug)]
pub struct OutgoingFile {
    /// How it goes out.
    pub kind: FileKind,
    /// Its media type, as a browser would name it.
    pub mime_type: String,
    /// Its name, for a document.
    pub file_name: Option<String>,
    /// The bytes to upload.
    pub data: FileData,
}

/// A file WhatsApp's servers hold, ready to go in a message.
#[derive(Clone, Debug)]
pub struct UploadedFile {
    /// How it goes out.
    pub kind: FileKind,
    /// Its media type, as a browser would name it.
    pub mime_type: String,
    /// Its name, for a document.
    pub file_name: Option<String>,
    /// Where it is and the key that opens it.
    pub upload: UploadResponse,
}

/// The message that carries an uploaded file.
///
/// A caption goes with a picture, video or file. A voice note or audio can't carry one.
#[must_use]
pub fn file_message(
    file: UploadedFile,
    caption: Option<String>,
    context: Option<wa::ContextInfo>,
) -> wa::Message {
    let UploadedFile {
        kind,
        mime_type,
        file_name,
        upload,
    } = file;
    let caption = caption.filter(|caption| !caption.is_empty());
    let mut message = wa::Message::default();
    macro_rules! fill {
        ($media:ident) => {{
            $media.url = Some(upload.url);
            $media.direct_path = Some(upload.direct_path);
            $media.media_key = Some(upload.media_key.to_vec());
            $media.file_sha256 = Some(upload.file_sha256.to_vec());
            $media.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
            $media.file_length = Some(upload.file_length);
            $media.media_key_timestamp = Some(upload.media_key_timestamp);
            $media.mimetype = Some(mime_type);
            if let Some(context) = context {
                $media.context_info = context.into();
            }
        }};
    }
    match kind {
        FileKind::Image => {
            let mut image = wa::message::ImageMessage::default();
            fill!(image);
            image.caption = caption;
            message.image_message = image.into();
        }
        FileKind::Video => {
            let mut video = wa::message::VideoMessage::default();
            fill!(video);
            video.caption = caption;
            video.streaming_sidecar = upload.streaming_sidecar;
            message.video_message = video.into();
        }
        FileKind::Audio => {
            let mut audio = wa::message::AudioMessage::default();
            let sidecar = upload.streaming_sidecar.clone();
            fill!(audio);
            audio.streaming_sidecar = sidecar;
            message.audio_message = audio.into();
        }
        FileKind::Document => {
            let mut document = wa::message::DocumentMessage::default();
            fill!(document);
            document.file_name.clone_from(&file_name);
            document.title = file_name;
            document.caption = caption;
            message.document_message = document.into();
        }
    }
    message
}

/// Marks an audio message as a voice note. Other messages are left alone.
pub fn mark_voice_note(message: &mut wa::Message) {
    if let Some(audio) = message.audio_message.as_option_mut() {
        audio.ptt = Some(true);
    }
}

/// A received picture or file to fetch, and the message it came in, which asking the phone for it
/// again names.
pub struct Download {
    /// What the message was, which decides how the file is opened.
    pub kind: Kind,
    /// Where the file is and the key that opens it.
    pub media: MediaRef,
    /// The chat the message is in.
    pub chat: Jid,
    /// The message's id.
    pub message_id: String,
    /// Who wrote it, in a group.
    pub sender: Option<Jid>,
    /// Whether the account itself sent it.
    pub from_me: bool,
}

/// Downloads `file`, asking the phone to upload it again when WhatsApp has dropped the copy.
///
/// # Errors
/// The file is larger than [`FILE_MAX`], its key is damaged, the phone can't hand back a copy that
/// opens ([`FileGone`]), or the download failed. [`FileGone`] is the error itself, so a caller can
/// match on it.
pub async fn fetch_media(client: &Client, download: Download) -> anyhow::Result<Vec<u8>> {
    if download
        .media
        .file_length
        .is_some_and(|length| length > FILE_MAX as u64)
    {
        anyhow::bail!("the file is larger than 16 MB");
    }
    let limits = DownloadLimits::new(FILE_MAX as u64 + 1024, FILE_MAX as u64);
    let first = download
        .media
        .downloadable(download.kind)
        .map_err(|problem| anyhow!(problem))?;
    match client.download(&*first, limits).await {
        Ok(bytes) => return Ok(bytes),
        // A 403, 404 or 410: WhatsApp dropped the file, and the phone may upload it again
        Err(ClientDownloadError::ReferenceRejected(_)) => {}
        Err(failure) => return Err(failure.into()),
    }
    let key = download.media.key().context("the file's key is damaged")?;
    let target = MessageRef::new(
        &download.chat,
        MessageId::new(&download.message_id)?,
        download.sender.as_ref(),
        download.from_me,
    )?;
    let request = MediaReuploadRequest {
        target,
        media_key: &key,
    };
    let direct_path = match client.media_reupload().request(&request).await {
        // The phone may include the message secret; the file still opens with its media key.
        Ok(MediaRetryResult::Success {
            direct_path,
            message_secret: _,
        }) => direct_path,
        Ok(_) => return Err(FileGone::NotOnPhone.into()),
        Err(error) => return Err(FileGone::NoAnswer(error.to_string()).into()),
    };
    let mut media = download.media;
    media.direct_path = direct_path;
    let again = media
        .downloadable(download.kind)
        .map_err(|problem| anyhow!(problem))?;
    client.download(&*again, limits).await.map_err(|failure| {
        if fails_validation(&failure) {
            FileGone::Rekeyed.into()
        } else {
            anyhow::Error::from(failure)
        }
    })
}

/// Whether the bytes came but didn't open with the key held, as when the phone re-encrypted them.
fn fails_validation(failure: &ClientDownloadError) -> bool {
    std::iter::successors(
        Some(failure as &(dyn std::error::Error + 'static)),
        |error| error.source(),
    )
    .any(<dyn std::error::Error>::is::<MediaDecryptionError>)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_reference_downloads_as_the_kind_it_came_as() {
        let mut image = wa::message::ImageMessage::default();
        image.direct_path = Some("/v/t62/abc".to_owned());
        image.media_key = Some(vec![7; 32]);
        image.file_sha256 = Some(vec![1; 32]);
        image.file_enc_sha256 = Some(vec![2; 32]);
        image.file_length = Some(1234);
        image.mimetype = Some("image/jpeg".to_owned());
        let mut message = wa::Message::default();
        message.image_message = image.into();

        let reference = MediaRef::of(&message).unwrap();
        assert_eq!(reference.key(), Some([7; 32]));
        let stored: MediaRef =
            serde_json::from_value(serde_json::to_value(&reference).unwrap()).unwrap();
        assert_eq!(stored, reference);

        let downloadable = reference.downloadable(Kind::Image).unwrap();
        assert_eq!(downloadable.direct_path(), Some("/v/t62/abc"));
        assert_eq!(downloadable.media_key(), Some(&[7; 32][..]));
        assert_eq!(downloadable.file_length(), Some(1234));
        assert!(matches!(downloadable.app_info(), MediaType::Image));
        assert!(reference.downloadable(Kind::Text).is_err());
    }

    #[test]
    fn a_message_without_a_fetchable_file_has_no_reference() {
        let mut text = wa::Message::default();
        text.conversation = Some("hi".to_owned());
        assert_eq!(MediaRef::of(&text), None);
        let mut image = wa::message::ImageMessage::default();
        image.media_key = Some(vec![7; 32]);
        let mut message = wa::Message::default();
        message.image_message = image.into();
        // No path to fetch it from
        assert_eq!(MediaRef::of(&message), None);
    }

    #[test]
    fn media_too_large_to_show_goes_as_a_file() {
        let megabytes = |n: u64| n * 1_000_000;
        assert_eq!(FileKind::sized("video/mp4", megabytes(64)), FileKind::Video);
        assert_eq!(
            FileKind::sized("video/mp4", megabytes(65)),
            FileKind::Document
        );
        assert_eq!(FileKind::sized("image/png", megabytes(16)), FileKind::Image);
        assert_eq!(
            FileKind::sized("audio/mpeg", megabytes(17)),
            FileKind::Document
        );
        assert_eq!(FileKind::sized("application/pdf", 1), FileKind::Document);
    }

    #[test]
    fn a_files_type_decides_how_it_goes_out() {
        assert_eq!(FileKind::of("image/png"), FileKind::Image);
        assert_eq!(FileKind::of("image/webp"), FileKind::Document);
        assert_eq!(FileKind::of("video/mp4"), FileKind::Video);
        assert_eq!(FileKind::of("audio/ogg"), FileKind::Audio);
        assert_eq!(FileKind::of("application/pdf"), FileKind::Document);
    }

    #[test]
    fn a_copy_that_doesnt_open_is_told_apart_from_an_unreachable_host() {
        use whatsapp_rust::{download::DownloadCause, wacore::error::BoxedErrorSource};

        let rekeyed = ClientDownloadError::HostsUnreachable(BoxedErrorSource::new(
            DownloadCause::Decryption(MediaDecryptionError::InvalidMac),
        ));
        assert!(fails_validation(&rekeyed));
        let offline = ClientDownloadError::HostsUnreachable(BoxedErrorSource::new(
            DownloadCause::Io(std::io::Error::other("connection reset")),
        ));
        assert!(!fails_validation(&offline));
    }
}
