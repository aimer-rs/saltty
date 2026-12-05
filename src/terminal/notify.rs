//! The escape sequences a program uses to get the user's attention: notifications
//! (`OSC 9`, `OSC 99`, `OSC 777`), `BEL`, `OSC 1337 ; RequestAttention`, progress
//! (`OSC 9 ; 4`) and shell command marks (`OSC 133`).
//!
//! This module only parses. What to show, and when, is the host's decision; it
//! drains [`TerminalSignal`]s and reads [`Progress`].

use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, Instant};

/// A desktop notification asked for by a terminal program through `OSC 9`,
/// `OSC 777` or `OSC 99`.
///
/// The fields past `body` can only be set through `OSC 99`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalNotification {
    /// Optional notification title (falls back to the tab title or app name when `None`).
    pub title: Option<String>,
    /// Notification body text.
    pub body: String,
    /// The program's own name for it (`i=`), made safe to send back to it. A later
    /// notification with the same id replaces this one.
    pub id: Option<String>,
    /// Labels of the buttons, numbered from 1 when reported.
    pub buttons: Vec<String>,
    /// Whether the program is told when the notification is activated (`a=report`).
    pub report_activation: bool,
    /// Whether activating it brings its tab forward (`a=focus`).
    pub focus_on_activation: bool,
    /// Whether the program is told when it is closed (`c=1`).
    pub report_close: bool,
    /// Whether it is only wanted while the user is looking elsewhere (`o=unfocused`).
    pub only_unfocused: bool,
    /// Whether it makes no sound (`s=silent`).
    pub silent: bool,
    /// Close it after this long (`w=`).
    pub expires_after: Option<Duration>,
}

impl Default for TerminalNotification {
    fn default() -> Self {
        Self {
            title: None,
            body: String::new(),
            id: None,
            buttons: Vec::new(),
            report_activation: false,
            focus_on_activation: true,
            report_close: false,
            only_unfocused: false,
            silent: false,
            expires_after: None,
        }
    }
}

/// How a program wants the user's attention with `OSC 1337 ; RequestAttention`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionRequest {
    /// Until the user comes (`yes`).
    UntilSeen,
    /// One signal (`once`, `fireworks`).
    Once,
    /// Withdraws an earlier request (`no`).
    Cancel,
}

/// Something the host has to act on, in the order the program asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalSignal {
    /// Show, or replace, a notification.
    Notify(TerminalNotification),
    /// Close the notification the program named (`OSC 99 ; p=close`).
    CloseNotification(String),
    /// Answer which notifications are still alive, quoting the given query id.
    AliveQuery(String),
    /// `BEL`.
    Bell,
    /// `OSC 1337 ; RequestAttention`.
    Attention(AttentionRequest),
    /// A command marked by `OSC 133 ; C` finished with `OSC 133 ; D`.
    CommandFinished {
        exit_code: Option<i32>,
        elapsed: Duration,
    },
}

/// What a progress bar set with `OSC 9 ; 4` stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    Normal,
    Error,
    /// Working, with no known percentage.
    Indeterminate,
    Paused,
}

/// A program's progress (`OSC 9 ; 4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub state: ProgressState,
    /// `0..=100`.
    pub percent: u8,
}

/// The `OSC 99` keys that describe how a notification behaves.
struct Options99 {
    report_activation: bool,
    focus_on_activation: bool,
    report_close: bool,
    only_unfocused: bool,
    silent: bool,
    expires_after: Option<Duration>,
}

impl Default for Options99 {
    fn default() -> Self {
        Self {
            report_activation: false,
            focus_on_activation: true,
            report_close: false,
            only_unfocused: false,
            silent: false,
            expires_after: None,
        }
    }
}

