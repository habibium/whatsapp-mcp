//! Two processes, one WhatsApp connection. Neither is linked, so nothing here dials out.

use std::{
    io::{BufRead as _, Write as _},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::Value;

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wa-mcp-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct App {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
    stderr: Arc<Mutex<String>>,
}

impl App {
    fn spawn(home: &Home) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_whatsapp-mcp"))
            .env("WHATSAPP_MCP_HOME", &home.0)
            .env("RUST_LOG", "warn,whatsapp_mcp=info")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if sender.send(line.trim().to_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let collected = Arc::clone(&stderr_buf);
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut std::io::BufReader::new(stderr), &mut text);
            *collected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = text;
        });
        Self {
            child,
            stdin,
            lines,
            stderr: stderr_buf,
        }
    }

    fn send(&mut self, message: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn close_stdin(&mut self) {
        self.stdin.take();
    }

    fn response(&self, id: i64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for id {id}; stderr: {}",
                self.stderr
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            );
            let line = self.lines.recv_timeout(remaining).unwrap_or_else(|_| {
                panic!(
                    "stdout closed waiting for id {id}; stderr: {}",
                    self.stderr
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                )
            });
            let value: Value = serde_json::from_str(&line).unwrap_or_else(|error| {
                panic!("stdout was not JSON ({error}): {line}");
            });
            if value.get("id").and_then(Value::as_i64) == Some(id) {
                return value;
            }
        }
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const fn initialize() -> &'static str {
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"whatsapp-mcp-test","version":"0.0.0"}}}"#
}

const fn initialized() -> &'static str {
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
}

fn get_status(id: i64) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"get_status","arguments":{{}}}}}}"#
    )
}

fn linked(message: &Value) -> bool {
    if let Some(value) = message["result"]["structuredContent"]["linked"].as_bool() {
        return value;
    }
    let text = message["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no status text in {message}"));
    let parsed: Value = serde_json::from_str(text).unwrap_or_else(|_| panic!("{message}"));
    parsed["linked"]
        .as_bool()
        .unwrap_or_else(|| panic!("{message}"))
}

fn handshake(app: &mut App) -> Value {
    app.send(initialize());
    let hello = app.response(1);
    assert_eq!(hello["result"]["serverInfo"]["name"], "whatsapp-mcp");
    app.send(initialized());
    app.send(&get_status(2));
    let status = app.response(2);
    assert!(!linked(&status), "{status}");
    status
}

#[test]
fn config_uses_the_home_override() {
    let home = Home::new("cfg");
    let output = Command::new(env!("CARGO_BIN_EXE_whatsapp-mcp"))
        .env("WHATSAPP_MCP_HOME", &home.0)
        .arg("config")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}\n{stdout}");
    let name = home.0.file_name().unwrap().to_string_lossy();
    assert!(stdout.contains(name.as_ref()), "{stdout}");
    assert!(stdout.contains("config.toml"), "{stdout}");
    assert!(stdout.contains("send: confirm"), "{stdout}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&home.0).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}

/// The socket the binary will bind. A long data directory uses the short private path.
#[cfg(unix)]
fn listen_socket(home: &std::path::Path) -> PathBuf {
    whatsapp_mcp::socket_path(home).unwrap()
}

#[test]
fn one_connection_relays_until_the_second_closes() {
    let home = Home::new("one");
    // A Unix socket file survives a crash. A Windows named pipe does not, so there is nothing to plant.
    #[cfg(unix)]
    let socket = listen_socket(&home.0);
    #[cfg(unix)]
    std::fs::write(&socket, b"stale").unwrap();
    let mut first = App::spawn(&home);
    handshake(&mut first);
    let mut second = App::spawn(&home);
    handshake(&mut second);

    first.close_stdin();
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        first.alive(),
        "the holder exited while a relay was still open"
    );
    second.send(&get_status(3));
    let status = second.response(3);
    assert!(!linked(&status), "{status}");

    second.close_stdin();
    wait_until_dead(&mut first);
    wait_until_dead(&mut second);
    #[cfg(unix)]
    assert!(!socket.exists(), "a clean exit left the socket file behind");
}

#[test]
fn a_holder_exits_when_its_stdin_closes() {
    let home = Home::new("exit");
    #[cfg(unix)]
    let socket = listen_socket(&home.0);
    let mut holder = App::spawn(&home);
    handshake(&mut holder);
    let started = Instant::now();
    holder.close_stdin();
    wait_until_dead_within(&mut holder, Duration::from_secs(2));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "exited after {:?}",
        started.elapsed()
    );
    #[cfg(unix)]
    assert!(!socket.exists(), "a clean exit left the socket file behind");
}

fn wait_until_dead(app: &mut App) {
    wait_until_dead_within(app, Duration::from_secs(10));
}

fn wait_until_dead_within(app: &mut App, limit: Duration) {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !app.alive() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "process stayed up after its stdin closed; stderr: {}",
        app.stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    );
}
