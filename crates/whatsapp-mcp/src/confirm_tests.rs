//! Elicitation over an in-memory MCP session, with WhatsApp replaced.

use std::{path::PathBuf, sync::Arc, time::Duration};

use rmcp::{
    ClientHandler, ClientServiceExt as _, ServiceExt as _,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities,
        ElicitRequestParams, ElicitResult, ElicitationAction, Implementation,
        InitializeRequestParams, InputRequest, InputResponses, JsonObject, ProtocolVersion,
    },
    service::{ClientLifecycleMode, RequestContext, RoleClient, RunningService},
};
use tokio::sync::{Mutex, watch};

use crate::{
    capture::Inbox,
    client::{Handle, LinkState},
    config::{Config, SendMode},
    db,
    gate::Gap,
    mcp::{McpServer, Sending},
    paths::Paths,
    store::Store,
    wa::Recorder,
};

const NUMBER: &str = "8801700000001";
const GROUP: &str = "120363000000000000@g.us";

struct Asking {
    action: ElicitationAction,
    seen: Arc<Mutex<String>>,
}

impl ClientHandler for Asking {
    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, rmcp::model::ErrorData> {
        if let ElicitRequestParams::FormElicitationParams { message, .. } = request {
            *self.seen.lock().await = message;
        }
        Ok(ElicitResult::new(self.action.clone()))
    }

    fn get_info(&self) -> InitializeRequestParams {
        client_info(true, ProtocolVersion::V_2025_11_25)
    }
}

struct Silent;

impl ClientHandler for Silent {
    fn get_info(&self) -> InitializeRequestParams {
        client_info(false, ProtocolVersion::V_2025_11_25)
    }
}

struct Modern;

impl ClientHandler for Modern {
    fn get_info(&self) -> InitializeRequestParams {
        client_info(true, ProtocolVersion::V_2026_07_28)
    }
}

struct ModernSilent;

impl ClientHandler for ModernSilent {
    fn get_info(&self) -> InitializeRequestParams {
        client_info(false, ProtocolVersion::V_2026_07_28)
    }
}

fn client_info(elicit: bool, version: ProtocolVersion) -> InitializeRequestParams {
    let capabilities = if elicit {
        ClientCapabilities::builder().enable_elicitation().build()
    } else {
        ClientCapabilities::builder().build()
    };
    InitializeRequestParams::new(capabilities, Implementation::new("test", "0"))
        .with_protocol_version(version)
}

struct Temp {
    root: PathBuf,
}

impl Temp {
    fn new() -> Self {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "whatsapp-mcp-confirm-{}-{}-{n}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Self { root }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn linked(recorder: Arc<Recorder>) -> (McpServer, Temp) {
    linked_with(recorder, Config::default()).await
}

async fn linked_with(recorder: Arc<Recorder>, config: Config) -> (McpServer, Temp) {
    let temp = Temp::new();
    let mut paths = Paths::resolve(Some(temp.root.clone()), None).unwrap();
    paths.prepare().unwrap();
    let database = db::open(&paths).await.unwrap();
    let (_status_tx, status_rx) = watch::channel(LinkState::Connected {
        number: Some(NUMBER.to_owned()),
    });
    let (_client_tx, client_rx) = watch::channel(None);
    let inbox = Inbox::start(
        &database,
        whatsapp_core::device::HistoryRequest::Days(365),
        Some(NUMBER),
    );
    let server = McpServer::new(
        Handle::new(status_rx),
        Arc::new(config),
        paths.root().to_path_buf(),
        Store::new(&database),
        client_rx,
        Sending {
            inbox,
            sender: recorder,
            lock: Arc::new(Mutex::new(())),
            gap: Gap::Fixed(Duration::ZERO),
            config_path: paths.config(),
        },
    )
    .unwrap();
    (server, temp)
}

fn send_args() -> JsonObject {
    let mut arguments = JsonObject::new();
    arguments.insert("recipient".to_owned(), serde_json::json!(NUMBER));
    arguments.insert("message".to_owned(), serde_json::json!("See you at 5"));
    arguments
}

async fn exchange<C: ClientHandler>(client: C, recorder: Arc<Recorder>) -> CallToolResult {
    let (server, _temp) = linked(recorder).await;
    let (server_read, client_write) = tokio::io::duplex(64 * 1024);
    let (client_read, server_write) = tokio::io::duplex(64 * 1024);
    let (running, client) = tokio::try_join!(
        async move {
            server
                .serve((server_read, server_write))
                .await
                .map_err(|error| error.to_string())
        },
        async move {
            client
                .serve((client_read, client_write))
                .await
                .map_err(|error| error.to_string())
        },
    )
    .unwrap();
    let result = client
        .call_tool(CallToolRequestParams::new("send_message").with_arguments(send_args()))
        .await
        .unwrap();
    drop(running);
    result
}

#[tokio::test]
async fn instructions_name_both_ways_of_asking() {
    let (server, _temp) = linked(Arc::new(Recorder::new())).await;
    let text = rmcp::ServerHandler::get_info(&server)
        .instructions
        .unwrap_or_default();
    assert!(text.contains("2026-07-28"), "{text}");
    assert!(text.contains("elicitation"), "{text}");
}

#[tokio::test]
async fn an_accepted_confirmation_sends_and_a_declined_one_does_not() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let seen = Arc::new(Mutex::new(String::new()));
        let recorder = Arc::new(Recorder::new());
        let result = exchange(
            Asking {
                action: ElicitationAction::Accept,
                seen: Arc::clone(&seen),
            },
            Arc::clone(&recorder),
        )
        .await;
        let prompt = seen.lock().await.clone();
        assert!(prompt.contains("Send this message to"), "{prompt}");
        assert!(prompt.contains("See you at 5"), "{prompt}");
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let body = result.structured_content.expect("a structured result");
        assert_eq!(body["status"], "sent");
        assert_eq!(body["message_id"], "M1");
        assert_eq!(recorder.calls(), 1);

