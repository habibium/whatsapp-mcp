//! `config.toml` in the data directory. A missing file is the defaults.

use std::path::Path;

use schemars::JsonSchema;
use serde::Serialize;
use whatsapp_core::device::HistoryRequest;

/// The most sends allowed in a minute. Higher config values are capped, not rejected.
const MINUTE_CAP: u32 = 60;
/// The core will not ask a phone for more days than this.
const HISTORY_DAYS_MAX: u32 = 3650;

/// Whether a send goes out, waits for the user, or is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SendMode {
    /// Ask the user before each send.
    Confirm,
    /// Send without asking.
    Allow,
    /// Refuse every send.
    Off,
}

impl SendMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Allow => "allow",
            Self::Off => "off",
        }
    }
}

impl std::fmt::Display for SendMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How far back a new link asks the phone for history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryDays {
    /// This many days, and no more than 3650.
    Days(u32),
    /// As far back as the phone will send.
    All,
}

impl HistoryDays {
    /// The request the device properties are built from.
    #[must_use]
    pub const fn request(self) -> HistoryRequest {
        match self {
            Self::Days(days) => HistoryRequest::Days(days),
            Self::All => HistoryRequest::All,
        }
    }
}

impl std::fmt::Display for HistoryDays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Days(days) => write!(f, "{days}"),
            Self::All => f.write_str("all"),
        }
    }
}

/// The settings in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// `confirm`, `allow`, or `off`.
    pub send: SendMode,
    /// Numbers or group ids a send may target. Empty means none listed.
    pub allow_send_to: Vec<String>,
    /// Whether destructive actions are available. They always ask.
    pub destructive: bool,
    /// How far back a new link asks the phone for history.
    pub history_days: HistoryDays,
    /// Sends allowed in one minute. Values above 60 are stored as 60.
    pub max_sends_per_minute: u32,
    /// Sends allowed in one day.
    pub max_sends_per_day: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            send: SendMode::Confirm,
            allow_send_to: Vec::new(),
            destructive: false,
            history_days: HistoryDays::Days(365),
            max_sends_per_minute: 30,
            max_sends_per_day: 1000,
        }
    }
}

/// A config file that could not be read or parsed. Field errors name the field.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file exists but could not be read.
    #[error("couldn't read {}: {source}", path.display())]
    Read {
        /// The config path.
        path: std::path::PathBuf,
        /// The filesystem error.
        source: std::io::Error,
    },
    /// The file is not a TOML table.
    #[error("invalid config: {0}")]
    Syntax(String),
    /// One setting is missing, the wrong type, or not a known name.
    #[error("invalid config field `{field}`: {reason}")]
    Field {
        /// The setting that failed.
        field: String,
        /// What is wrong with it.
        reason: String,
    },
}

impl Config {
    /// Reads `path`. A missing file is [`Config::default`].
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => parse(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            }),
        }
    }
}

/// Prints the config path and the settings in force.
pub fn show(paths: &crate::paths::Paths, config: &Config) {
    println!("Config: {}", paths.config().display());
    print_settings(config);
}

/// The settings, one per line, for `config` and `status`.
pub fn print_settings(config: &Config) {
    println!("send: {}", config.send);
    println!("allow_send_to: {}", list(&config.allow_send_to));
    println!("destructive: {}", config.destructive);
    println!("history_days: {}", config.history_days);
    println!("max_sends_per_minute: {}", config.max_sends_per_minute);
    println!("max_sends_per_day: {}", config.max_sends_per_day);
}

fn list(values: &[String]) -> String {
    if values.is_empty() {
        "(none)".to_owned()
    } else {
        values.join(", ")
    }
}

fn parse(text: &str) -> Result<Config, ConfigError> {
    if text.trim().is_empty() {
        return Ok(Config::default());
    }
    let value: toml::Value =
        toml::from_str(text).map_err(|error| ConfigError::Syntax(error.to_string()))?;
    let table = value
        .as_table()
        .ok_or_else(|| ConfigError::Syntax("the config must be a table of settings".to_owned()))?;
    let mut config = Config::default();
    for (key, value) in table {
        match key.as_str() {
            "send" => config.send = parse_send(value)?,
            "allow_send_to" => config.allow_send_to = parse_allow(value)?,
            "destructive" => config.destructive = parse_bool(value)?,
            "history_days" => config.history_days = parse_history(value)?,
            "max_sends_per_minute" => {
                config.max_sends_per_minute =
                    parse_u32("max_sends_per_minute", value)?.min(MINUTE_CAP);
            }
            "max_sends_per_day" => {
                config.max_sends_per_day = parse_u32("max_sends_per_day", value)?;
            }
            other => {
                return Err(field(other, "unknown setting"));
            }
        }
    }
    Ok(config)
}

fn parse_send(value: &toml::Value) -> Result<SendMode, ConfigError> {
    match value.as_str() {
        Some("confirm") => Ok(SendMode::Confirm),
        Some("allow") => Ok(SendMode::Allow),
        Some("off") => Ok(SendMode::Off),
        _ => Err(field("send", "expected \"confirm\", \"allow\", or \"off\"")),
    }
}

fn parse_allow(value: &toml::Value) -> Result<Vec<String>, ConfigError> {
    let Some(items) = value.as_array() else {
        return Err(field("allow_send_to", "expected an array of strings"));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| field("allow_send_to", "expected an array of strings"))
        })
        .collect()
}

