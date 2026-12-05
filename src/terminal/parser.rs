//! VT/ANSI state machine adapter (`vte::Perform` implementation).

use std::io::Write;
use vte::Params;

use super::cell::{CellFlags, CellStyle, TermColor};
use super::grid::Grid;
use super::modes::{CursorShape, MouseEncoding, MouseMode, TermModes};

/// Desktop notification emitted by a terminal process via OSC 9, OSC 777, or OSC 99.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalNotification {
    /// Optional notification title (falls back to the tab title or app name when `None`).
    pub title: Option<String>,
    /// Notification body text.
    pub body: String,
}

/// Out-of-band events emitted by the terminal stream for the host (window/Refractor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    /// Window or tab title updated via OSC 0 or OSC 2.
    TitleChanged(String),
    /// Current working directory updated via OSC 7.
    CwdChanged(String),
    /// Clipboard write requested via OSC 52.
    ClipboardSet(String),
    /// Desktop notification emitted via OSC 9, OSC 777, or OSC 99.
    Notification(TerminalNotification),
    /// Audible/visual bell (`BEL`, `0x07`).
    Bell,
}

struct PendingOsc99 {
    id: String,
    title: String,
    body: String,
}

/// Internal mutable state driven by `vte::Parser`.
pub(crate) struct TerminalState {
    pub(crate) primary: Grid,
    pub(crate) alt: Grid,
    pub(crate) modes: TermModes,
    pub(crate) style: CellStyle,
    pub(crate) title: String,
    pub(crate) title_version: u64,
    pub(crate) cwd: Option<String>,
    pub(crate) active_hyperlink: Option<String>,
    pub(crate) active_hyperlink_id: u32,
    pub(crate) hyperlinks: Vec<String>,
    pub(crate) kitty_keyboard_stack: Vec<u8>,
    pub(crate) replies: Vec<u8>,
    pub(crate) events: Vec<TerminalEvent>,
    pub(crate) notifications: Vec<TerminalNotification>,
    pub(crate) notification_version: u64,
    osc99_pending: Vec<PendingOsc99>,
}

impl TerminalState {
    pub(crate) fn new(rows: usize, cols: usize, max_scrollback: usize) -> Self {
        Self {
            primary: Grid::new(rows, cols, max_scrollback),
            alt: Grid::new(rows, cols, 0),
            modes: TermModes::default(),
            style: CellStyle::DEFAULT,
            title: String::new(),
            title_version: 0,
            cwd: None,
            active_hyperlink: None,
            active_hyperlink_id: 0,
            hyperlinks: Vec::new(),
            kitty_keyboard_stack: Vec::new(),
            replies: Vec::new(),
            events: Vec::new(),
            notifications: Vec::new(),
            notification_version: 0,
            osc99_pending: Vec::new(),
        }
    }

    pub(crate) fn hyperlink_uri(&self, id: u32) -> Option<&str> {
        if id == 0 {
            return None;
        }
        self.hyperlinks.get((id - 1) as usize).map(String::as_str)
    }

    fn intern_hyperlink(&mut self, uri: String) -> u32 {
        if let Some(pos) = self.hyperlinks.iter().position(|u| *u == uri) {
            return (pos + 1) as u32;
        }
        self.hyperlinks.push(uri);
        self.hyperlinks.len() as u32
    }

    #[inline]
    pub(crate) fn active_grid(&self) -> &Grid {
        if self.modes.alt_screen {
            &self.alt
        } else {
            &self.primary
        }
    }

    #[inline]
    pub(crate) fn active_grid_mut(&mut self) -> &mut Grid {
        if self.modes.alt_screen {
            &mut self.alt
        } else {
            &mut self.primary
        }
    }

    fn push_notification(&mut self, title: Option<String>, body: String) {
        let title = title.filter(|t| !t.is_empty());
        if title.is_none() && body.is_empty() {
            return;
        }
        let notif = TerminalNotification { title, body };
        self.notifications.push(notif.clone());
        self.notification_version = self.notification_version.wrapping_add(1);
        self.events.push(TerminalEvent::Notification(notif));
    }

