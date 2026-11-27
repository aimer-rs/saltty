//! Encodes keyboard, paste, and mouse events into VT/ANSI byte sequences.

use std::io::Write;
use std::path::Path;

use super::modes::{MouseEncoding, MouseMode, TermModes};

/// Keyboard modifier state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };

    /// Returns `true` if any modifier is active.
    #[inline]
    pub const fn any(self) -> bool {
        self.shift || self.ctrl || self.alt || self.meta
    }

    /// Computes the xterm modifier parameter (`1 + shift(1) + alt(2) + ctrl(4)`).
    #[inline]
    pub const fn xterm_param(self) -> u8 {
        let mut bits = 0u8;
        if self.shift {
            bits |= 1;
        }
        if self.alt {
            bits |= 2;
        }
        if self.ctrl {
            bits |= 4;
        }
        bits + 1
    }
}

/// Framework-agnostic key representation for terminal input encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermKey {
    Char(char),
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    F(u8),
}

/// Mouse button or scroll wheel direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    /// No button held (used for hover motion in `MouseMode::AnyEvent` / `?1003`).
    None,
}

/// Mouse event phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    /// Pointer motion while a button is held (`?1002` / `?1003`).
    Drag,
    /// Pointer motion with no button held (`?1003` only).
    Move,
}

/// Encodes a key press into the byte sequence to send to the PTY.
pub fn encode_key(key: TermKey, mods: Modifiers, modes: &TermModes) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    let m = mods.xterm_param();

    match key {
        TermKey::Enter => {
            if mods.shift || mods.ctrl || (modes.kitty_keyboard_flags != 0 && mods.any()) {
                let _ = write!(out, "\x1b[13;{m}u");
            } else if mods.alt {
                out.push(0x1B);
                out.push(b'\r');
            } else {
                out.push(b'\r');
            }
        }
        TermKey::Backspace => {
            if mods.alt {
                out.push(0x1B);
            }
            if mods.ctrl {
                out.push(0x08);
            } else {
                out.push(0x7F);
            }
        }
        TermKey::Tab => {
            if mods.shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        TermKey::Escape => out.push(0x1B),
        TermKey::Up => encode_cursor_key(&mut out, b'A', m, modes.application_cursor_keys),
        TermKey::Down => encode_cursor_key(&mut out, b'B', m, modes.application_cursor_keys),
        TermKey::Right => encode_cursor_key(&mut out, b'C', m, modes.application_cursor_keys),
        TermKey::Left => encode_cursor_key(&mut out, b'D', m, modes.application_cursor_keys),
        TermKey::Home => encode_cursor_key(&mut out, b'H', m, modes.application_cursor_keys),
        TermKey::End => encode_cursor_key(&mut out, b'F', m, modes.application_cursor_keys),
        TermKey::Insert => encode_tilde_key(&mut out, 2, m),
        TermKey::Delete => encode_tilde_key(&mut out, 3, m),
        TermKey::PageUp => encode_tilde_key(&mut out, 5, m),
        TermKey::PageDown => encode_tilde_key(&mut out, 6, m),
        TermKey::F(n) => encode_function_key(&mut out, n, m),
        TermKey::Char(c) => {
            if mods.ctrl {
                if let Some(ctrl_byte) = ctrl_char_byte(c) {
                    if mods.alt {
                        out.push(0x1B);
                    }
                    out.push(ctrl_byte);
                    return out;
                }
            }
            if mods.alt {
                out.push(0x1B);
            }
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }

    out
}

/// Formats dropped filesystem paths for pasting into a shell prompt.
///
/// Paths containing whitespace or shell metacharacters are quoted safely; multiple paths are
/// space-separated with a trailing space so the user can immediately continue typing.
pub fn format_dropped_paths<P: AsRef<Path>>(paths: &[P]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for (idx, path) in paths.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let raw = path.as_ref().to_string_lossy();
        push_shell_escaped_path(&mut out, &raw);
    }
    out.push(' ');
    out
}