        let seen = Arc::new(Mutex::new(String::new()));
        let recorder = Arc::new(Recorder::new());
        let result = exchange(
            Asking {
                action: ElicitationAction::Decline,
                seen: Arc::clone(&seen),
            },
            Arc::clone(&recorder),
        )
        .await;
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = serde_json::to_string(&result).unwrap();
        assert!(text.contains("You declined it"), "{text}");
        assert_eq!(recorder.calls(), 0);
    })
    .await;
    done.expect("the confirmation round tripped the timeout");
}

#[tokio::test]
async fn a_client_that_cannot_ask_is_refused() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let recorder = Arc::new(Recorder::new());
        let result = exchange(Silent, Arc::clone(&recorder)).await;
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = serde_json::to_string(&result).unwrap();
        assert!(text.contains("can't ask"), "{text}");
        assert!(text.contains("--allow-send"), "{text}");
        assert_eq!(recorder.calls(), 0);
    })
    .await;
    done.expect("the refusal tripped the timeout");
}

struct Session<C: ClientHandler> {
    client: RunningService<RoleClient, C>,
    // Discover does not finish `serve` until the first tool call, so the server
    // runs in its own task. Dropping the handle stops it.
    server: tokio::task::JoinHandle<Result<(), String>>,
    // The directory has to outlive the server.
    temp: Temp,
}

impl<C: ClientHandler> Session<C> {
    async fn open(
        handler: C,
        lifecycle: ClientLifecycleMode,
        config: Config,
    ) -> (Self, Arc<Recorder>) {
        Self::open_with(handler, lifecycle, config, Arc::new(Recorder::new())).await
    }

    #[allow(
        clippy::significant_drop_tightening,
        reason = "the server session has to live until the client finishes its calls"
    )]
    async fn open_with(
        handler: C,
        lifecycle: ClientLifecycleMode,
        config: Config,
        recorder: Arc<Recorder>,
    ) -> (Self, Arc<Recorder>) {
        let (server, temp) = linked_with(Arc::clone(&recorder), config).await;
        let (server_read, client_write) = tokio::io::duplex(64 * 1024);
        let (client_read, server_write) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let running = server
                .serve((server_read, server_write))
                .await
                .map_err(|error| error.to_string())?;
            let _ = running.waiting().await;
            Ok(())
        });
        let client = handler
            .serve_with_lifecycle((client_read, client_write), lifecycle)
            .await
            .map_err(|error| error.to_string())
            .unwrap();
        (
            Self {
                client,
                server,
                temp,
            },
            recorder,
        )
    }
}