impl Options99 {
    /// Applies one `key=value` pair, leaving unknown keys and values alone.
    fn apply(&mut self, key: &[u8], value: &[u8]) {
        match key {
            b"a" => {
                for action in value.split(|&b| b == b',') {
                    match action {
                        b"report" => self.report_activation = true,
                        b"-report" => self.report_activation = false,
                        b"focus" => self.focus_on_activation = true,
                        b"-focus" => self.focus_on_activation = false,
                        _ => {}
                    }
                }
            }
            b"c" => self.report_close = value == b"1",
            b"o" => match value {
                b"always" => self.only_unfocused = false,
                // Whether a window can be seen is not known, so `invisible` is
                // treated as its nearest neighbour.
                b"unfocused" | b"invisible" => self.only_unfocused = true,
                _ => {}
            },
            // The sound's name arrives as base64.
            b"s" => self.silent = decode_base64(value).is_some_and(|name| name == b"silent"),
            b"w" => {
                if let Some(millis) = std::str::from_utf8(value)
                    .ok()
                    .and_then(|v| v.parse::<i64>().ok())
                {
                    // `-1` leaves it to the system and `0` asks never to expire.
                    self.expires_after = u64::try_from(millis)
                        .ok()
                        .filter(|&ms| ms > 0)
                        .map(Duration::from_millis);
                }
            }
            _ => {}
        }
    }
}

/// A notification whose chunks are still arriving. Text is kept as bytes: a
/// character may be split between two base64 chunks.
#[derive(Default)]
struct Pending99 {
    id: String,
    title: Vec<u8>,
    body: Vec<u8>,
    buttons: Vec<u8>,
    options: Options99,
}

/// The notification state of one terminal.
#[derive(Default)]
pub(crate) struct NotifyState {
    signals: VecDeque<TerminalSignal>,
    version: u64,
    progress: Option<Progress>,
    command_started: Option<Instant>,
    pending: Vec<Pending99>,
}

impl NotifyState {
    /// Signals kept for a host that is not draining them; the oldest give way.
    pub(super) const MAX_SIGNALS: usize = 64;
    /// The most of a title, a body or a button list kept from chunked text.
    pub(super) const MAX_TEXT_BYTES: usize = 8192;
    /// Notifications that may be half-sent at once.
    const MAX_PENDING: usize = 16;
    const MAX_BUTTONS: usize = 8;
    const MAX_ID_BYTES: usize = 128;
    /// kitty's button separator, `U+2028`.
    const BUTTON_SEPARATOR: char = '\u{2028}';

    /// What `OSC 99 ; p=?` is answered with: only what is implemented. Urgency and
    /// icons are not. macOS does not say when a notification is swiped away, and
    /// the Windows balloon has no buttons.
    const SUPPORT_99: &str = "a=focus,report:o=always,unfocused:p=title,body,?,close,alive";
    const BUTTONS_99: &str = if cfg!(target_os = "windows") { "" } else { ",buttons" };
    const CLOSE_EVENTS_99: &str = if cfg!(target_os = "macos") { "" } else { ":c=1" };

    /// Bumped whenever a signal is queued or the progress changes.
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    pub(crate) fn progress(&self) -> Option<Progress> {
        self.progress
    }

    pub(crate) fn take_signals(&mut self) -> Vec<TerminalSignal> {
        self.signals.drain(..).collect()
    }

    fn push(&mut self, signal: TerminalSignal) {
        if self.signals.len() >= Self::MAX_SIGNALS {
            self.signals.pop_front();
        }
        self.signals.push_back(signal);
        self.version = self.version.wrapping_add(1);
    }

    fn set_progress(&mut self, progress: Option<Progress>) {
        if self.progress != progress {
            self.progress = progress;
            self.version = self.version.wrapping_add(1);
        }
    }

    /// Queues a notification unless it has no text, and returns what was queued.
    fn notify(&mut self, mut notification: TerminalNotification) -> Option<TerminalNotification> {
        notification.title = notification.title.filter(|t| !t.is_empty());
        if notification.title.is_none() && notification.body.is_empty() {
            return None;
        }
        self.push(TerminalSignal::Notify(notification.clone()));
        Some(notification)
    }

    pub(crate) fn bell(&mut self) {
        // A run of bells the host has not seen yet is one bell.
        if self.signals.back() != Some(&TerminalSignal::Bell) {
            self.push(TerminalSignal::Bell);
        }
    }

    /// Forgets what a full terminal reset (`RIS`) clears. Signals already queued stand.
    pub(crate) fn reset(&mut self) {
        self.set_progress(None);
        self.command_started = None;
        self.pending.clear();
    }