fn push_shell_escaped_path(out: &mut String, s: &str) {
    if s.is_empty() {
        out.push_str("''");
        return;
    }
    let needs_quoting = s.bytes().any(|b| {
        !(b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'@' | b'+' | b'=' | b'~'))
    });
    if !needs_quoting {
        out.push_str(s);
        return;
    }
    #[cfg(windows)]
    {
        out.push('"');
        for ch in s.chars() {
            if ch == '"' {
                out.push_str("\\\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
    }
    #[cfg(not(windows))]
    {
        out.push('\'');
        for ch in s.chars() {
            if ch == '\'' {
                out.push_str("'\\''");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
    }
}

/// Encodes pasted text, wrapping with bracketed paste delimiters when enabled.
///
/// Embedded `\x1b[201~` sequences are stripped when bracketed paste is active so untrusted
/// clipboard content cannot prematurely terminate paste mode.
pub fn encode_paste(text: &str, modes: &TermModes) -> Vec<u8> {
    if !modes.bracketed_paste {
        return text.as_bytes().to_vec();
    }
    let sanitized = text.replace("\x1b[201~", "");
    let mut out = Vec::with_capacity(sanitized.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(sanitized.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

/// Encodes a mouse event if the terminal's current mouse mode requests it.
///
/// `row` and `col` are 0-based cell coordinates on the active screen.
pub fn encode_mouse(
    button: MouseButton,
    action: MouseAction,
    row: usize,
    col: usize,
    mods: Modifiers,
    modes: &TermModes,
) -> Option<Vec<u8>> {
    match modes.mouse_mode {
        MouseMode::None => return None,
        MouseMode::X10 => {
            if action != MouseAction::Press {
                return None;
            }
        }
        MouseMode::Normal => {
            if matches!(action, MouseAction::Drag | MouseAction::Move) {
                return None;
            }
        }
        MouseMode::ButtonEvent => {
            if action == MouseAction::Move {
                return None;
            }
        }
        MouseMode::AnyEvent => {}
    }

    let mut cb: u8 = if action == MouseAction::Move {
        // xterm encodes motion with no button held as button 3 + motion flag (32) = 35.
        3 | 32
    } else {
        let base = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            MouseButton::WheelUp => 64,
            MouseButton::WheelDown => 65,
            MouseButton::None => return None,
        };
        if action == MouseAction::Drag {
            base | 32
        } else {
            base
        }
    };

    if mods.shift {
        cb |= 4;
    }
    if mods.alt {
        cb |= 8;
    }
    if mods.ctrl {
        cb |= 16;
    }

    let mut out = Vec::with_capacity(16);
    match modes.mouse_encoding {
        MouseEncoding::Sgr => {
            let suffix = if action == MouseAction::Release
                && !matches!(button, MouseButton::WheelUp | MouseButton::WheelDown)
            {
                'm'
            } else {
                'M'
            };
            let _ = write!(out, "\x1b[<{};{};{}{}", cb, col + 1, row + 1, suffix);
        }
        MouseEncoding::Default | MouseEncoding::Utf8 => {
            if action == MouseAction::Release
                && !matches!(button, MouseButton::WheelUp | MouseButton::WheelDown)
            {
                cb = (cb & !0b11) | 3;
            }
            let x = (col + 1).min(223) as u8;
            let y = (row + 1).min(223) as u8;
            out.extend_from_slice(&[0x1B, b'[', b'M', cb + 32, x + 32, y + 32]);
        }
    }

    Some(out)
}

fn encode_cursor_key(out: &mut Vec<u8>, final_byte: u8, mod_param: u8, app_mode: bool) {
    if mod_param > 1 {
        let _ = write!(out, "\x1b[1;{}{}", mod_param, final_byte as char);
    } else if app_mode {
        out.extend_from_slice(&[0x1B, b'O', final_byte]);
    } else {
        out.extend_from_slice(&[0x1B, b'[', final_byte]);
    }
}

fn encode_tilde_key(out: &mut Vec<u8>, code: u8, mod_param: u8) {
    if mod_param > 1 {
        let _ = write!(out, "\x1b[{};{}~", code, mod_param);
    } else {
        let _ = write!(out, "\x1b[{}~", code);
    }
}

fn encode_function_key(out: &mut Vec<u8>, n: u8, mod_param: u8) {
    match n {
        1..=4 => {
            let suffix = b'P' + (n - 1);
            if mod_param > 1 {
                let _ = write!(out, "\x1b[1;{}{}", mod_param, suffix as char);
            } else {
                out.extend_from_slice(&[0x1B, b'O', suffix]);
            }
        }
        5 => encode_tilde_key(out, 15, mod_param),
        6 => encode_tilde_key(out, 17, mod_param),
        7 => encode_tilde_key(out, 18, mod_param),
        8 => encode_tilde_key(out, 19, mod_param),
        9 => encode_tilde_key(out, 20, mod_param),
        10 => encode_tilde_key(out, 21, mod_param),
        11 => encode_tilde_key(out, 23, mod_param),
        12 => encode_tilde_key(out, 24, mod_param),
        _ => {}
    }
}

fn ctrl_char_byte(c: char) -> Option<u8> {
    match c {
        'a'..='z' => Some((c as u8) - b'a' + 1),
        'A'..='Z' => Some((c as u8) - b'A' + 1),
        '@' | ' ' => Some(0x00),
        '[' => Some(0x1B),
        '\\' => Some(0x1C),
        ']' => Some(0x1D),
        '^' => Some(0x1E),
        '_' => Some(0x1F),
        '?' => Some(0x7F),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_ctrl_and_alt_characters() {
        let modes = TermModes::default();
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        let alt = Modifiers {
            alt: true,
            ..Modifiers::NONE
        };

        assert_eq!(encode_key(TermKey::Char('c'), ctrl, &modes), b"\x03");
        assert_eq!(encode_key(TermKey::Char('C'), ctrl, &modes), b"\x03");
        assert_eq!(encode_key(TermKey::Char('x'), alt, &modes), b"\x1bx");
        assert_eq!(encode_key(TermKey::Char('中'), Modifiers::NONE, &modes), "中".as_bytes());
    }

    #[test]
    fn encodes_shift_enter_as_csi_u_and_plain_enter_as_cr() {
        let modes = TermModes::default();
        let shift = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        assert_eq!(encode_key(TermKey::Enter, Modifiers::NONE, &modes), b"\r");
        assert_eq!(encode_key(TermKey::Enter, shift, &modes), b"\x1b[13;2u");
    }

    #[cfg(not(windows))]
    #[test]
    fn formats_dropped_paths_with_shell_escaping() {
        assert_eq!(format_dropped_paths::<&str>(&[]), "");
        assert_eq!(format_dropped_paths(&["/tmp/foo.rs"]), "/tmp/foo.rs ");
        assert_eq!(
            format_dropped_paths(&["/tmp/My File (1).png"]),
            "'/tmp/My File (1).png' "
        );
        assert_eq!(
            format_dropped_paths(&["/tmp/it's.txt", "/tmp/a.rs"]),
            "'/tmp/it'\\''s.txt' /tmp/a.rs "
        );
    }

    #[test]
    fn encodes_arrows_in_normal_app_and_modified_modes() {
        let mut modes = TermModes::default();
        assert_eq!(encode_key(TermKey::Up, Modifiers::NONE, &modes), b"\x1b[A");

        modes.application_cursor_keys = true;
        assert_eq!(encode_key(TermKey::Up, Modifiers::NONE, &modes), b"\x1bOA");

        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        assert_eq!(encode_key(TermKey::Right, ctrl, &modes), b"\x1b[1;5C");
    }

    #[test]
    fn encodes_bracketed_paste_and_sanitizes_end_marker() {
        let mut modes = TermModes::default();
        assert_eq!(encode_paste("hello", &modes), b"hello");

        modes.bracketed_paste = true;
        assert_eq!(
            encode_paste("hi\x1b[201~evil", &modes),
            b"\x1b[200~hievil\x1b[201~"
        );
    }

    #[test]
    fn encodes_sgr_mouse_events() {
        let mut modes = TermModes::default();
        assert_eq!(
            encode_mouse(MouseButton::Left, MouseAction::Press, 0, 0, Modifiers::NONE, &modes),
            None
        );

        modes.mouse_mode = MouseMode::Normal;
        modes.mouse_encoding = MouseEncoding::Sgr;
        assert_eq!(
            encode_mouse(MouseButton::Left, MouseAction::Press, 4, 9, Modifiers::NONE, &modes),
            Some(b"\x1b[<0;10;5M".to_vec())
        );
        assert_eq!(
            encode_mouse(MouseButton::Left, MouseAction::Release, 4, 9, Modifiers::NONE, &modes),
            Some(b"\x1b[<0;10;5m".to_vec())
        );
        assert_eq!(
            encode_mouse(MouseButton::Left, MouseAction::Drag, 4, 9, Modifiers::NONE, &modes),
            None
        );
        assert_eq!(
            encode_mouse(MouseButton::None, MouseAction::Move, 4, 9, Modifiers::NONE, &modes),
            None
        );

        // ButtonEvent (?1002): reports drag while pressed, ignores no-button hover.
        modes.mouse_mode = MouseMode::ButtonEvent;
        assert_eq!(
            encode_mouse(MouseButton::Left, MouseAction::Drag, 4, 9, Modifiers::NONE, &modes),
            Some(b"\x1b[<32;10;5M".to_vec())
        );
        assert_eq!(
            encode_mouse(MouseButton::Middle, MouseAction::Drag, 4, 9, Modifiers::NONE, &modes),
            Some(b"\x1b[<33;10;5M".to_vec())
        );
        assert_eq!(
            encode_mouse(MouseButton::Right, MouseAction::Drag, 4, 9, Modifiers::NONE, &modes),
            Some(b"\x1b[<34;10;5M".to_vec())
        );
        assert_eq!(
            encode_mouse(MouseButton::None, MouseAction::Move, 4, 9, Modifiers::NONE, &modes),
            None
        );
        assert_eq!(
            encode_mouse(MouseButton::None, MouseAction::Press, 4, 9, Modifiers::NONE, &modes),
            None
        );

        // AnyEvent (?1003): reports both drag and no-button hover (cb = 35 + modifiers).
        modes.mouse_mode = MouseMode::AnyEvent;
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            encode_mouse(MouseButton::None, MouseAction::Move, 4, 9, Modifiers::NONE, &modes),
            Some(b"\x1b[<35;10;5M".to_vec())
        );
        assert_eq!(
            encode_mouse(MouseButton::None, MouseAction::Move, 4, 9, ctrl, &modes),
            Some(b"\x1b[<51;10;5M".to_vec())
        );

        // Default encoding for hover motion uses button 3 + motion (35) + 32 = 67 ('C').
        modes.mouse_encoding = MouseEncoding::Default;
        assert_eq!(
            encode_mouse(MouseButton::None, MouseAction::Move, 4, 9, Modifiers::NONE, &modes),
            Some(vec![0x1B, b'[', b'M', 35 + 32, 10 + 32, 5 + 32])
        );
    }
}
