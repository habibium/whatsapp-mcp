//! The one check before anything is sent or changed.
//!
//! Off refuses. Confirm asks, unless the chat is listed or sending is allowed. A client that
//! cannot ask never gets an unconfirmed send. Some actions always ask, even when sending is
//! allowed. Destructive actions stay off until allowed, and then they still ask. Rate limits
//! are counted by the caller, in the database.

use std::{
    cmp::Ordering,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, TimeDelta, Utc};

use crate::config::SendMode;

/// You declined it, so nothing was sent.
pub const DECLINED: &str = "You declined it, so nothing was sent.";
/// You cancelled it, so nothing was sent.
pub const CANCELLED: &str = "You cancelled it, so nothing was sent.";
/// The confirmation didn't check out, so nothing was sent.
pub const NOT_VALID: &str = "That confirmation isn't valid, so nothing was sent.";
/// That confirmation was already used, so nothing was sent.
pub const ALREADY_USED: &str = "That confirmation was already used, so nothing was sent.";

const MINUTE: TimeDelta = TimeDelta::seconds(60);
const DAY: TimeDelta = TimeDelta::hours(24);

/// Whether the action is an ordinary send, one that always asks, or a destructive one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// A message, reaction, edit, or other change the send switch covers.
    Send,
    /// Always asks. `send = "allow"` and `allow_send_to` do not skip it.
    Ask,
    /// Deleting for everyone, removing someone, leaving a group, blocking, or demoting an admin.
    Destructive,
}

/// What the gate decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Show the dialog, then send only if the user accepts.
    Ask,
    /// Send without asking.
    Open,
    /// Do not touch WhatsApp. The string is the whole refusal.
    Stop(String),
}

/// The settings and the one action the gate is looking at.
pub struct Policy<'a> {
    /// `confirm`, `allow`, or `off`.
    pub mode: SendMode,
    /// Whether destructive actions are available.
    pub destructive: bool,
    /// Chats that skip confirmation.
    pub allow: &'a [String],
    /// The phone number or jid this action is for. Empty when it isn't a chat.
    pub recipient: &'a str,
    /// Send, ask, or destructive.
    pub class: Class,
    /// The client can show a confirmation dialog.
    pub can_ask: bool,
    /// Where `send` and `destructive` are set.
    pub config_path: &'a str,
}

/// How long to wait between sends: a random 1 to 3 seconds, or a fixed gap in tests.
#[derive(Clone, Copy, Debug)]
pub enum Gap {
    /// 1 to 3 seconds.
    Random,
    /// A gap chosen by the caller. Zero skips the wait.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "tests set a fixed gap; the server uses Random")
    )]
    Fixed(Duration),
}

impl Gap {
    /// The wait before the next send.
    #[must_use]
    pub fn duration(self) -> Duration {
        match self {
            Self::Random => choose_gap(seed()),
            Self::Fixed(duration) => duration,
        }
    }
}

/// Refuses, asks, or lets the action through.
#[must_use]
pub fn screen(policy: &Policy<'_>) -> Verdict {
    if policy.mode == SendMode::Off {
        return Verdict::Stop(sending_off(policy.config_path));
    }
    if policy.class == Class::Destructive {
        if !policy.destructive {
            return Verdict::Stop(destructive_off(policy.config_path));
        }
        if !policy.can_ask {
            return Verdict::Stop(destructive_needs_confirmation());
        }
        return Verdict::Ask;
    }
    if policy.class == Class::Ask {
        if !policy.can_ask {
            return Verdict::Stop(must_confirm());
        }
        return Verdict::Ask;
    }
    if policy.mode == SendMode::Allow || listed(policy.allow, policy.recipient) {
        return Verdict::Open;
    }
    if policy.can_ask {
        Verdict::Ask
    } else {
        Verdict::Stop(needs_confirmation(policy.config_path))
    }
}

/// `send = "off"`.
#[must_use]
pub fn sending_off(path: &str) -> String {
    format!(
        "Sending is off. Set send = \"allow\" or send = \"confirm\" in {path}, or start the server with --allow-send."
    )
}

/// Destructive actions are off.
#[must_use]
pub fn destructive_off(path: &str) -> String {
    format!(
        "This is turned off. Set destructive = true in {path}, or start the server with --allow-destructive. It still asks you to confirm."
    )
}

/// The client cannot show a confirmation dialog.
#[must_use]
pub fn needs_confirmation(path: &str) -> String {
    format!(
        "Sending needs you to confirm it, and this app can't ask. Set send = \"allow\" in {path}, add the chat to allow_send_to, or start the server with --allow-send."
    )
}