    /// `OSC 9 ; message`, or one of ConEmu's `OSC 9 ; <1..=12> ; ...` commands, of
    /// which only the progress bar (`4`) is acted on.
    pub(crate) fn osc_9(&mut self, params: &[&[u8]]) -> Option<TerminalNotification> {
        let first = *params.get(1)?;
        match parse_digits(first) {
            Some(4) => {
                self.osc_9_progress(&params[2..]);
                None
            }
            Some(1..=12) => None,
            _ => {
                let body = String::from_utf8_lossy(&join_osc_params(&params[1..])).into_owned();
                self.notify(TerminalNotification { body, ..TerminalNotification::default() })
            }
        }
    }

    /// `OSC 9 ; 4 ; state ; percent`.
    fn osc_9_progress(&mut self, params: &[&[u8]]) {
        let percent = params
            .get(1)
            .and_then(|p| parse_digits(p))
            .map_or(0, |p| p.min(100) as u8);
        let state = match params.first().and_then(|p| parse_digits(p)) {
            Some(0) => return self.set_progress(None),
            Some(1) => ProgressState::Normal,
            Some(2) => ProgressState::Error,
            Some(3) => ProgressState::Indeterminate,
            Some(4) => ProgressState::Paused,
            _ => return,
        };
        self.set_progress(Some(Progress { state, percent }));
    }

    /// `OSC 777 ; notify ; title ; body`.
    pub(crate) fn osc_777(&mut self, params: &[&[u8]]) -> Option<TerminalNotification> {
        if params.get(1) != Some(&b"notify".as_slice()) {
            return None;
        }
        let title = params.get(2).map(|b| String::from_utf8_lossy(b).into_owned());
        let body = join_osc_params(&params[3.min(params.len())..]);
        let body = String::from_utf8_lossy(&body).into_owned();
        self.notify(TerminalNotification { title, body, ..TerminalNotification::default() })
    }

    /// `OSC 99 ; metadata ; payload`, kitty's protocol. Answers to queries are
    /// appended to `replies`.
    pub(crate) fn osc_99(
        &mut self,
        params: &[&[u8]],
        replies: &mut Vec<u8>,
    ) -> Option<TerminalNotification> {
        let meta = params.get(1).copied().unwrap_or(b"");
        let pairs = || {
            meta.split(|&b| b == b':').filter_map(|pair| {
                let eq = pair.iter().position(|&b| b == b'=')?;
                Some((&pair[..eq], &pair[eq + 1..]))
            })
        };

        let mut id = String::new();
        let mut done = true;
        let mut part: &[u8] = b"title";
        let mut base64_encoded = false;
        for (key, value) in pairs() {
            match key {
                b"i" => id = sanitize_id(value, Self::MAX_ID_BYTES),
                b"d" => done = value != b"0",
                b"p" => part = value,
                b"e" => base64_encoded = value == b"1",
                _ => {}
            }
        }

        match part {
            b"?" => {
                let _ = write!(
                    replies,
                    "\x1b]99;i={}:p=?;{}{}:s=system,silent:w=1{}\x1b\\",
                    id_or_zero(&id),
                    Self::SUPPORT_99,
                    Self::BUTTONS_99,
                    Self::CLOSE_EVENTS_99,
                );
                return None;
            }
            b"close" => {
                if !id.is_empty() {
                    self.pending.retain(|p| p.id != id);
                    self.push(TerminalSignal::CloseNotification(id));
                }
                return None;
            }
            b"alive" => {
                self.push(TerminalSignal::AliveQuery(id_or_zero(&id).to_string()));
                return None;
            }
            _ => {}
        }

        let mut entry = match self.pending.iter().position(|p| p.id == id) {
            Some(pos) => self.pending.remove(pos),
            None => Pending99 { id, ..Pending99::default() },
        };
        for (key, value) in pairs() {
            entry.options.apply(key, value);
        }

        // Icons and other kinds not handled still carry `d`, so only their payload
        // is passed over.
        let text = match part {
            b"title" => Some(&mut entry.title),
            b"body" => Some(&mut entry.body),
            b"buttons" => Some(&mut entry.buttons),
            _ => None,
        };
        if let Some(text) = text {
            let payload = join_osc_params(&params[2.min(params.len())..]);
            let payload = if base64_encoded {
                decode_base64(&payload).unwrap_or_default()
            } else {
                payload
            };
            let room = Self::MAX_TEXT_BYTES.saturating_sub(text.len());
            text.extend_from_slice(&payload[..payload.len().min(room)]);
        }

        if !done {
            if self.pending.len() >= Self::MAX_PENDING {
                self.pending.remove(0);
            }
            self.pending.push(entry);
            return None;
        }

        let buttons = String::from_utf8_lossy(&entry.buttons)
            .split(Self::BUTTON_SEPARATOR)
            .filter(|label| !label.is_empty())
            .take(Self::MAX_BUTTONS)
            .map(str::to_string)
            .collect();
        let options = entry.options;
        self.notify(TerminalNotification {
            title: Some(String::from_utf8_lossy(&entry.title).into_owned()),
            body: String::from_utf8_lossy(&entry.body).into_owned(),
            // `0` is what "no id" is reported as, so it names nothing.
            id: Some(entry.id).filter(|id| !id.is_empty() && id != "0"),
            buttons,
            report_activation: options.report_activation,
            focus_on_activation: options.focus_on_activation,
            report_close: options.report_close,
            only_unfocused: options.only_unfocused,
            silent: options.silent,
            expires_after: options.expires_after,
        })
    }