impl<C: ClientHandler> Drop for Session<C> {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn modern() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

fn legacy() -> ClientLifecycleMode {
    ClientLifecycleMode::Initialize
}

fn asked(response: CallToolResponse) -> (String, String, String) {
    let CallToolResponse::InputRequired(required) = response else {
        panic!("expected input_required, got {response:?}");
    };
    let requests = required.input_requests.expect("input requests");
    let (key, request) = requests.into_iter().next().expect("one request");
    let InputRequest::Elicitation(elicit) = request else {
        panic!("expected elicitation");
    };
    let ElicitRequestParams::FormElicitationParams { message, .. } = elicit.params else {
        panic!("expected a form");
    };
    let state = required.request_state.expect("request state");
    (key, message, state)
}

fn retry(key: &str, state: &str, action: &str, arguments: JsonObject) -> CallToolRequestParams {
    retry_tool("send_message", key, state, action, arguments)
}

fn retry_tool(
    tool: &'static str,
    key: &str,
    state: &str,
    action: &str,
    arguments: JsonObject,
) -> CallToolRequestParams {
    let mut responses = InputResponses::new();
    responses.insert(key.to_owned(), serde_json::json!({ "action": action }));
    CallToolRequestParams::new(tool)
        .with_arguments(arguments)
        .with_input_responses(responses)
        .with_request_state(state.to_owned())
}

fn complete(response: CallToolResponse) -> CallToolResult {
    let CallToolResponse::Complete(result) = response else {
        panic!("expected a completed tool call, got {response:?}");
    };
    result
}

fn error_text(result: &CallToolResult) -> String {
    serde_json::to_string(result).unwrap()
}

#[tokio::test]
async fn a_2026_client_confirms_through_mrtr_and_a_replay_is_refused() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let (session, recorder) = Session::open(Modern, modern(), Config::default()).await;
        let first = session
            .client
            .call_tool_once(CallToolRequestParams::new("send_message").with_arguments(send_args()))
            .await
            .unwrap();
        let (key, prompt, state) = asked(first);
        assert!(prompt.contains("Send this message to"), "{prompt}");
        assert!(prompt.contains("See you at 5"), "{prompt}");
        assert_eq!(recorder.calls(), 0);

        let sent = complete(
            session
                .client
                .call_tool_once(retry(&key, &state, "accept", send_args()))
                .await
                .unwrap(),
        );
        assert_ne!(sent.is_error, Some(true), "{sent:?}");
        assert_eq!(sent.structured_content.expect("sent")["status"], "sent");
        assert_eq!(recorder.calls(), 1);

        let replay = complete(
            session
                .client
                .call_tool_once(retry(&key, &state, "accept", send_args()))
                .await
                .unwrap(),
        );
        assert_eq!(replay.is_error, Some(true), "{replay:?}");
        let text = error_text(&replay);
        assert!(text.contains("already used"), "{text}");
        assert_eq!(recorder.calls(), 1);
        drop(session);
    })
    .await;
    done.expect("the MRTR round tripped the timeout");
}

#[tokio::test]
async fn mrtr_decline_and_cancel_send_nothing() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        for action in ["decline", "cancel"] {
            let (session, recorder) = Session::open(Modern, modern(), Config::default()).await;
            let first = session
                .client
                .call_tool_once(
                    CallToolRequestParams::new("send_message").with_arguments(send_args()),
                )
                .await
                .unwrap();
            let (key, _, state) = asked(first);
            let result = complete(
                session
                    .client
                    .call_tool_once(retry(&key, &state, action, send_args()))
                    .await
                    .unwrap(),
            );
            assert_eq!(result.is_error, Some(true), "{result:?}");
            let text = error_text(&result);
            let needle = if action == "decline" {
                "declined"
            } else {
                "cancelled"
            };
            assert!(text.contains(needle), "{text}");
            assert_eq!(recorder.calls(), 0);
            drop(session);
        }
    })
    .await;
    done.expect("decline and cancel tripped the timeout");
}

#[tokio::test]
async fn mrtr_refuses_a_state_for_different_arguments() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let (session, recorder) = Session::open(Modern, modern(), Config::default()).await;
        let first = session
            .client
            .call_tool_once(CallToolRequestParams::new("send_message").with_arguments(send_args()))
            .await
            .unwrap();
        let (key, _, state) = asked(first);
        let mut other = send_args();
        other.insert("message".to_owned(), serde_json::json!("a different text"));
        let result = complete(
            session
                .client
                .call_tool_once(retry(&key, &state, "accept", other))
                .await
                .unwrap(),
        );
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = error_text(&result);
        assert!(text.contains("isn't valid"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(session);
    })
    .await;
    done.expect("the mismatched confirmation tripped the timeout");
}

#[tokio::test]
async fn mrtr_refuses_an_expired_state() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let (session, recorder) = Session::open(Modern, modern(), Config::default()).await;
        let key = std::fs::read(crate::confirm::key_path(&session.temp.root)).unwrap();
        let codec = rmcp::model::RequestStateCodec::try_new(key).unwrap();
        let arguments = send_args();
        let data = crate::confirm::binding("send_message", &arguments).unwrap();
        let sealed = codec
            .seal_json_with(
                &serde_json::json!({ "id": "expired" }),
                &rmcp::model::SealOptions::new()
                    .associated_data(&data)
                    .ttl(Duration::from_millis(1)),
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let result = complete(
            session
                .client
                .call_tool_once(retry("confirm", &sealed, "accept", arguments))
                .await
                .unwrap(),
        );
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = error_text(&result);
        assert!(text.contains("isn't valid"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(session);
    })
    .await;
    done.expect("the expired confirmation tripped the timeout");
}