fn parse_bool(value: &toml::Value) -> Result<bool, ConfigError> {
    value
        .as_bool()
        .ok_or_else(|| field("destructive", "expected true or false"))
}

fn parse_history(value: &toml::Value) -> Result<HistoryDays, ConfigError> {
    if let Some(days) = value.as_integer() {
        return u32_in("history_days", days).map(HistoryDays::Days);
    }
    match value.as_str() {
        Some("all") => Ok(HistoryDays::All),
        _ => Err(field(
            "history_days",
            "expected a number of days or \"all\"",
        )),
    }
}

fn parse_u32(name: &str, value: &toml::Value) -> Result<u32, ConfigError> {
    let Some(number) = value.as_integer() else {
        return Err(field(name, "expected a non-negative integer"));
    };
    u32_in(name, number)
}

fn u32_in(name: &str, number: i64) -> Result<u32, ConfigError> {
    if number < 0 {
        return Err(field(name, "expected a non-negative integer"));
    }
    let number = u32::try_from(number).map_err(|_| field(name, "the number is too large"))?;
    if name == "history_days" && number > HISTORY_DAYS_MAX {
        return Err(field(
            name,
            format!("expected at most {HISTORY_DAYS_MAX}, or \"all\""),
        ));
    }
    Ok(number)
}

fn field(field: impl Into<String>, reason: impl Into<String>) -> ConfigError {
    ConfigError::Field {
        field: field.into(),
        reason: reason.into(),
    }
}

/// Meta key for the history window a link actually asked the phone for.
pub const HISTORY_AT_LINK: &str = "history_requested";

/// `all`, a day count, or `off`, as status prints it.
#[must_use]
pub fn history_label(history: HistoryRequest) -> String {
    match history {
        HistoryRequest::Off => "off".to_owned(),
        HistoryRequest::Days(days) => days.to_string(),
        HistoryRequest::All => "all".to_owned(),
    }
}

/// The history a login asks for: the flag when it was passed, otherwise the config.
#[must_use]
pub fn history_request(flag: Option<crate::cli::HistoryArg>, config: &Config) -> HistoryRequest {
    flag.map_or_else(
        || config.history_days.request(),
        crate::cli::HistoryArg::request,
    )
}

/// Checks that a `--pair-code` value is a phone number with its country code.
pub fn phone_number(raw: &str) -> anyhow::Result<String> {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if (8..=15).contains(&digits.len()) {
        Ok(digits)
    } else {
        anyhow::bail!("expected a phone number with its country code, 8 to 15 digits")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_text(text: &str) -> Result<Config, ConfigError> {
        let path = std::env::temp_dir().join(format!(
            "whatsapp-mcp-config-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, text).unwrap();
        let loaded = Config::load(&path);
        let _ = std::fs::remove_file(&path);
        loaded
    }

    #[test]
    fn missing_file_is_the_defaults() {
        let path = std::env::temp_dir().join(format!(
            "whatsapp-mcp-missing-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = Config::load(&path).unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.send, SendMode::Confirm);
        assert_eq!(config.allow_send_to, Vec::<String>::new());
        assert!(!config.destructive);
        assert_eq!(config.history_days, HistoryDays::Days(365));
        assert_eq!(history_label(HistoryRequest::All), "all");
        assert_eq!(history_label(HistoryRequest::Days(30)), "30");
        assert_eq!(config.max_sends_per_minute, 30);
        assert_eq!(config.max_sends_per_day, 1000);
    }

    #[test]
    fn empty_file_is_the_defaults() {
        assert_eq!(load_text("").unwrap(), Config::default());
        assert_eq!(load_text("\n# nothing\n").unwrap(), Config::default());
    }

    #[test]
    fn a_full_file_sets_every_field() {
        let config = load_text(
            r#"
send = "allow"
allow_send_to = ["15551212", "120363000@g.us"]
destructive = true
history_days = "all"
max_sends_per_minute = 45
max_sends_per_day = 50
"#,
        )
        .unwrap();
        assert_eq!(config.send, SendMode::Allow);
        assert_eq!(
            config.allow_send_to,
            vec!["15551212".to_owned(), "120363000@g.us".to_owned()]
        );
        assert!(config.destructive);
        assert_eq!(config.history_days, HistoryDays::All);
        assert_eq!(config.max_sends_per_minute, 45);
        assert_eq!(config.max_sends_per_day, 50);
    }

    #[test]
    fn an_invalid_field_names_the_field() {
        let error = load_text("send = \"yes\"\n").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("send"), "{message}");
        assert!(message.contains("invalid config field"), "{message}");
    }

    #[test]
    fn an_unknown_field_names_the_field() {
        let error = load_text("extra = 1\n").unwrap_err();
        assert!(error.to_string().contains("extra"), "{error}");
    }

    #[test]
    fn the_minute_cap_is_60() {
        let config = load_text("max_sends_per_minute = 100\n").unwrap();
        assert_eq!(config.max_sends_per_minute, 60);
        let at_cap = load_text("max_sends_per_minute = 60\n").unwrap();
        assert_eq!(at_cap.max_sends_per_minute, 60);
        let zero = load_text("max_sends_per_minute = 0\n").unwrap();
        assert_eq!(zero.max_sends_per_minute, 0);
    }

    #[test]
    fn history_over_the_maximum_names_the_field() {
        let error = load_text("history_days = 3651\n").unwrap_err();
        assert!(error.to_string().contains("history_days"), "{error}");
    }
}
