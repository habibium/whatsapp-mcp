//! The holder serves MCP. A later process copies bytes to the holder's socket.

use std::sync::Arc;

use tokio::sync::watch;
use whatsapp_rust::prelude::Client;

use crate::{
    capture::Inbox,
    client::{self, Handle, LinkState},
    config::Config,
    lockfile::{self, InstanceLock},
    mcp::{self, McpServer},
    paths::Paths,
    service,
    sessions::Sessions,
    socket,
    store::Store,
};

enum Mode {
    /// Serve this process's stdin, and exit once it closes and no relay is open.
    Stdio,
    /// No stdio session. Run until the process is stopped.
    Serve,
}

/// The stdio MCP server AI apps launch. A second process relays to the one that got here first.
pub async fn stdio(paths: Paths, config: Config, overridden: bool) -> anyhow::Result<i32> {
    if let Some(lock) = lockfile::try_acquire(&paths.lock())? {
        hold(paths, config, lock, Mode::Stdio).await
    } else {
        if overridden {
            eprintln!(
                "whatsapp-mcp is already running, so --send, --allow-send and --allow-destructive do not apply. The running process's settings do."
            );
        }
        tracing::info!("relaying stdio to the running instance");
        socket::relay(&paths).await?;
        Ok(0)
    }
}

/// Runs until stopped, and prints how to keep that going on this platform.
pub async fn serve(paths: Paths, config: Config) -> anyhow::Result<i32> {
    let Some(lock) = lockfile::try_acquire(&paths.lock())? else {
        eprintln!("{}", crate::BUSY);
        return Ok(1);
    };
    println!("{}", service::instructions());
    hold(paths, config, lock, Mode::Serve).await
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "the server stays alive for the stdio session and the local socket"
)]
async fn hold(paths: Paths, config: Config, lock: InstanceLock, mode: Mode) -> anyhow::Result<i32> {
    // The lock stays held until the client has stopped and this function returns.
    let _lock = lock;
    tracing::info!("holding the WhatsApp connection");
    let database = crate::db::open(&paths).await?;
    let registration = crate::db::registration(&database).await?;
    let history = config.history_days.request();
    let inbox = Inbox::start(&database, history, registration.number.as_deref());
    let store = Store::new(&database);
    let (status_tx, status_rx) = watch::channel(LinkState::NotLinked);
    let status_for_send = status_rx.clone();
    let (client_tx, client_rx) = watch::channel(None::<Arc<Client>>);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let acks = whatsapp_core::send::Acks::default();
    let session = client::Session::start(
        database,
        paths.clone(),
        history,
        status_tx,
        inbox.clone(),
        client_tx,
        acks.clone(),
    )
    .await?;
    let sessions = Sessions::new();
    let server = McpServer::new(
        Handle::new(status_rx),
        Arc::new(config),
        paths.root().to_path_buf(),
        store,
        client_rx.clone(),
        mcp::Sending {
            inbox,
            sender: Arc::new(crate::wa::Live::new(client_rx, status_for_send, acks)),
            lock: Arc::new(tokio::sync::Mutex::new(())),
            gap: crate::gate::Gap::Random,
            config_path: paths.config(),
        },
    )?;
    let listener = socket::listen(&paths, server.clone(), Arc::clone(&sessions), shutdown_rx)?;
    match mode {
        Mode::Stdio => {
            if let Err(error) = mcp::serve_stdio(server).await {
                tracing::info!("stdio session ended: {error:#}");
            }
            sessions.mark_stdio_done();
            sessions.wait_until_quiet().await;
        }
        Mode::Serve => {
            wait_for_stop().await;
            sessions.begin_close();
        }
    }
    let _ = shutdown_tx.send(true);
    let _ = listener.await;
    session.shutdown().await;
    Ok(0)
}

async fn wait_for_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::warn!("couldn't listen for SIGTERM: {error}");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