#[tokio::test]
async fn mrtr_refuses_a_forged_state() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let (session, recorder) = Session::open(Modern, modern(), Config::default()).await;
        let result = complete(
            session
                .client
                .call_tool_once(retry("confirm", "forged", "accept", send_args()))
                .await
                .unwrap(),
        );
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = error_text(&result);
        assert!(text.contains("isn't valid"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(session);
    })
    .await;
    done.expect("the forged confirmation tripped the timeout");
}

#[tokio::test]
async fn a_2026_client_that_cannot_ask_is_refused() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let (session, recorder) = Session::open(ModernSilent, modern(), Config::default()).await;
        let result = complete(
            session
                .client
                .call_tool_once(
                    CallToolRequestParams::new("send_message").with_arguments(send_args()),
                )
                .await
                .unwrap(),
        );
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = error_text(&result);
        assert!(text.contains("can't ask"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(session);
    })
    .await;
    done.expect("the silent 2026 client tripped the timeout");
}

#[tokio::test]
async fn get_status_names_how_this_client_is_asked() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let (modern_session, _) = Session::open(Modern, modern(), Config::default()).await;
        let modern_status = modern_session
            .client
            .call_tool(CallToolRequestParams::new("get_status"))
            .await
            .unwrap();
        assert_eq!(
            modern_status.structured_content.expect("status")["confirmation"],
            "mrtr"
        );
        drop(modern_session);

        let (legacy_session, _) = Session::open(
            Asking {
                action: ElicitationAction::Accept,
                seen: Arc::new(Mutex::new(String::new())),
            },
            legacy(),
            Config::default(),
        )
        .await;
        let legacy_status = legacy_session
            .client
            .call_tool(CallToolRequestParams::new("get_status"))
            .await
            .unwrap();
        assert_eq!(
            legacy_status.structured_content.expect("status")["confirmation"],
            "elicitation"
        );
        drop(legacy_session);

        let (silent, _) = Session::open(Silent, legacy(), Config::default()).await;
        let silent_status = silent
            .client
            .call_tool(CallToolRequestParams::new("get_status"))
            .await
            .unwrap();
        assert_eq!(
            silent_status.structured_content.expect("status")["confirmation"],
            "can't ask"
        );
        drop(silent);
    })
    .await;
    done.expect("get_status tripped the timeout");
}

#[tokio::test]
async fn a_destructive_action_asks_through_mrtr() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let config = Config {
            destructive: true,
            ..Config::default()
        };
        let (session, recorder) = Session::open(Modern, modern(), config).await;
        let mut arguments = JsonObject::new();
        arguments.insert(
            "jid".to_owned(),
            serde_json::json!("120363000000000000@g.us"),
        );
        let response = session
            .client
            .call_tool_once(CallToolRequestParams::new("leave_group").with_arguments(arguments))
            .await
            .unwrap();
        let (_, prompt, _) = asked(response);
        assert!(prompt.contains("Leave"), "{prompt}");
        assert!(prompt.contains("can't be undone"), "{prompt}");
        assert!(prompt.contains("120363000000000000@g.us"), "{prompt}");
        assert!(!prompt.contains("this group"), "{prompt}");
        assert_eq!(recorder.calls(), 1);
        drop(session);
    })
    .await;
    done.expect("the destructive confirmation tripped the timeout");
}

#[tokio::test]
async fn an_unstored_group_uses_the_name_whatsapp_has() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let config = Config {
            destructive: true,
            ..Config::default()
        };
        let recorder = Arc::new(Recorder::named("Weekend"));
        let (session, recorder) =
            Session::open_with(Modern, modern(), config, Arc::clone(&recorder)).await;
        let mut arguments = JsonObject::new();
        arguments.insert("jid".to_owned(), serde_json::json!(GROUP));
        let response = session
            .client
            .call_tool_once(CallToolRequestParams::new("leave_group").with_arguments(arguments))
            .await
            .unwrap();
        let (_, prompt, _) = asked(response);
        assert!(prompt.contains("Leave Weekend?"), "{prompt}");
        assert!(!prompt.contains("this group"), "{prompt}");
        assert!(!prompt.contains(GROUP), "{prompt}");
        assert_eq!(recorder.calls(), 1);
        drop(session);
    })
    .await;
    done.expect("the named group confirmation tripped the timeout");
}