/// A destructive action, and the client cannot ask.
#[must_use]
pub fn destructive_needs_confirmation() -> String {
    "This can't be undone, and this app can't ask you to confirm it, so it wasn't done. Use an app that can ask.".to_owned()
}

/// An action that always asks, and the client cannot ask.
#[must_use]
pub fn must_confirm() -> String {
    "This needs you to confirm it, and this app can't ask, so it wasn't done. Use an app that can ask."
        .to_owned()
}

/// The dialog for blocking a contact.
#[must_use]
pub fn block_prompt(person: &str) -> String {
    format!("Block {person}?\n\nThis blocks them.")
}

/// The dialog for unblocking a contact.
#[must_use]
pub fn unblock_prompt(person: &str) -> String {
    format!("Unblock {person}?")
}

/// The dialog for promoting group admins.
#[must_use]
pub fn promote_prompt(group: &str, people: &str) -> String {
    format!("Promote these people in {group}?\n\n{people}")
}

/// The dialog for demoting group admins.
#[must_use]
pub fn demote_prompt(group: &str, people: &str) -> String {
    format!("Demote these people in {group}?\n\n{people}\n\nThis takes away their admin role.")
}

/// The dialog for a text message.
#[must_use]
pub fn message_prompt(chat: &str, text: &str) -> String {
    format!("Send this message to {chat}?\n\n{text}")
}

/// The dialog for a file. `caption` is shown in full when there is one.
#[must_use]
pub fn file_prompt(
    chat: &str,
    name: &str,
    mime: &str,
    size: &str,
    caption: Option<&str>,
) -> String {
    let mut prompt = format!("Send this file to {chat}?\n\n{name}\n{mime}\n{size}");
    if let Some(caption) = caption.filter(|caption| !caption.is_empty()) {
        prompt.push_str("\n\n");
        prompt.push_str(caption);
    }
    prompt
}

/// The dialog for a location. The name and address are included when they were given.
#[must_use]
pub fn location_prompt(
    chat: &str,
    latitude: f64,
    longitude: f64,
    name: Option<&str>,
    address: Option<&str>,
) -> String {
    let mut prompt = format!("Send this location to {chat}?\n\n{latitude}, {longitude}");
    for line in [name, address] {
        if let Some(line) = line.map(str::trim).filter(|line| !line.is_empty()) {
            prompt.push('\n');
            prompt.push_str(line);
        }
    }
    prompt
}

/// The dialog for a voice note.
#[must_use]
pub fn voice_prompt(chat: &str, name: &str, mime: &str, size: &str) -> String {
    format!("Send this voice note to {chat}?\n\n{name}\n{mime}\n{size}")
}

/// The dialog for deleting a message for everyone.
#[must_use]
pub fn delete_everyone_prompt(chat: &str) -> String {
    format!(
        "Delete this message for everyone in {chat}?\n\nThis deletes it for everyone in the chat and can't be undone."
    )
}

/// The dialog for removing people from a group.
#[must_use]
pub fn remove_prompt(chat: &str, people: &str) -> String {
    format!(
        "Remove these people from {chat}?\n\n{people}\n\nThis removes them from the group and can't be undone."
    )
}

/// The dialog for leaving a group.
#[must_use]
pub fn leave_prompt(chat: &str) -> String {
    format!("Leave {chat}?\n\nThis leaves the group and can't be undone.")
}

/// A saved name and number, or a group's name.
#[must_use]
pub fn chat_label(name: Option<&str>, number: Option<&str>, group: bool) -> String {
    let name = name.map(str::trim).filter(|name| !name.is_empty());
    if group {
        return name.map_or_else(|| number.unwrap_or("").to_owned(), ToOwned::to_owned);
    }
    match (name, number.filter(|number| !number.is_empty())) {
        (Some(name), Some(number)) => format!("{name} ({number})"),
        (Some(name), None) => name.to_owned(),
        (None, Some(number)) => number.to_owned(),
        (None, None) => "this chat".to_owned(),
    }
}

/// Whether `recipient` is one of the chats in `allow`.
#[must_use]
pub fn listed(allow: &[String], recipient: &str) -> bool {
    let Some(want) = norm(recipient) else {
        return false;
    };
    allow
        .iter()
        .any(|entry| norm(entry).as_ref() == Some(&want))
}

/// A phone number's digits, or a group's id. A phone never matches a group.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Norm {
    Phone(String),
    Group(String),
    Other(String),
}

