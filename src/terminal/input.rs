//! Encodes keyboard, paste, and mouse events into VT/ANSI byte sequences.

use std::io::Write;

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
}

/// Mouse event phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Drag,
}

/// Encodes a key press into the byte sequence to send to the PTY.
pub fn encode_key(key: TermKey, mods: Modifiers, modes: &TermModes) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    let m = mods.xterm_param();

    match key {
        TermKey::Enter => {
            if mods.alt {
                out.push(0x1B);
            }
            out.push(b'\r');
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
            if action == MouseAction::Drag {
                return None;
            }
        }
        MouseMode::ButtonEvent | MouseMode::AnyEvent => {}
    }

    let mut cb: u8 = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };

    if action == MouseAction::Drag {
        cb |= 32;
    }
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
    }
}
