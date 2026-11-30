//! How a client is asked to confirm, and the signed state a retry must echo.
//!
//! `requestState` comes back from the client, so it is signed under a key that
//! never leaves this machine. The signature covers the tool name and a hash of
//! the arguments, and the server spends each id once.

use std::{
    io::{self, Write as _},
    path::Path,
    time::Duration,
};

use rmcp::model::{
    ClientCapabilities, JsonObject, ProtocolVersion, RequestStateCodec, RequestStateError,
    SealOptions,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::task_local;

use crate::paths;

/// How long a confirmation can be retried.
pub const TTL: Duration = Duration::from_mins(5);

/// The same window, in milliseconds, for the database row.
pub const TTL_MS: i64 = 5 * 60 * 1000;

/// The key of the one elicitation inside an input request.
pub const REQUEST_KEY: &str = "confirm";

const KEY_FILE: &str = "request-state.key";

task_local! {
    pub static ROUND: Round;
}

/// The tool call this confirmation belongs to.
#[derive(Clone)]
pub struct Round {
    /// The tool name.
    pub tool: String,
    /// Arguments as the client sent them.
    pub arguments: JsonObject,
    /// Responses from the previous round, when this is a retry.
    pub responses: Option<rmcp::model::InputResponses>,
    /// The echoed state, when this is a retry.
    pub state: Option<String>,
    /// How this client can be asked.
    pub channel: Channel,
}

/// Which dialog this client can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    /// A server-to-client elicitation, on a protocol before 2026-07-28.
    Elicitation,
    /// An input request inside the tool result, on 2026-07-28 or later.
    Mrtr,
    /// No form elicitation. Sending that needs a confirmation is refused.
    CantAsk,
}

impl Channel {
    /// What `get_status` reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Elicitation => "elicitation",
            Self::Mrtr => "mrtr",
            Self::CantAsk => "can't ask",
        }
    }

    /// Whether a confirmation dialog can be shown.
    #[must_use]
    pub const fn can_ask(self) -> bool {
        !matches!(self, Self::CantAsk)
    }
}

/// 2026-07-28 or later with form elicitation uses MRTR. An older protocol with
/// elicitation keeps the server-to-client request. Anything else cannot ask.
#[must_use]
pub fn channel(
    version: Option<&ProtocolVersion>,
    capabilities: Option<&ClientCapabilities>,
) -> Channel {
    let form = capabilities.is_some_and(form_elicitation);
    let modern =
        version.is_some_and(|version| version.as_str() >= ProtocolVersion::V_2026_07_28.as_str());
    match (modern, form) {
        (true, true) => Channel::Mrtr,
        (false, true) => Channel::Elicitation,
        (_, false) => Channel::CantAsk,
    }
}

/// The install's signing key. One file, created on first use.
#[derive(Clone)]
pub struct Sealer {
    codec: RequestStateCodec,
}

/// What a verified state carries. The binding lives in the signature, not here.
#[derive(Serialize, Deserialize)]
struct Ticket {
    id: String,
}

impl Sealer {
    /// Loads the key, or writes a new one with owner-only permissions.
    pub fn load(directory: &Path) -> io::Result<Self> {
        let path = directory.join(KEY_FILE);
        if let Some(codec) = read_key(&path)? {
            let _ = paths::owner_only(&path);
            return Ok(Self { codec });
        }
        // A missing or unusable key cannot verify a state, so replace it.
        let mut bytes = vec![0u8; RequestStateCodec::MIN_KEY_LENGTH];
        getrandom::getrandom(&mut bytes)?;
        write_key(&path, &bytes)?;
        let codec = RequestStateCodec::try_new(bytes).map_err(io::Error::other)?;
        Ok(Self { codec })
    }

    /// Seals a fresh one-time id for this tool call.
    pub fn issue(&self, tool: &str, arguments: &JsonObject) -> io::Result<String> {
        let mut bytes = [0u8; 16];
        getrandom::getrandom(&mut bytes)?;
        let ticket = Ticket { id: hex(&bytes) };
        let data = binding(tool, arguments).map_err(io::Error::other)?;
        self.codec
            .seal_json_with(&ticket, &SealOptions::new().associated_data(&data).ttl(TTL))
            .map_err(io::Error::other)
    }

    /// Checks the signature, the expiry, and that the tool call is the same one.
    pub fn open(
        &self,
        sealed: &str,
        tool: &str,
        arguments: &JsonObject,
    ) -> Result<String, RequestStateError> {
        let data = binding(tool, arguments).map_err(|_| RequestStateError::MalformedFormat)?;
        Ok(self.codec.open_json_with::<Ticket>(sealed, &data)?.id)
    }
}

/// The path of the key file, for tests that seal a state the server should reject.
#[cfg(test)]
pub fn key_path(directory: &Path) -> std::path::PathBuf {
    directory.join(KEY_FILE)
}

const fn form_elicitation(capabilities: &ClientCapabilities) -> bool {
    let Some(elicitation) = &capabilities.elicitation else {
        return false;
    };
    // An elicitation block that names neither mode is the older form capability.
    match (&elicitation.form, &elicitation.url) {
        (None, Some(_)) => false,
        (None, None) | (Some(_), _) => true,
    }
}

