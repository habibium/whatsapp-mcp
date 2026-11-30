//! How to run `serve` in the background on this platform. Nothing here is installed.

/// Text for the current platform, naming this executable.
#[must_use]
pub fn instructions() -> String {
    let exe = std::env::current_exe().map_or_else(
        |_| "whatsapp-mcp".to_owned(),
        |path| path.display().to_string(),
    );
    platform(&exe)
}

#[cfg(target_os = "linux")]
fn platform(exe: &str) -> String {
    format!(
        "\
whatsapp-mcp serve is running. To start it in the background, save this as \
~/.config/systemd/user/whatsapp-mcp.service:

[Unit]
Description=whatsapp-mcp

[Service]
ExecStart={exe} serve
Restart=on-failure

[Install]
WantedBy=default.target

Then run:
systemctl --user daemon-reload
systemctl --user enable --now whatsapp-mcp.service
"
    )
}

#[cfg(target_os = "macos")]
fn platform(exe: &str) -> String {
    let exe = exe
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "\
whatsapp-mcp serve is running. To start it at login, save this as \
~/Library/LaunchAgents/whatsapp-mcp.plist:

<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
  <key>Label</key>
  <string>whatsapp-mcp</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>serve</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
</dict>
</plist>

Then run:
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/whatsapp-mcp.plist
"
    )
}

#[cfg(windows)]
fn platform(exe: &str) -> String {
    format!(
        "\
whatsapp-mcp serve is running. To start it at logon, run:

schtasks /Create /TN whatsapp-mcp /SC ONLOGON /TR \"\\\"{exe}\\\" serve\"
"
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform(exe: &str) -> String {
    format!("Run `{exe} serve` under this platform's service manager, and leave it running.")
}