#[tokio::test]
async fn allow_sends_without_asking_a_2026_client() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let config = Config {
            send: SendMode::Allow,
            ..Config::default()
        };
        let (session, recorder) = Session::open(Modern, modern(), config).await;
        let result = complete(
            session
                .client
                .call_tool_once(
                    CallToolRequestParams::new("send_message").with_arguments(send_args()),
                )
                .await
                .unwrap(),
        );
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert_eq!(recorder.calls(), 1);
        drop(session);
    })
    .await;
    done.expect("the allowed send tripped the timeout");
}

#[tokio::test]
async fn update_group_turns_a_png_into_a_jpeg_and_refuses_other_files() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let (session, recorder) = Session::open(Modern, modern(), Config::default()).await;
        let png = session.temp.root.join("group.png");
        let stripe = image::RgbImage::from_fn(8, 4, |x, _| {
            if x < 2 {
                image::Rgb([255, 0, 0])
            } else if x < 6 {
                image::Rgb([0, 180, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        });
        stripe.save(&png).unwrap();
        let mut arguments = JsonObject::new();
        arguments.insert(
            "jid".to_owned(),
            serde_json::json!("120363000000000000@g.us"),
        );
        arguments.insert(
            "picture".to_owned(),
            serde_json::json!(png.to_string_lossy()),
        );
        let first = session
            .client
            .call_tool_once(
                CallToolRequestParams::new("update_group").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, prompt, state) = asked(first);
        assert!(prompt.contains("Update the group"), "{prompt}");
        assert!(!prompt.contains("this group"), "{prompt}");
        assert_eq!(recorder.calls(), 1);
        let result = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "update_group",
                    &key,
                    &state,
                    "accept",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let picture = recorder.picture().expect("the prepared JPEG");
        assert!(picture.starts_with(&[0xFF, 0xD8, 0xFF]), "{picture:?}");
        assert!(
            picture.windows(2).any(|marker| marker == [0xFF, 0xC0]),
            "the picture sent to WhatsApp is a baseline JPEG"
        );
        assert!(
            !picture.windows(2).any(|marker| marker == [0xFF, 0xC2]),
            "the picture sent to WhatsApp is not progressive"
        );
        let decoded = image::load_from_memory(&picture).unwrap();
        assert_eq!(decoded.width(), decoded.height());
        assert!(decoded.width() <= 640);

        let notes = session.temp.root.join("notes.txt");
        std::fs::write(&notes, b"hello").unwrap();
        let mut bad = JsonObject::new();
        bad.insert(
            "jid".to_owned(),
            serde_json::json!("120363000000000000@g.us"),
        );
        bad.insert(
            "picture".to_owned(),
            serde_json::json!(notes.to_string_lossy()),
        );
        let refused = complete(
            session
                .client
                .call_tool_once(CallToolRequestParams::new("update_group").with_arguments(bad))
                .await
                .unwrap(),
        );
        assert_eq!(refused.is_error, Some(true), "{refused:?}");
        let text = error_text(&refused);
        assert!(text.contains("isn't a picture"), "{text}");
        assert_eq!(recorder.calls(), 3);
        drop(session);
    })
    .await;
    done.expect("the group picture confirmation tripped the timeout");
}

fn contact_args(jid: &str) -> JsonObject {
    let mut arguments = JsonObject::new();
    arguments.insert("jid".to_owned(), serde_json::json!(jid));
    arguments
}

/// The server may be writing, so wait for its lock instead of failing at once
fn seed_connection(root: &std::path::Path) -> diesel::sqlite::SqliteConnection {
    use diesel::{Connection as _, RunQueryDsl as _, sql_query, sqlite::SqliteConnection};
    let path = root.join("whatsapp.db");
    let mut connection =
        SqliteConnection::establish(path.to_str().expect("a utf-8 database path")).unwrap();
    sql_query("PRAGMA busy_timeout = 5000")
        .execute(&mut connection)
        .unwrap();
    connection
}

fn seed_ada(root: &std::path::Path) {
    use diesel::{RunQueryDsl as _, sql_query, sql_types::Text};
    let mut connection = seed_connection(root);
    sql_query("INSERT INTO contacts (jid, phone_number, address_book_name) VALUES (?, ?, ?)")
        .bind::<Text, _>(format!("{NUMBER}@s.whatsapp.net"))
        .bind::<Text, _>(NUMBER)
        .bind::<Text, _>("Ada")
        .execute(&mut connection)
        .unwrap();
}

fn seed_weekend(root: &std::path::Path) {
    use diesel::{RunQueryDsl as _, sql_query, sql_types::Text};
    let mut connection = seed_connection(root);
    sql_query("INSERT INTO chats (jid, kind, name) VALUES (?, 'group', ?)")
        .bind::<Text, _>(GROUP)
        .bind::<Text, _>("Weekend")
        .execute(&mut connection)
        .unwrap();
}