/// Tool name, then the hash. The bytes are associated data: they are not stored
/// in the token, and a different call fails the signature.
pub fn binding(tool: &str, arguments: &JsonObject) -> Result<Vec<u8>, serde_json::Error> {
    let canonical = serde_json::to_vec(&normalize(&Value::Object(arguments.clone())))?;
    let digest = Sha256::digest(canonical);
    let mut data = Vec::with_capacity(tool.len() + 1 + digest.len());
    data.extend_from_slice(tool.as_bytes());
    data.push(0);
    data.extend_from_slice(&digest);
    Ok(data)
}

fn normalize(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = JsonObject::new();
            for key in keys {
                sorted.insert(key.clone(), normalize(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize).collect()),
        other => other.clone(),
    }
}

fn read_key(path: &Path) -> io::Result<Option<RequestStateCodec>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(RequestStateCodec::try_new(bytes).ok()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_key(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_file_name(format!("{KEY_FILE}.tmp"));
    {
        let mut file = open_owner_only(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    paths::owner_only(&tmp)?;
    std::fs::rename(&tmp, path)?;
    paths::owner_only(path)?;
    Ok(())
}

fn open_owner_only(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use rmcp::model::{ElicitationCapability, FormElicitationCapability, UrlElicitationCapability};

    use super::*;

    fn caps(elicitation: Option<ElicitationCapability>) -> ClientCapabilities {
        let mut capabilities = ClientCapabilities::default();
        capabilities.elicitation = elicitation;
        capabilities
    }

    #[test]
    fn the_channel_follows_the_protocol_and_form_support() {
        let old = ProtocolVersion::V_2025_11_25;
        let modern = ProtocolVersion::V_2026_07_28;
        let form = Some(ElicitationCapability::default());
        let explicit =
            Some(ElicitationCapability::new().with_form(FormElicitationCapability::new()));
        let url_only = Some(ElicitationCapability::new().with_url(UrlElicitationCapability::new()));
        assert_eq!(
            channel(Some(&modern), Some(&caps(form.clone()))),
            Channel::Mrtr
        );
        assert_eq!(channel(Some(&modern), Some(&caps(explicit))), Channel::Mrtr);
        assert_eq!(channel(Some(&old), Some(&caps(form))), Channel::Elicitation);
        assert_eq!(
            channel(Some(&modern), Some(&caps(url_only))),
            Channel::CantAsk
        );
        assert_eq!(channel(Some(&modern), Some(&caps(None))), Channel::CantAsk);
        assert_eq!(channel(None, None), Channel::CantAsk);
        assert_eq!(Channel::Mrtr.as_str(), "mrtr");
        assert_eq!(Channel::Elicitation.as_str(), "elicitation");
        assert_eq!(Channel::CantAsk.as_str(), "can't ask");
    }

    #[test]
    fn the_binding_ignores_key_order_and_changes_with_the_call() {
        let mut first = JsonObject::new();
        first.insert("message".to_owned(), serde_json::json!("See you at 5"));
        first.insert("recipient".to_owned(), serde_json::json!("8801700000001"));
        let mut second = JsonObject::new();
        second.insert("recipient".to_owned(), serde_json::json!("8801700000001"));
        second.insert("message".to_owned(), serde_json::json!("See you at 5"));
        let same = binding("send_message", &first).unwrap();
        assert_eq!(same, binding("send_message", &second).unwrap());
        second.insert("message".to_owned(), serde_json::json!("a different text"));
        assert_ne!(same, binding("send_message", &second).unwrap());
        assert_ne!(same, binding("send_file", &first).unwrap());
    }

    #[test]
    fn the_key_is_owner_only_and_an_expired_or_rebound_state_does_not_open() {
        let root = std::env::temp_dir().join(format!(
            "whatsapp-mcp-seal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let sealer = Sealer::load(&root).unwrap();
        let again = Sealer::load(&root).unwrap();
        let arguments = JsonObject::new();
        let state = sealer.issue("send_message", &arguments).unwrap();
        let id = sealer.open(&state, "send_message", &arguments).unwrap();
        assert_eq!(again.open(&state, "send_message", &arguments).unwrap(), id);
        assert!(matches!(
            sealer.open(&state, "send_file", &arguments),
            Err(RequestStateError::IntegrityCheckFailed)
        ));
        assert!(matches!(
            sealer.open("forged", "send_message", &arguments),
            Err(RequestStateError::MalformedFormat | RequestStateError::IntegrityCheckFailed)
        ));

        let data = binding("send_message", &arguments).unwrap();
        let codec = RequestStateCodec::try_new(std::fs::read(key_path(&root)).unwrap()).unwrap();
        let expired = codec
            .seal_json_with(
                &super::Ticket {
                    id: "gone".to_owned(),
                },
                &SealOptions::new()
                    .associated_data(&data)
                    .ttl(Duration::from_millis(1)),
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(matches!(
            sealer.open(&expired, "send_message", &arguments),
            Err(RequestStateError::Expired)
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(key_path(&root))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
