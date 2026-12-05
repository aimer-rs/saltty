//! Terminal mode flags controlled by DECSET/DECRST and standard SM/RM sequences.

/// Visual cursor shape set via DECSCUSR (`CSI Ps SP q`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Beam,
}

/// Mouse tracking mode enabled by the running application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseMode {
    #[default]
    None,
    /// X10 compatibility mode (`?9`).
    X10,
    /// Normal press/release tracking (`?1000`).
    Normal,
    /// Press, release, and drag-while-pressed tracking (`?1002`).
    ButtonEvent,
    /// All motion tracking (`?1003`).
    AnyEvent,
}

/// Wire encoding for mouse reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseEncoding {
    #[default]
    Default,
    Utf8,
    /// SGR 1006 extended mouse coordinates (`?1006`).
    Sgr,
}

/// Active terminal modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermModes {
    /// DECAWM (`?7`): wrap cursor to next line at right margin.
    pub auto_wrap: bool,
    /// DECOM (`?6`): cursor addressing relative to scroll region.
    pub origin_mode: bool,
    /// DECTCEM (`?25`): whether the cursor is visible.
    pub cursor_visible: bool,
    /// Visual cursor shape.
    pub cursor_shape: CursorShape,
    /// DECCKM (`?1`): send SS3 (`\x1bOA`) instead of CSI (`\x1b[A`) for arrow keys.
    pub application_cursor_keys: bool,
    /// DECKPAM/DECKPNM: application keypad mode.
    pub application_keypad: bool,
    /// Bracketed paste mode (`?2004`).
    pub bracketed_paste: bool,
    /// Focus in/out reporting (`?1004`).
    pub focus_events: bool,
    /// Synchronized output mode (`?2026`).
    pub synchronized_output: bool,
    /// LNM (`20`): LF also performs CR.
    pub linefeed_new_line: bool,
    /// IRM (`4`): insert characters instead of overwriting.
    pub insert_mode: bool,
    /// Whether the alternate screen buffer (`?47`, `?1047`, `?1049`) is active.
    pub alt_screen: bool,
    /// Alternate scroll mode (`?1007`): translate wheel events into Up/Down keys on alt screen
    /// when mouse reporting is off (enabled by default like xterm/iTerm2/Ghostty).
    pub alternate_scroll: bool,
    /// Mouse event tracking level.
    pub mouse_mode: MouseMode,
    /// Mouse coordinate wire encoding.
    pub mouse_encoding: MouseEncoding,
    /// Active Kitty keyboard protocol flags (`CSI > Ps u` / `CSI ? u`).
    pub kitty_keyboard_flags: u8,
}

impl Default for TermModes {
    fn default() -> Self {
        Self {
            auto_wrap: true,
            origin_mode: false,
            cursor_visible: true,
            cursor_shape: CursorShape::Block,
            application_cursor_keys: false,
            application_keypad: false,
            bracketed_paste: false,
            focus_events: false,
            synchronized_output: false,
            linefeed_new_line: false,
            insert_mode: false,
            alt_screen: false,
            alternate_scroll: true,
            mouse_mode: MouseMode::None,
            mouse_encoding: MouseEncoding::Default,
            kitty_keyboard_flags: 0,
        }
    }
}
