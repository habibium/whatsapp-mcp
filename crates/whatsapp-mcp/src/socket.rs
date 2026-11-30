//! The local socket a relay's stdio is copied onto.
//!
//! Linux and macOS use a Unix socket in the data directory. Windows uses a named pipe whose name
//! is a hash of that directory: a pipe name can't hold a path. A named pipe disappears when the
//! holder exits, so a crash leaves nothing to clean up. A Unix socket file does not.

use std::{path::Path, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    task::JoinHandle,
};

use crate::{
    mcp::McpServer,
    paths::{self, Paths},
    sessions::{RelayGuard, Sessions},
};

const CONNECT_FOR: Duration = Duration::from_secs(2);

/// Binds the socket and accepts until `shutdown` is set. The bind has finished when this returns.
pub fn listen(
    paths: &Paths,
    server: McpServer,
    sessions: std::sync::Arc<Sessions>,
    shutdown: watch::Receiver<bool>,
) -> anyhow::Result<JoinHandle<()>> {
    #[cfg(unix)]
    {
        let path = paths.socket();
        let listener = bind_unix(&path)?;
        Ok(tokio::spawn(async move {
            accept_unix(listener, path, server, sessions, shutdown).await;
        }))
    }
    #[cfg(windows)]
    {
        let pipe = bind_pipe(paths.root())?;
        Ok(tokio::spawn(async move {
            accept_pipe(pipe, server, sessions, shutdown).await;
        }))
    }
}

/// Copies this process's stdin to the holder's socket and the socket to stdout.
///
/// Bytes only. A confirmation the server asks for passes through unchanged.
pub async fn relay(paths: &Paths) -> anyhow::Result<()> {
    #[cfg(unix)]
    let stream = connect_unix(&paths.socket())
        .await
        .map_err(|error| anyhow::anyhow!("couldn't reach the running whatsapp-mcp: {error}"))?;
    #[cfg(windows)]
    let stream = connect_pipe(&pipe_name(paths.root()))
        .await
        .map_err(|error| anyhow::anyhow!("couldn't reach the running whatsapp-mcp: {error}"))?;
    copy_stdio(stream).await?;
    Ok(())
}

async fn copy_stdio<S>(stream: S) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut read, mut write) = tokio::io::split(stream);
    let mut stdout = tokio::io::stdout();
    let mut stdin = tokio::io::stdin();
    let to_stdout = tokio::io::copy(&mut read, &mut stdout);
    let from_stdin = tokio::io::copy(&mut stdin, &mut write);
    tokio::pin!(to_stdout);
    tokio::pin!(from_stdin);
    tokio::select! {
        result = &mut to_stdout => {
            // A pending read on Tokio's stdin cannot be cancelled. Exit so a closed socket
            // doesn't leave this relay waiting on the AI app's stdin.
            std::process::exit(i32::from(result.is_err()));
        }
        result = &mut from_stdin => result.map(|_| ()),
    }
}

async fn serve_session<S>(server: McpServer, stream: S, _guard: RelayGuard)
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (read, write) = tokio::io::split(stream);
    match server.serve((read, write)).await {
        Ok(running) => {
            let _ = running.waiting().await;
        }
        Err(error) => tracing::debug!("mcp session ended before initialize: {error}"),
    }
}

fn admit_or_stop(sessions: &std::sync::Arc<Sessions>) -> Option<RelayGuard> {
    sessions.admit()
}

#[cfg(unix)]
fn bind_unix(path: &Path) -> anyhow::Result<tokio::net::UnixListener> {
    socket_path_ok(path)?;
    // The lock is held, so no live process is listening. A leftover file is from a crash.
    match std::fs::remove_file(path) {
        Ok(()) => tracing::info!("removed a stale socket"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    paths::owner_only(path)?;
    Ok(listener)
}

#[cfg(unix)]
fn socket_path_ok(path: &Path) -> anyhow::Result<()> {
    // `sun_path` is 108 bytes on Linux and 104 on macOS, including the trailing NUL.
    let limit = if cfg!(target_os = "macos") { 103 } else { 107 };
    let len = path.as_os_str().len();
    if len >= limit {
        anyhow::bail!(
            "the data directory path is too long for a Unix socket ({len} bytes; keep it under {limit})"
        );
    }
    Ok(())
}

#[cfg(unix)]
async fn accept_unix(
    listener: tokio::net::UnixListener,
    path: std::path::PathBuf,
    server: McpServer,
    sessions: std::sync::Arc<Sessions>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { break };
                let Some(guard) = admit_or_stop(&sessions) else { break };
                let server = server.clone();
                tasks.spawn(async move {
                    serve_session(server, stream, guard).await;
                });
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    // A clean exit removes the file. A crash leaves it, and the next start deletes that leftover.
    if let Err(error) = std::fs::remove_file(&path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("couldn't remove the socket: {error}");
    }
}

#[cfg(unix)]
async fn connect_unix(path: &Path) -> std::io::Result<tokio::net::UnixStream> {
    let deadline = tokio::time::Instant::now() + CONNECT_FOR;
    loop {
        match tokio::net::UnixStream::connect(path).await {
            Ok(stream) => return Ok(stream),
            Err(error) if unix_retryable(&error) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
fn unix_retryable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(windows)]
struct Pipe {
    name: String,
    server: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(windows)]
fn bind_pipe(root: &Path) -> anyhow::Result<Pipe> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let name = pipe_name(root);
    // The first instance only. Later instances are created after each client connects.
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&name)?;
    Ok(Pipe { name, server })
}

#[cfg(windows)]
async fn accept_pipe(
    mut pipe: Pipe,
    server: McpServer,
    sessions: std::sync::Arc<Sessions>,
    mut shutdown: watch::Receiver<bool>,
) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            connected = pipe.server.connect() => {
                if connected.is_err() {
                    break;
                }
                let stream = pipe.server;
                pipe.server = match ServerOptions::new().create(&pipe.name) {
                    Ok(next) => next,
                    Err(error) => {
                        tracing::error!("couldn't create the next named pipe instance: {error}");
                        break;
                    }
                };
                let Some(guard) = admit_or_stop(&sessions) else { break };
                let server = server.clone();
                tasks.spawn(async move {
                    serve_session(server, stream, guard).await;
                });
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

#[cfg(windows)]
async fn connect_pipe(
    name: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    // `ERROR_PIPE_BUSY`: every instance is taken, and the holder is about to create another.
    const PIPE_BUSY: i32 = 231;
    let deadline = tokio::time::Instant::now() + CONNECT_FOR;
    loop {
        match ClientOptions::new().open(name) {
            Ok(client) => return Ok(client),
            Err(error)
                if (error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(PIPE_BUSY))
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Pipe names can't contain a path. The name is this directory's hash, so two data directories
/// don't share a pipe.
#[cfg(windows)]
fn pipe_name(root: &Path) -> String {
    let hash = fnv64(root.as_os_str().as_encoded_bytes());
    format!(r"\\.\pipe\whatsapp-mcp-{hash:016x}")
}

#[cfg(windows)]
fn fnv64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// `serve_session` needs the trait in scope. Re-exported use keeps the call generic.
use rmcp::ServiceExt as _;
