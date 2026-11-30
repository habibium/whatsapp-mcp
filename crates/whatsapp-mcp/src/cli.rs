//! Command line. No subcommand is the stdio MCP server.

use clap::{Parser, Subcommand};
use whatsapp_core::device::HistoryRequest;

/// Link your own WhatsApp and serve it to AI apps on this computer.
#[derive(Debug, Parser)]
#[command(name = "whatsapp-mcp", version, about)]
pub struct Cli {
    /// `confirm`, `allow`, or `off`. Overrides `send` in the config.
    /// `--allow-send` still forces `allow`.
    #[arg(long, value_enum, global = true)]
    pub send: Option<SendArg>,
    /// Send without asking. Overrides `send` in the config for this process.
    #[arg(long, global = true)]
    pub allow_send: bool,
    /// Permit destructive actions. They still ask the user to confirm.
    #[arg(long, global = true)]
    pub allow_destructive: bool,
    /// The command. Absent, this process is the stdio MCP server.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// A subcommand.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Link WhatsApp by scanning a QR code, or with an 8-character pairing code.
    Login {
        /// Phone number, with its country code, to show a pairing code for.
        #[arg(long, value_name = "PHONE")]
        pair_code: Option<String>,
        /// How far back to ask the phone for history. Defaults to the config.
        #[arg(long, value_name = "N|all")]
        history_days: Option<HistoryArg>,
    },
    /// Show whether WhatsApp is linked, and the settings in force.
    Status,
    /// Unlink this device from WhatsApp and delete the local database.
    Logout {
        /// Unlink without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Run until stopped, with no stdio session, and print how to background it.
    Serve,
    /// Print the config file's path and the settings in force.
    Config,
}

/// The value of `--send`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SendArg {
    /// Ask before each send.
    Confirm,
    /// Send without asking.
    Allow,
    /// Refuse every send.
    Off,
}

impl SendArg {
    /// The config value this flag sets.
    #[must_use]
    pub(crate) const fn mode(self) -> crate::config::SendMode {
        match self {
            Self::Confirm => crate::config::SendMode::Confirm,
            Self::Allow => crate::config::SendMode::Allow,
            Self::Off => crate::config::SendMode::Off,
        }
    }
}

/// The `--history-days` argument: a number of days, or `all`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryArg {
    /// This many days.
    Days(u32),
    /// As far back as the phone will send.
    All,
}

impl HistoryArg {
    /// The request passed to device properties.
    #[must_use]
    pub const fn request(self) -> HistoryRequest {
        match self {
            Self::Days(days) => HistoryRequest::Days(days),
            Self::All => HistoryRequest::All,
        }
    }
}

impl std::str::FromStr for HistoryArg {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "all" {
            return Ok(Self::All);
        }
        let days: u32 = text
            .parse()
            .map_err(|_| "expected a number of days or `all`".to_owned())?;
        if days > 3650 {
            return Err(
                "history can't be more than 3650 days; use `all` for as far back as the phone will send"
                    .to_owned(),
            );
        }
        Ok(Self::Days(days))
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Cli, Command, SendArg};

    #[test]
    fn allow_flags_apply_to_the_bare_command_and_serve() {
        let bare =
            Cli::try_parse_from(["whatsapp-mcp", "--allow-send", "--allow-destructive"]).unwrap();
        assert!(bare.allow_send);
        assert!(bare.allow_destructive);
        assert!(bare.command.is_none());

        let serve = Cli::try_parse_from([
            "whatsapp-mcp",
            "serve",
            "--allow-send",
            "--allow-destructive",
        ])
        .unwrap();
        assert!(serve.allow_send);
        assert!(serve.allow_destructive);
        assert!(matches!(serve.command, Some(Command::Serve)));
    }

    #[test]
    fn send_flag_accepts_the_three_modes() {
        let off = Cli::try_parse_from(["whatsapp-mcp", "--send", "off"]).unwrap();
        assert_eq!(off.send, Some(SendArg::Off));
        assert!(!off.allow_send);

        let allow = Cli::try_parse_from(["whatsapp-mcp", "serve", "--send", "allow"]).unwrap();
        assert_eq!(allow.send, Some(SendArg::Allow));
        assert!(matches!(allow.command, Some(Command::Serve)));

        assert!(Cli::try_parse_from(["whatsapp-mcp", "--send", "maybe"]).is_err());
    }
}