fn norm(raw: &str) -> Option<Norm> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(id) = raw.strip_suffix("@g.us") {
        let id = id.trim();
        return (!id.is_empty()).then(|| Norm::Group(id.to_owned()));
    }
    if let Some(user) = raw.strip_suffix("@s.whatsapp.net") {
        return phone_digits(user).map(Norm::Phone);
    }
    if raw.contains('@') {
        return Some(Norm::Other(raw.to_owned()));
    }
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if (7..=15).contains(&digits.len()) && raw.chars().all(phone_char) {
        return Some(Norm::Phone(digits));
    }
    if digits.len() > 15 && raw.chars().all(|c| c.is_ascii_digit()) {
        return Some(Norm::Group(digits));
    }
    Some(Norm::Other(raw.to_owned()))
}

fn phone_digits(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    (7..=15).contains(&digits.len()).then_some(digits)
}

const fn phone_char(c: char) -> bool {
    c.is_ascii_digit() || c == '+' || c == ' ' || c == '-'
}

/// How many sends are already in the rolling minute and the rolling day.
#[derive(Clone, Copy, Debug, Default)]
pub struct Windows {
    /// When the latest counted send was.
    pub last: Option<DateTime<Utc>>,
    /// Sends in the last 60 seconds.
    pub minute_count: u32,
    /// The oldest of those, when there is one.
    pub minute_oldest: Option<DateTime<Utc>>,
    /// Sends in the last 24 hours.
    pub day_count: u32,
    /// The oldest of those, when there is one.
    pub day_oldest: Option<DateTime<Utc>>,
}

/// Why the next send has to wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// The minute limit. `at` is when a slot frees.
    Minute { at: DateTime<Utc>, limit: u32 },
    /// The day limit. `at` is when a slot frees.
    Day { at: DateTime<Utc>, limit: u32 },
    /// The limit is zero, so no send is possible.
    NoneAllowed { which: &'static str },
}

impl Block {
    /// The sentence a tool returns.
    #[must_use]
    pub fn message(self) -> String {
        match self {
            Self::Minute { at, limit } => format!(
                "That's {limit} sends in a minute. The next one can go out at {}.",
                stamp(at)
            ),
            Self::Day { at, limit } => format!(
                "That's {limit} sends in a day. The next one can go out at {}.",
                stamp(at)
            ),
            Self::NoneAllowed { which } => {
                format!("Sending is limited to 0 a {which}, so none can go out.")
            }
        }
    }
}

/// How long to wait before sending, or why it cannot go out yet.
///
/// # Errors
/// [`Block`] when either limit is already used up.
pub fn next_send(
    now: DateTime<Utc>,
    windows: Windows,
    per_minute: u32,
    per_day: u32,
    gap: Duration,
) -> Result<Duration, Block> {
    if per_day == 0 {
        return Err(Block::NoneAllowed { which: "day" });
    }
    if per_minute == 0 {
        return Err(Block::NoneAllowed { which: "minute" });
    }
    if windows.day_count >= per_day {
        return Err(Block::Day {
            at: windows.day_oldest.map_or(now, |oldest| oldest + DAY),
            limit: per_day,
        });
    }
    if windows.minute_count >= per_minute {
        return Err(Block::Minute {
            at: windows.minute_oldest.map_or(now, |oldest| oldest + MINUTE),
            limit: per_minute,
        });
    }
    Ok(gap_wait(now, windows.last, gap))
}

fn gap_wait(now: DateTime<Utc>, last: Option<DateTime<Utc>>, gap: Duration) -> Duration {
    let Some(last) = last else {
        return Duration::ZERO;
    };
    let gap = TimeDelta::from_std(gap).unwrap_or_default();
    let elapsed = now.signed_duration_since(last);
    match elapsed.cmp(&gap) {
        Ordering::Less => (gap - elapsed).to_std().unwrap_or(Duration::ZERO),
        Ordering::Equal | Ordering::Greater => Duration::ZERO,
    }
}

/// 1000 to 3000 milliseconds, from `seed`.
#[must_use]
pub const fn choose_gap(seed: u64) -> Duration {
    Duration::from_millis(1000 + (seed % 2001))
}

fn seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |elapsed| u64::from(elapsed.subsec_nanos()))
}