    /// `OSC 1337 ; RequestAttention=value`.
    pub(crate) fn osc_1337(&mut self, params: &[&[u8]]) {
        let Some(value) = params.get(1).and_then(|p| p.strip_prefix(b"RequestAttention=")) else {
            return;
        };
        let request = match value {
            b"yes" => AttentionRequest::UntilSeen,
            b"once" | b"fireworks" => AttentionRequest::Once,
            b"no" => AttentionRequest::Cancel,
            _ => return,
        };
        self.push(TerminalSignal::Attention(request));
    }

    /// `OSC 133 ; A|B|C|D`, a shell's marks around its prompts and commands.
    pub(crate) fn osc_133(&mut self, params: &[&[u8]]) {
        match params.get(1).and_then(|p| p.first()) {
            // A prompt: whatever ran is over, with or without a `D`.
            Some(b'A') => {
                self.set_progress(None);
                self.command_started = None;
            }
            Some(b'C') => self.command_started = Some(Instant::now()),
            Some(b'D') => {
                if let Some(started) = self.command_started.take() {
                    let exit_code = params
                        .get(2)
                        .and_then(|p| std::str::from_utf8(p).ok())
                        .and_then(|p| p.parse().ok());
                    self.push(TerminalSignal::CommandFinished {
                        exit_code,
                        elapsed: started.elapsed(),
                    });
                }
            }
            _ => {}
        }
    }
}

fn parse_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

/// Keeps only the characters an id may have. Ids are written back to the program,
/// so anything else could be used to inject input.
fn sanitize_id(raw: &[u8], max_len: usize) -> String {
    raw.iter()
        .filter(|&&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'.'))
        .take(max_len)
        .map(|&b| char::from(b))
        .collect()
}

fn id_or_zero(id: &str) -> &str {
    if id.is_empty() { "0" } else { id }
}

/// The sequence telling a program its notification was activated: the whole
/// notification, or its `button` counted from 1.
pub fn activation_report(id: Option<&str>, button: Option<u32>) -> Vec<u8> {
    let id = id.unwrap_or("0");
    match button {
        Some(button) => format!("\x1b]99;i={id};{button}\x1b\\").into_bytes(),
        None => format!("\x1b]99;i={id};\x1b\\").into_bytes(),
    }
}

/// The sequence telling a program its notification closed. `untracked` says this
/// platform will not be able to tell.
pub fn close_report(id: Option<&str>, untracked: bool) -> Vec<u8> {
    let id = id.unwrap_or("0");
    let payload = if untracked { "untracked" } else { "" };
    format!("\x1b]99;i={id}:p=close;{payload}\x1b\\").into_bytes()
}

/// The answer to `OSC 99 ; p=alive`.
pub fn alive_report(query_id: &str, alive: &[&str]) -> Vec<u8> {
    format!("\x1b]99;i={query_id}:p=alive;{}\x1b\\", alive.join(",")).into_bytes()
}

/// Rejoins OSC parameters split on `;` by `vte` so embedded semicolons in notification
/// text are preserved verbatim.
fn join_osc_params(parts: &[&[u8]]) -> Vec<u8> {
    parts.join(&b';')
}

/// Decodes standard base64 bytes (ignoring ASCII whitespace) without external dependencies.
pub(super) fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;

    for &b in input {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }

    Some(out)
}

#[cfg(test)]
mod tests;