fn admin_args() -> JsonObject {
    let mut arguments = JsonObject::new();
    arguments.insert("jid".to_owned(), serde_json::json!(GROUP));
    arguments.insert("participants".to_owned(), serde_json::json!([NUMBER]));
    arguments
}

fn allowed_group(destructive: bool) -> Config {
    Config {
        send: SendMode::Allow,
        destructive,
        allow_send_to: vec![GROUP.to_owned()],
        ..Config::default()
    }
}

fn allowed_destructive() -> Config {
    Config {
        send: SendMode::Allow,
        destructive: true,
        allow_send_to: vec![NUMBER.to_owned()],
        ..Config::default()
    }
}

#[tokio::test]
async fn block_contact_asks_even_when_sending_is_allowed_and_a_replay_is_refused() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let (session, recorder) = Session::open(Modern, modern(), allowed_destructive()).await;
        seed_ada(&session.temp.root);
        let arguments = contact_args(NUMBER);
        let first = session
            .client
            .call_tool_once(
                CallToolRequestParams::new("block_contact").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, prompt, state) = asked(first);
        assert!(prompt.contains("Block"), "{prompt}");
        assert!(prompt.contains(&format!("Ada ({NUMBER})")), "{prompt}");
        assert!(prompt.contains("This blocks them."), "{prompt}");
        assert_eq!(recorder.calls(), 0);
        let blocked = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "block_contact",
                    &key,
                    &state,
                    "accept",
                    arguments.clone(),
                ))
                .await
                .unwrap(),
        );
        assert_ne!(blocked.is_error, Some(true), "{blocked:?}");
        assert_eq!(recorder.calls(), 1);
        let replay = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "block_contact",
                    &key,
                    &state,
                    "accept",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_eq!(replay.is_error, Some(true), "{replay:?}");
        let text = error_text(&replay);
        assert!(text.contains("already used"), "{text}");
        assert_eq!(recorder.calls(), 1);
        drop(session);
    })
    .await;
    done.expect("the block confirmation tripped the timeout");
}

#[tokio::test]
async fn a_declined_block_does_nothing() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let (session, recorder) = Session::open(Modern, modern(), allowed_destructive()).await;
        let arguments = contact_args(NUMBER);
        let first = session
            .client
            .call_tool_once(
                CallToolRequestParams::new("block_contact").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, _, state) = asked(first);
        let result = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "block_contact",
                    &key,
                    &state,
                    "decline",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = error_text(&result);
        assert!(text.contains("declined"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(session);
    })
    .await;
    done.expect("the declined block tripped the timeout");
}

#[tokio::test]
async fn block_is_refused_when_destructive_is_off_or_the_client_cannot_ask() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let allowed = Config {
            send: SendMode::Allow,
            ..Config::default()
        };
        let (session, recorder) = Session::open(Modern, modern(), allowed).await;
        let off = complete(
            session
                .client
                .call_tool_once(
                    CallToolRequestParams::new("block_contact")
                        .with_arguments(contact_args(NUMBER)),
                )
                .await
                .unwrap(),
        );
        assert_eq!(off.is_error, Some(true), "{off:?}");
        let text = error_text(&off);
        assert!(text.contains("turned off"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(session);

        let (silent, recorder) = Session::open(ModernSilent, modern(), allowed_destructive()).await;
        let refused = complete(
            silent
                .client
                .call_tool_once(
                    CallToolRequestParams::new("block_contact")
                        .with_arguments(contact_args(NUMBER)),
                )
                .await
                .unwrap(),
        );
        assert_eq!(refused.is_error, Some(true), "{refused:?}");
        let text = error_text(&refused);
        assert!(text.contains("can't ask"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(silent);
    })
    .await;
    done.expect("the block refusals tripped the timeout");
}

#[tokio::test]
async fn a_forged_block_state_is_refused() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let (session, recorder) = Session::open(Modern, modern(), allowed_destructive()).await;
        let result = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "block_contact",
                    "confirm",
                    "forged",
                    "accept",
                    contact_args(NUMBER),
                ))
                .await
                .unwrap(),
        );
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = error_text(&result);
        assert!(text.contains("isn't valid"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(session);
    })
    .await;
    done.expect("the forged block confirmation tripped the timeout");
}