    fn handle_osc_99(&mut self, params: &[&[u8]]) {
        let meta = params.get(1).copied().unwrap_or(b"");
        let raw_payload = join_osc_params(&params[2.min(params.len())..]);

        let mut id = String::new();
        let mut done = true;
        let mut part = "title";
        let mut base64_encoded = false;

        for pair in meta.split(|&b| b == b':') {
            if let Some(eq) = pair.iter().position(|&b| b == b'=') {
                let key = &pair[..eq];
                let val = &pair[eq + 1..];
                match key {
                    b"i" => id = String::from_utf8_lossy(val).into_owned(),
                    b"d" => done = val != b"0",
                    b"p" => {
                        part = match val {
                            b"body" => "body",
                            b"title" => "title",
                            _ => "other",
                        };
                    }
                    b"e" => base64_encoded = val == b"1",
                    _ => {}
                }
            }
        }

        if part == "other" {
            return;
        }

        let text = if base64_encoded {
            match decode_base64(&raw_payload) {
                Some(decoded) => String::from_utf8_lossy(&decoded).into_owned(),
                None => return,
            }
        } else {
            String::from_utf8_lossy(&raw_payload).into_owned()
        };

        let existing_pos = self.osc99_pending.iter().position(|p| p.id == id);
        let mut entry = if let Some(pos) = existing_pos {
            self.osc99_pending.swap_remove(pos)
        } else {
            PendingOsc99 {
                id,
                title: String::new(),
                body: String::new(),
            }
        };

        match part {
            "body" => entry.body.push_str(&text),
            _ => entry.title.push_str(&text),
        }

        if done {
            self.push_notification(Some(entry.title), entry.body);
        } else {
            // Cap buffered incomplete multi-chunk notifications to bound memory.
            if self.osc99_pending.len() >= 16 {
                self.osc99_pending.remove(0);
            }
            self.osc99_pending.push(entry);
        }
    }

    fn reset(&mut self) {
        self.primary.reset();
        self.alt.reset();
        self.modes = TermModes::default();
        self.style = CellStyle::DEFAULT;
        self.kitty_keyboard_stack.clear();
    }

    fn enter_alt_screen(&mut self, save_cursor: bool, clear: bool) {
        if save_cursor {
            let style = self.style;
            let origin = self.modes.origin_mode;
            self.primary.save_cursor(style, origin);
        }
        if !self.modes.alt_screen {
            self.modes.alt_screen = true;
            if clear {
                self.alt.reset();
            } else {
                self.alt.mark_all_dirty();
            }
        }
    }

    fn leave_alt_screen(&mut self, restore_cursor: bool) {
        if self.modes.alt_screen {
            self.modes.alt_screen = false;
            self.primary.mark_all_dirty();
        }
        if restore_cursor {
            if let Some((style, origin)) = self.primary.restore_cursor() {
                self.style = style;
                self.modes.origin_mode = origin;
            }
        }
    }

