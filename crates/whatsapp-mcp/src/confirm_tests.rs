//! Elicitation over an in-memory MCP session, with WhatsApp replaced.

use std::{path::PathBuf, sync::Arc, time::Duration};

use rmcp::{
    ClientHandler, ServiceExt as _,
    model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ElicitRequestParams,
        ElicitResult, ElicitationAction, Implementation, InitializeRequestParams, JsonObject,
        ProtocolVersion,
    },
    service::{RequestContext, RoleClient},
};
use tokio::sync::{Mutex, watch};

use crate::{
    capture::Inbox,
    client::{Handle, LinkState},
    config::Config,
    db,
    gate::Gap,
    mcp::{McpServer, Sending},
    paths::Paths,
    store::Store,
    wa::Recorder,
};

const NUMBER: &str = "8801700000001";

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
        client_info(true)
    }
}

struct Silent;

impl ClientHandler for Silent {
    fn get_info(&self) -> InitializeRequestParams {
        client_info(false)
    }
}

fn client_info(elicit: bool) -> InitializeRequestParams {
    let capabilities = if elicit {
        ClientCapabilities::builder().enable_elicitation().build()
    } else {
        ClientCapabilities::builder().build()
    };
    InitializeRequestParams::new(capabilities, Implementation::new("test", "0"))
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
}

struct Temp {
    root: PathBuf,
}

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "whatsapp-mcp-confirm-{}-{}",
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
        Arc::new(Config::default()),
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
    );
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