fn stamp(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// A file's size for a confirmation dialog.
#[must_use]
pub fn size_text(bytes: usize) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    if bytes < 1024 * 1024 {
        return format!("{} KB", bytes.div_ceil(1024));
    }
    let tenths = bytes.div_ceil(1024 * 1024 / 10);
    format!("{}.{} MB", tenths / 10, tenths % 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/home/ada/.local/share/whatsapp-mcp/config.toml";

    fn policy(mode: SendMode, class: Class, can_ask: bool) -> Policy<'static> {
        Policy {
            mode,
            destructive: false,
            allow: &[],
            recipient: "8801700000001",
            class,
            can_ask,
            config_path: PATH,
        }
    }

    #[test]
    fn sending_off_names_where_to_change_it() {
        let verdict = screen(&policy(SendMode::Off, Class::Send, true));
        assert_eq!(
            verdict,
            Verdict::Stop(
                "Sending is off. Set send = \"allow\" or send = \"confirm\" in /home/ada/.local/share/whatsapp-mcp/config.toml, or start the server with --allow-send.".to_owned()
            )
        );
    }

    #[test]
    fn confirm_asks_when_the_client_can() {
        assert_eq!(
            screen(&policy(SendMode::Confirm, Class::Send, true)),
            Verdict::Ask
        );
    }

    #[test]
    fn a_client_that_cannot_ask_is_refused() {
        let verdict = screen(&policy(SendMode::Confirm, Class::Send, false));
        assert_eq!(
            verdict,
            Verdict::Stop(
                "Sending needs you to confirm it, and this app can't ask. Set send = \"allow\" in /home/ada/.local/share/whatsapp-mcp/config.toml, add the chat to allow_send_to, or start the server with --allow-send.".to_owned()
            )
        );
    }

    #[test]
    fn a_listed_chat_and_allow_all_skip_the_dialog() {
        let mut listed_chat = policy(SendMode::Confirm, Class::Send, true);
        let allow = vec!["+880 1700 000001".to_owned()];
        listed_chat.allow = &allow;
        listed_chat.recipient = "8801700000001@s.whatsapp.net";
        assert_eq!(screen(&listed_chat), Verdict::Open);
        assert_eq!(
            screen(&policy(SendMode::Allow, Class::Send, false)),
            Verdict::Open
        );
    }

    #[test]
    fn an_unlisted_chat_still_asks() {
        let mut unlisted = policy(SendMode::Confirm, Class::Send, true);
        let allow = vec!["8801700000002".to_owned()];
        unlisted.allow = &allow;
        assert_eq!(screen(&unlisted), Verdict::Ask);
        assert!(!listed(&allow, "120363000000000000@g.us"));
    }

    #[test]
    fn destructive_is_refused_until_allowed_and_then_still_asks() {
        let refused = screen(&policy(SendMode::Allow, Class::Destructive, true));
        assert_eq!(
            refused,
            Verdict::Stop(
                "This is turned off. Set destructive = true in /home/ada/.local/share/whatsapp-mcp/config.toml, or start the server with --allow-destructive. It still asks you to confirm.".to_owned()
            )
        );
        let mut allowed = policy(SendMode::Allow, Class::Destructive, true);
        allowed.destructive = true;
        assert_eq!(screen(&allowed), Verdict::Ask);
        allowed.can_ask = false;
        assert_eq!(
            screen(&allowed),
            Verdict::Stop(destructive_needs_confirmation())
        );
    }

    #[test]
    fn off_refuses_a_destructive_action_too() {
        let mut off = policy(SendMode::Off, Class::Destructive, true);
        off.destructive = true;
        assert!(
            matches!(screen(&off), Verdict::Stop(message) if message.contains("Sending is off"))
        );
    }

    #[test]
    fn the_dialogs_name_the_chat_and_show_the_whole_action() {
        assert_eq!(
            message_prompt("Ada (8801700000001)", "See you at 5"),
            "Send this message to Ada (8801700000001)?\n\nSee you at 5"
        );
        assert_eq!(
            file_prompt(
                "Ada (8801700000001)",
                "notes.pdf",
                "application/pdf",
                "12 KB",
                Some("See the notes")
            ),
            "Send this file to Ada (8801700000001)?\n\nnotes.pdf\napplication/pdf\n12 KB\n\nSee the notes"
        );
        assert_eq!(
            delete_everyone_prompt("Weekend"),
            "Delete this message for everyone in Weekend?\n\nThis deletes it for everyone in the chat and can't be undone."
        );
        assert_eq!(
            chat_label(Some("Ada"), Some("8801700000001"), false),
            "Ada (8801700000001)"
        );
        assert_eq!(
            chat_label(None, Some("8801700000001"), false),
            "8801700000001"
        );
        assert_eq!(
            location_prompt("Ada (8801700000001)", 23.81, 90.41, None, None),
            "Send this location to Ada (8801700000001)?\n\n23.81, 90.41"
        );
        assert_eq!(
            location_prompt(
                "Ada (8801700000001)",
                23.81,
                90.41,
                Some("  Dhaka  "),
                Some("12 Road")
            ),
            "Send this location to Ada (8801700000001)?\n\n23.81, 90.41\nDhaka\n12 Road"
        );
        assert_eq!(
            location_prompt("Ada (8801700000001)", 23.81, 90.41, Some("   "), Some("")),
            "Send this location to Ada (8801700000001)?\n\n23.81, 90.41"
        );
        assert_eq!(chat_label(Some("Weekend"), None, true), "Weekend");
        assert_eq!(
            chat_label(None, Some("120363000000000000@g.us"), true),
            "120363000000000000@g.us"
        );
        assert_eq!(chat_label(None, None, true), "");
        assert_eq!(
            block_prompt("Ada (8801700000001)"),
            "Block Ada (8801700000001)?\n\nThis blocks them."
        );
        assert_eq!(
            unblock_prompt("Ada (8801700000001)"),
            "Unblock Ada (8801700000001)?"
        );
        assert_eq!(
            promote_prompt("Weekend", "Ada (8801700000001)"),
            "Promote these people in Weekend?\n\nAda (8801700000001)"
        );
        assert_eq!(
            demote_prompt("Weekend", "Ada (8801700000001)"),
            "Demote these people in Weekend?\n\nAda (8801700000001)\n\nThis takes away their admin role."
        );
    }

    #[test]
    fn an_ask_action_always_asks_and_a_silent_client_is_refused() {
        assert_eq!(
            screen(&policy(SendMode::Allow, Class::Ask, true)),
            Verdict::Ask
        );
        let mut listed = policy(SendMode::Confirm, Class::Ask, true);
        let allow = vec!["8801700000001".to_owned()];
        listed.allow = &allow;
        assert_eq!(screen(&listed), Verdict::Ask);
        let Verdict::Stop(message) = screen(&policy(SendMode::Allow, Class::Ask, false)) else {
            panic!("a silent client should be refused");
        };
        assert!(message.contains("can't ask"), "{message}");
        assert!(!message.contains("allow-send"), "{message}");
        let off = screen(&policy(SendMode::Off, Class::Ask, true));
        assert!(matches!(off, Verdict::Stop(message) if message.contains("Sending is off")));
    }

    #[test]
    fn both_limits_say_when_the_next_send_can_go_out() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let oldest = now - TimeDelta::seconds(10);
        let minute = next_send(
            now,
            Windows {
                minute_count: 30,
                minute_oldest: Some(oldest),
                ..Windows::default()
            },
            30,
            1000,
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(
            minute.message(),
            "That's 30 sends in a minute. The next one can go out at 2023-11-14T22:14:10Z."
        );
        let day_oldest = now - TimeDelta::hours(1);
        let day = next_send(
            now,
            Windows {
                day_count: 1000,
                day_oldest: Some(day_oldest),
                ..Windows::default()
            },
            30,
            1000,
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(
            day.message(),
            "That's 1000 sends in a day. The next one can go out at 2023-11-15T21:13:20Z."
        );
        let open = next_send(now, Windows::default(), 30, 1000, Duration::ZERO).unwrap();
        assert_eq!(open, Duration::ZERO);
    }

    #[test]
    fn the_gap_is_one_to_three_seconds_and_only_the_remainder_is_waited() {
        assert_eq!(choose_gap(0), Duration::from_millis(1000));
        assert_eq!(choose_gap(2000), Duration::from_millis(3000));
        assert_eq!(choose_gap(2001), Duration::from_millis(1000));
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let wait = next_send(
            now,
            Windows {
                last: Some(now - TimeDelta::milliseconds(500)),
                ..Windows::default()
            },
            30,
            1000,
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(wait, Duration::from_millis(1500));
    }

    #[test]
    fn a_phone_allow_entry_matches_the_same_number_written_differently() {
        let allow = vec!["8801700000001".to_owned()];
        assert!(listed(&allow, "+880 1700-000001"));
        assert!(listed(&allow, "8801700000001@s.whatsapp.net"));
        assert!(!listed(&allow, "8801700000002"));
        assert!(listed(
            &["120363000000000000@g.us".to_owned()],
            "120363000000000000@g.us"
        ));
    }
}