    fn set_private_mode(&mut self, mode: u16, enabled: bool) {
        match mode {
            1 => self.modes.application_cursor_keys = enabled,
            6 => {
                self.modes.origin_mode = enabled;
                self.active_grid_mut().move_cursor_to(0, 0, enabled);
            }
            7 => self.modes.auto_wrap = enabled,
            9 => {
                self.modes.mouse_mode = if enabled {
                    MouseMode::X10
                } else {
                    MouseMode::None
                };
            }
            25 => self.modes.cursor_visible = enabled,
            47 => {
                if enabled {
                    self.enter_alt_screen(false, false);
                } else {
                    self.leave_alt_screen(false);
                }
            }
            1000 => {
                self.modes.mouse_mode = if enabled {
                    MouseMode::Normal
                } else {
                    MouseMode::None
                };
            }
            1002 => {
                self.modes.mouse_mode = if enabled {
                    MouseMode::ButtonEvent
                } else {
                    MouseMode::None
                };
            }
            1003 => {
                self.modes.mouse_mode = if enabled {
                    MouseMode::AnyEvent
                } else {
                    MouseMode::None
                };
            }
            1004 => self.modes.focus_events = enabled,
            1005 => {
                self.modes.mouse_encoding = if enabled {
                    MouseEncoding::Utf8
                } else {
                    MouseEncoding::Default
                };
            }
            1006 => {
                self.modes.mouse_encoding = if enabled {
                    MouseEncoding::Sgr
                } else {
                    MouseEncoding::Default
                };
            }
            1007 => self.modes.alternate_scroll = enabled,
            1047 => {
                if enabled {
                    self.enter_alt_screen(false, true);
                } else {
                    self.leave_alt_screen(false);
                }
            }
            1048 => {
                if enabled {
                    let style = self.style;
                    let origin = self.modes.origin_mode;
                    self.active_grid_mut().save_cursor(style, origin);
                } else if let Some((style, origin)) = self.active_grid_mut().restore_cursor() {
                    self.style = style;
                    self.modes.origin_mode = origin;
                }
            }
            1049 => {
                if enabled {
                    self.enter_alt_screen(true, true);
                } else {
                    self.leave_alt_screen(true);
                }
            }
            2004 => self.modes.bracketed_paste = enabled,
            2026 => self.modes.synchronized_output = enabled,
            _ => {}
        }
    }

    fn set_ansi_mode(&mut self, mode: u16, enabled: bool) {
        match mode {
            4 => self.modes.insert_mode = enabled,
            20 => self.modes.linefeed_new_line = enabled,
            _ => {}
        }
    }

    fn handle_sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.style = CellStyle::DEFAULT;
            return;
        }

        let mut iter = params.iter();
        while let Some(sub) = iter.next() {
            let code = sub.first().copied().unwrap_or(0);
            match code {
                0 => self.style = CellStyle::DEFAULT,
                1 => self.style.flags.insert(CellFlags::BOLD),
                2 => self.style.flags.insert(CellFlags::DIM),
                3 => self.style.flags.insert(CellFlags::ITALIC),
                4 => {
                    // Handle colon subparameter `4:0` (off), `4:2` (double), `4:1..5` (underline).
                    match sub.get(1).copied() {
                        Some(0) => {
                            self.style.flags.remove(CellFlags::UNDERLINE);
                            self.style.flags.remove(CellFlags::DOUBLE_UNDERLINE);
                        }
                        Some(2) => {
                            self.style.flags.remove(CellFlags::UNDERLINE);
                            self.style.flags.insert(CellFlags::DOUBLE_UNDERLINE);
                        }
                        _ => {
                            self.style.flags.remove(CellFlags::DOUBLE_UNDERLINE);
                            self.style.flags.insert(CellFlags::UNDERLINE);
                        }
                    }
                }
                5 | 6 => self.style.flags.insert(CellFlags::BLINK),
                7 => self.style.flags.insert(CellFlags::INVERSE),
                8 => self.style.flags.insert(CellFlags::HIDDEN),
                9 => self.style.flags.insert(CellFlags::STRIKETHROUGH),
                21 => {
                    self.style.flags.remove(CellFlags::UNDERLINE);
                    self.style.flags.insert(CellFlags::DOUBLE_UNDERLINE);
                }
                22 => {
                    self.style.flags.remove(CellFlags::BOLD);
                    self.style.flags.remove(CellFlags::DIM);
                }
                23 => self.style.flags.remove(CellFlags::ITALIC),
                24 => {
                    self.style.flags.remove(CellFlags::UNDERLINE);
                    self.style.flags.remove(CellFlags::DOUBLE_UNDERLINE);
                }
                25 => self.style.flags.remove(CellFlags::BLINK),
                27 => self.style.flags.remove(CellFlags::INVERSE),
                28 => self.style.flags.remove(CellFlags::HIDDEN),
                29 => self.style.flags.remove(CellFlags::STRIKETHROUGH),
                30..=37 => self.style.fg = TermColor::Indexed((code - 30) as u8),
                38 => {
                    if let Some(color) = parse_extended_color(sub, &mut iter) {
                        self.style.fg = color;
                    }
                }
                39 => self.style.fg = TermColor::Default,
                40..=47 => self.style.bg = TermColor::Indexed((code - 40) as u8),
                48 => {
                    if let Some(color) = parse_extended_color(sub, &mut iter) {
                        self.style.bg = color;
                    }
                }
                49 => self.style.bg = TermColor::Default,
                90..=97 => self.style.fg = TermColor::Indexed((code - 90 + 8) as u8),
                100..=107 => self.style.bg = TermColor::Indexed((code - 100 + 8) as u8),
                _ => {}
            }
        }
    }
}