#[tokio::test]
async fn a_block_counts_toward_the_rate_limit() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let config = Config {
            max_sends_per_minute: 0,
            ..allowed_destructive()
        };
        let (session, recorder) = Session::open(Modern, modern(), config).await;
        let arguments = contact_args(NUMBER);
        let first = session
            .client
            .call_tool_once(
                CallToolRequestParams::new("block_contact").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, _, state) = asked(first);
        let result = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "block_contact",
                    &key,
                    &state,
                    "accept",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = error_text(&result);
        assert!(text.contains("0 a minute"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(session);
    })
    .await;
    done.expect("the rate-limited block tripped the timeout");
}

#[tokio::test]
async fn unblock_contact_asks_even_when_sending_is_allowed() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let config = Config {
            send: SendMode::Allow,
            allow_send_to: vec![NUMBER.to_owned()],
            ..Config::default()
        };
        let (session, recorder) = Session::open(Modern, modern(), config).await;
        seed_ada(&session.temp.root);
        let arguments = contact_args(NUMBER);
        let first = session
            .client
            .call_tool_once(
                CallToolRequestParams::new("unblock_contact").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, prompt, state) = asked(first);
        assert!(prompt.contains("Unblock"), "{prompt}");
        assert!(prompt.contains(&format!("Ada ({NUMBER})")), "{prompt}");
        assert_eq!(recorder.calls(), 0);
        let result = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "unblock_contact",
                    &key,
                    &state,
                    "accept",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert_eq!(recorder.calls(), 1);
        drop(session);

        let (silent, recorder) = Session::open(
            ModernSilent,
            modern(),
            Config {
                send: SendMode::Allow,
                ..Config::default()
            },
        )
        .await;
        let refused = complete(
            silent
                .client
                .call_tool_once(
                    CallToolRequestParams::new("unblock_contact")
                        .with_arguments(contact_args(NUMBER)),
                )
                .await
                .unwrap(),
        );
        assert_eq!(refused.is_error, Some(true), "{refused:?}");
        let text = error_text(&refused);
        assert!(text.contains("can't ask"), "{text}");
        assert!(!text.contains("allow-send"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(silent);
    })
    .await;
    done.expect("the unblock confirmation tripped the timeout");
}

#[tokio::test]
async fn get_blocklist_names_people_without_asking_or_counting() {
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        let config = Config {
            send: SendMode::Off,
            max_sends_per_minute: 0,
            max_sends_per_day: 0,
            ..Config::default()
        };
        let (session, recorder) = Session::open(ModernSilent, modern(), config).await;
        seed_ada(&session.temp.root);
        let result = session
            .client
            .call_tool(CallToolRequestParams::new("get_blocklist"))
            .await
            .unwrap();
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let body = result.structured_content.expect("a block list");
        assert_eq!(body["message"], "People you've blocked.");
        assert_eq!(body["blocked"][0]["name"], "Ada");
        assert_eq!(body["blocked"][0]["number"], NUMBER);
        assert_eq!(
            body["blocked"][0]["jid"],
            format!("{NUMBER}@s.whatsapp.net")
        );
        assert_eq!(recorder.calls(), 1);
        drop(session);
    })
    .await;
    done.expect("get_blocklist tripped the timeout");
}

#[tokio::test]
async fn promote_admins_asks_even_when_sending_is_allowed_and_a_replay_is_refused() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let (session, recorder) = Session::open(Modern, modern(), allowed_group(false)).await;
        seed_ada(&session.temp.root);
        seed_weekend(&session.temp.root);
        let arguments = admin_args();
        let first = session
            .client
            .call_tool_once(
                CallToolRequestParams::new("promote_admins").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, prompt, state) = asked(first);
        assert!(prompt.contains("Promote"), "{prompt}");
        assert!(prompt.contains("Weekend"), "{prompt}");
        assert!(prompt.contains(&format!("Ada ({NUMBER})")), "{prompt}");
        assert_eq!(recorder.calls(), 0);
        let promoted = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "promote_admins",
                    &key,
                    &state,
                    "accept",
                    arguments.clone(),
                ))
                .await
                .unwrap(),
        );
        assert_ne!(promoted.is_error, Some(true), "{promoted:?}");
        assert_eq!(recorder.calls(), 1);
        let replay = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "promote_admins",
                    &key,
                    &state,
                    "accept",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_eq!(replay.is_error, Some(true), "{replay:?}");
        assert!(error_text(&replay).contains("already used"));
        assert_eq!(recorder.calls(), 1);
        drop(session);
    })
    .await;
    done.expect("the promote confirmation tripped the timeout");
}