/// Parses 256-color (`38;5;n` / `38:5:n`) or 24-bit RGB (`38;2;r;g;b` / `38:2::r:g:b`) SGR color.
fn parse_extended_color<'a>(
    sub: &[u16],
    iter: &mut vte::ParamsIter<'a>,
) -> Option<TermColor> {
    if sub.len() > 1 {
        // Colon-separated subparameters: `38:5:idx` or `38:2:cs:r:g:b` or `38:2:r:g:b`.
        return match sub[1] {
            5 => sub.get(2).map(|&idx| TermColor::Indexed(idx.min(255) as u8)),
            2 => {
                if sub.len() >= 6 {
                    Some(TermColor::Rgb {
                        r: sub[3].min(255) as u8,
                        g: sub[4].min(255) as u8,
                        b: sub[5].min(255) as u8,
                    })
                } else if sub.len() >= 5 {
                    Some(TermColor::Rgb {
                        r: sub[2].min(255) as u8,
                        g: sub[3].min(255) as u8,
                        b: sub[4].min(255) as u8,
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
    }

    // Semicolon-separated parameters: `38;5;idx` or `38;2;r;g;b`.
    let kind = iter.next()?.first().copied().unwrap_or(0);
    match kind {
        5 => {
            let idx = iter.next()?.first().copied().unwrap_or(0);
            Some(TermColor::Indexed(idx.min(255) as u8))
        }
        2 => {
            let r = iter.next()?.first().copied().unwrap_or(0).min(255) as u8;
            let g = iter.next()?.first().copied().unwrap_or(0).min(255) as u8;
            let b = iter.next()?.first().copied().unwrap_or(0).min(255) as u8;
            Some(TermColor::Rgb { r, g, b })
        }
        _ => None,
    }
}

fn param_or(params: &Params, idx: usize, default: usize) -> usize {
    params
        .iter()
        .nth(idx)
        .and_then(|s| s.first().copied())
        .map(|v| if v == 0 { default } else { v as usize })
        .unwrap_or(default)
}

fn param_raw(params: &Params, idx: usize, default: u16) -> u16 {
    params
        .iter()
        .nth(idx)
        .and_then(|s| s.first().copied())
        .unwrap_or(default)
}

impl vte::Perform for TerminalState {
    fn print(&mut self, c: char) {
        let style = self.style;
        let hyperlink = self.active_hyperlink_id;
        let auto_wrap = self.modes.auto_wrap;
        let insert_mode = self.modes.insert_mode;
        let record_scrollback = !self.modes.alt_screen;
        self.active_grid_mut()
            .put_char(c, style, hyperlink, auto_wrap, insert_mode, record_scrollback);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.events.push(TerminalEvent::Bell),
            0x08 => self.active_grid_mut().move_cursor_left(1),
            0x09 => self.active_grid_mut().tab_forward(1),
            0x0A..=0x0C => {
                let record_scrollback = !self.modes.alt_screen;
                let style = self.style;
                let newline = self.modes.linefeed_new_line;
                let grid = self.active_grid_mut();
                grid.linefeed(record_scrollback, style);
                if newline {
                    grid.cursor.col = 0;
                    grid.cursor.pending_wrap = false;
                }
            }
            0x0D => {
                let grid = self.active_grid_mut();
                grid.cursor.col = 0;
                grid.cursor.pending_wrap = false;
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }

        let private = intermediates.first().copied();
        match (private, action) {
            (None, 'A') => self.active_grid_mut().move_cursor_up(param_or(params, 0, 1)),
            (None, 'B') | (None, 'e') => {
                self.active_grid_mut().move_cursor_down(param_or(params, 0, 1));
            }
            (None, 'C') | (None, 'a') => {
                self.active_grid_mut().move_cursor_right(param_or(params, 0, 1));
            }
            (None, 'D') => {
                self.active_grid_mut().move_cursor_left(param_or(params, 0, 1));
            }
            (None, 'E') => {
                let n = param_or(params, 0, 1);
                let grid = self.active_grid_mut();
                grid.move_cursor_down(n);
                grid.cursor.col = 0;
            }
            (None, 'F') => {
                let n = param_or(params, 0, 1);
                let grid = self.active_grid_mut();
                grid.move_cursor_up(n);
                grid.cursor.col = 0;
            }
            (None, 'G') | (None, '`') => {
                let col = param_or(params, 0, 1).saturating_sub(1);
                let grid = self.active_grid_mut();
                grid.cursor.col = col.min(grid.cols - 1);
                grid.cursor.pending_wrap = false;
            }
            (None, 'd') => {
                let row = param_or(params, 0, 1).saturating_sub(1);
                let origin = self.modes.origin_mode;
                let col = self.active_grid().cursor.col;
                self.active_grid_mut().move_cursor_to(row, col, origin);
            }
            (None, 'H') | (None, 'f') => {
                let row = param_or(params, 0, 1).saturating_sub(1);
                let col = param_or(params, 1, 1).saturating_sub(1);
                let origin = self.modes.origin_mode;
                self.active_grid_mut().move_cursor_to(row, col, origin);
            }
            (None, 'J') => {
                let mode = param_raw(params, 0, 0);
                let style = self.style;
                self.active_grid_mut().erase_display(mode, style);
            }
            (None, 'K') => {
                let mode = param_raw(params, 0, 0);
                let style = self.style;
                self.active_grid_mut().erase_line(mode, style);
            }
            (None, 'X') => {
                let count = param_or(params, 0, 1);
                let style = self.style;
                self.active_grid_mut().erase_chars(count, style);
            }
            (None, '@') => {
                let count = param_or(params, 0, 1);
                let style = self.style;
                self.active_grid_mut().insert_blank_chars(count, style);
            }
            (None, 'P') => {
                let count = param_or(params, 0, 1);
                let style = self.style;
                self.active_grid_mut().delete_chars(count, style);
            }
            (None, 'L') => {
                let count = param_or(params, 0, 1);
                let style = self.style;
                self.active_grid_mut().insert_lines(count, style);
            }
            (None, 'M') => {
                let count = param_or(params, 0, 1);
                let style = self.style;
                self.active_grid_mut().delete_lines(count, style);
            }
            (None, 'S') => {
                let count = param_or(params, 0, 1);
                let style = self.style;
                let record_scrollback = !self.modes.alt_screen;
                self.active_grid_mut()
                    .scroll_up(count, record_scrollback, style);
            }
            (None, 'T') => {
                let count = param_or(params, 0, 1);
                let style = self.style;
                self.active_grid_mut().scroll_down(count, style);
            }
            (None, 'r') => {
                let rows = self.active_grid().rows;
                let top = param_or(params, 0, 1).saturating_sub(1);
                let bottom = param_or(params, 1, rows).saturating_sub(1);
                let origin = self.modes.origin_mode;
                self.active_grid_mut().set_scroll_region(top, bottom, origin);
            }
            (None, 'I') => self.active_grid_mut().tab_forward(param_or(params, 0, 1)),
            (None, 'Z') => self.active_grid_mut().tab_backward(param_or(params, 0, 1)),
            (None, 'g') => self.active_grid_mut().clear_tab_stop(param_raw(params, 0, 0)),
            (None, 's') => {
                let style = self.style;
                let origin = self.modes.origin_mode;
                self.active_grid_mut().save_cursor(style, origin);
            }
            (None, 'u') => {
                if let Some((style, origin)) = self.active_grid_mut().restore_cursor() {
                    self.style = style;
                    self.modes.origin_mode = origin;
                }
            }
            (Some(b'?'), 'u') => {
                // Kitty keyboard protocol query: reply with current flags.
                let flags = self.modes.kitty_keyboard_flags;
                let _ = write!(self.replies, "\x1b[?{flags}u");
            }
            (Some(b'>'), 'u') => {
                // Kitty keyboard protocol push flags.
                let flags = param_raw(params, 0, 0) as u8;
                if self.kitty_keyboard_stack.len() < 16 {
                    self.kitty_keyboard_stack.push(flags);
                } else if let Some(last) = self.kitty_keyboard_stack.last_mut() {
                    *last = flags;
                }
                self.modes.kitty_keyboard_flags = flags;
            }
            (Some(b'<'), 'u') => {
                // Kitty keyboard protocol pop entries.
                let count = param_or(params, 0, 1);
                let new_len = self.kitty_keyboard_stack.len().saturating_sub(count);
                self.kitty_keyboard_stack.truncate(new_len);
                self.modes.kitty_keyboard_flags =
                    self.kitty_keyboard_stack.last().copied().unwrap_or(0);
            }
            (None, 'm') => self.handle_sgr(params),
            (None, 'h') => {
                for sub in params.iter() {
                    if let Some(&mode) = sub.first() {
                        self.set_ansi_mode(mode, true);
                    }
                }
            }
            (None, 'l') => {
                for sub in params.iter() {
                    if let Some(&mode) = sub.first() {
                        self.set_ansi_mode(mode, false);
                    }
                }
            }
            (Some(b'?'), 'h') => {
                for sub in params.iter() {
                    if let Some(&mode) = sub.first() {
                        self.set_private_mode(mode, true);
                    }
                }
            }
            (Some(b'?'), 'l') => {
                for sub in params.iter() {
                    if let Some(&mode) = sub.first() {
                        self.set_private_mode(mode, false);
                    }
                }
            }
            (Some(b' '), 'q') => {
                // DECSCUSR cursor shape.
                self.modes.cursor_shape = match param_raw(params, 0, 0) {
                    0..=2 => CursorShape::Block,
                    3 | 4 => CursorShape::Underline,
                    5 | 6 => CursorShape::Beam,
                    _ => self.modes.cursor_shape,
                };
            }
            (None, 'n') => match param_raw(params, 0, 0) {
                5 => self.replies.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let cursor = self.active_grid().cursor;
                    let _ = write!(self.replies, "\x1b[{};{}R", cursor.row + 1, cursor.col + 1);
                }
                _ => {}
            },
            (None, 'c') if param_raw(params, 0, 0) == 0 => {
                // Primary Device Attributes (VT220-compatible).
                self.replies.extend_from_slice(b"\x1b[?62;c");
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if ignore || !intermediates.is_empty() {
            return;
        }
        match byte {
            b'7' => {
                let style = self.style;
                let origin = self.modes.origin_mode;
                self.active_grid_mut().save_cursor(style, origin);
            }
            b'8' => {
                if let Some((style, origin)) = self.active_grid_mut().restore_cursor() {
                    self.style = style;
                    self.modes.origin_mode = origin;
                }
            }
            b'D' => {
                let record_scrollback = !self.modes.alt_screen;
                let style = self.style;
                self.active_grid_mut().linefeed(record_scrollback, style);
            }
            b'E' => {
                let record_scrollback = !self.modes.alt_screen;
                let style = self.style;
                let grid = self.active_grid_mut();
                grid.linefeed(record_scrollback, style);
                grid.cursor.col = 0;
                grid.cursor.pending_wrap = false;
            }
            b'H' => self.active_grid_mut().set_tab_stop(),
            b'M' => {
                let style = self.style;
                self.active_grid_mut().reverse_index(style);
            }
            b'c' => self.reset(),
            b'=' => self.modes.application_keypad = true,
            b'>' => self.modes.application_keypad = false,
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let Some(cmd) = params.first() else {
            return;
        };
        match *cmd {
            b"0" | b"2" => {
                if let Some(title_bytes) = params.get(1) {
                    let title = String::from_utf8_lossy(title_bytes).into_owned();
                    if self.title != title {
                        self.title = title.clone();
                        self.title_version = self.title_version.wrapping_add(1);
                    }
                    self.events.push(TerminalEvent::TitleChanged(title));
                }
            }
            b"7" => {
                if let Some(cwd_bytes) = params.get(1) {
                    let cwd = String::from_utf8_lossy(cwd_bytes).into_owned();
                    self.cwd = Some(cwd.clone());
                    self.events.push(TerminalEvent::CwdChanged(cwd));
                }
            }
            b"8" => {
                // OSC 8 ; params ; uri ST — empty URI closes the active hyperlink.
                if let Some(uri_bytes) = params.get(2) {
                    if uri_bytes.is_empty() {
                        self.active_hyperlink = None;
                        self.active_hyperlink_id = 0;
                    } else {
                        let uri = String::from_utf8_lossy(uri_bytes).into_owned();
                        let id = self.intern_hyperlink(uri.clone());
                        self.active_hyperlink = Some(uri);
                        self.active_hyperlink_id = id;
                    }
                }
            }
            b"9" => {
                // OSC 9;4;... is the ConEmu/Ghostty progress bar sequence, not a notification.
                if params.get(1) != Some(&b"4".as_slice()) && params.len() > 1 {
                    let body_bytes = join_osc_params(&params[1..]);
                    let body = String::from_utf8_lossy(&body_bytes).into_owned();
                    self.push_notification(None, body);
                }
            }
            b"52" => {
                // OSC 52 ; selection ; base64 ST
                if let Some(payload) = params.get(2) {
                    if *payload != b"?" {
                        if let Some(decoded) = decode_base64(payload) {
                            let text = String::from_utf8_lossy(&decoded).into_owned();
                            self.events.push(TerminalEvent::ClipboardSet(text));
                        }
                    }
                }
            }
            b"99" => {
                self.handle_osc_99(params);
            }
            b"777" => {
                // OSC 777 ; notify ; title ; body ST
                if params.get(1) == Some(&b"notify".as_slice()) {
                    let title = params
                        .get(2)
                        .map(|b| String::from_utf8_lossy(b).into_owned());
                    let body_bytes = join_osc_params(&params[3.min(params.len())..]);
                    let body = String::from_utf8_lossy(&body_bytes).into_owned();
                    self.push_notification(title, body);
                }
            }
            _ => {}
        }
    }
}

/// Rejoins OSC parameters split on `;` by `vte` so embedded semicolons in notification
/// text are preserved verbatim.
fn join_osc_params(parts: &[&[u8]]) -> Vec<u8> {
    if parts.is_empty() {
        return Vec::new();
    }
    let cap: usize = parts.iter().map(|p| p.len()).sum::<usize>() + parts.len().saturating_sub(1);
    let mut out = Vec::with_capacity(cap);
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            out.push(b';');
        }
        out.extend_from_slice(part);
    }
    out
}

/// Decodes standard base64 bytes (ignoring ASCII whitespace) without external dependencies.
fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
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