#[tokio::test]
async fn a_declined_promotion_does_nothing_and_a_silent_client_is_refused() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let (session, recorder) = Session::open(Modern, modern(), allowed_group(false)).await;
        let arguments = admin_args();
        let first = session
            .client
            .call_tool_once(
                CallToolRequestParams::new("promote_admins").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, _, state) = asked(first);
        let declined = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "promote_admins",
                    &key,
                    &state,
                    "decline",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_eq!(declined.is_error, Some(true), "{declined:?}");
        assert!(error_text(&declined).contains("declined"));
        assert_eq!(recorder.calls(), 2);
        drop(session);

        let (silent, recorder) = Session::open(ModernSilent, modern(), allowed_group(false)).await;
        let refused = complete(
            silent
                .client
                .call_tool_once(
                    CallToolRequestParams::new("promote_admins").with_arguments(admin_args()),
                )
                .await
                .unwrap(),
        );
        assert_eq!(refused.is_error, Some(true), "{refused:?}");
        let text = error_text(&refused);
        assert!(text.contains("can't ask"), "{text}");
        assert!(!text.contains("allow-send"), "{text}");
        assert_eq!(recorder.calls(), 0);
        drop(silent);
    })
    .await;
    done.expect("the declined promotion tripped the timeout");
}

#[tokio::test]
async fn a_forged_promotion_is_refused_and_a_promotion_counts_toward_the_rate_limit() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let (session, recorder) = Session::open(Modern, modern(), allowed_group(false)).await;
        let forged = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "promote_admins",
                    "confirm",
                    "forged",
                    "accept",
                    admin_args(),
                ))
                .await
                .unwrap(),
        );
        assert_eq!(forged.is_error, Some(true), "{forged:?}");
        assert!(error_text(&forged).contains("isn't valid"));
        assert_eq!(recorder.calls(), 1);
        drop(session);

        let config = Config {
            max_sends_per_minute: 0,
            ..allowed_group(false)
        };
        let (limited, recorder) = Session::open(Modern, modern(), config).await;
        let arguments = admin_args();
        let first = limited
            .client
            .call_tool_once(
                CallToolRequestParams::new("promote_admins").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, _, state) = asked(first);
        let result = complete(
            limited
                .client
                .call_tool_once(retry_tool(
                    "promote_admins",
                    &key,
                    &state,
                    "accept",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_eq!(result.is_error, Some(true), "{result:?}");
        assert!(error_text(&result).contains("0 a minute"));
        assert_eq!(recorder.calls(), 2);
        drop(limited);
    })
    .await;
    done.expect("the promotion refusals tripped the timeout");
}

#[tokio::test]
async fn demote_admins_asks_when_destructive_is_on_and_is_refused_otherwise() {
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        let (off, recorder) = Session::open(Modern, modern(), allowed_group(false)).await;
        let refused = complete(
            off.client
                .call_tool_once(
                    CallToolRequestParams::new("demote_admins").with_arguments(admin_args()),
                )
                .await
                .unwrap(),
        );
        assert_eq!(refused.is_error, Some(true), "{refused:?}");
        assert!(error_text(&refused).contains("turned off"));
        assert_eq!(recorder.calls(), 0);
        drop(off);

        let (silent, recorder) = Session::open(ModernSilent, modern(), allowed_group(true)).await;
        let cant_ask = complete(
            silent
                .client
                .call_tool_once(
                    CallToolRequestParams::new("demote_admins").with_arguments(admin_args()),
                )
                .await
                .unwrap(),
        );
        assert_eq!(cant_ask.is_error, Some(true), "{cant_ask:?}");
        assert!(error_text(&cant_ask).contains("can't ask"));
        assert_eq!(recorder.calls(), 0);
        drop(silent);

        let (session, recorder) = Session::open(Modern, modern(), allowed_group(true)).await;
        seed_ada(&session.temp.root);
        seed_weekend(&session.temp.root);
        let arguments = admin_args();
        let first = session
            .client
            .call_tool_once(
                CallToolRequestParams::new("demote_admins").with_arguments(arguments.clone()),
            )
            .await
            .unwrap();
        let (key, prompt, state) = asked(first);
        assert!(prompt.contains("Demote"), "{prompt}");
        assert!(prompt.contains("Weekend"), "{prompt}");
        assert!(prompt.contains(&format!("Ada ({NUMBER})")), "{prompt}");
        assert!(prompt.contains("admin role"), "{prompt}");
        assert_eq!(recorder.calls(), 0);
        let demoted = complete(
            session
                .client
                .call_tool_once(retry_tool(
                    "demote_admins",
                    &key,
                    &state,
                    "accept",
                    arguments,
                ))
                .await
                .unwrap(),
        );
        assert_ne!(demoted.is_error, Some(true), "{demoted:?}");
        assert_eq!(recorder.calls(), 1);
        drop(session);
    })
    .await;
    done.expect("the demote confirmation tripped the timeout");
}
