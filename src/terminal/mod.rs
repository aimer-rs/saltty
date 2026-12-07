//! Headless VT/ANSI terminal emulator engine.
//!
//! This module owns the terminal state, screen grid, scrollback history, and VT escape
//! sequence execution without depending on any UI framework or OS PTY layer.

pub mod cell;
pub mod grid;
pub mod input;
pub mod modes;
mod notify;
mod parser;
pub mod path_display;
pub mod search;
pub mod selection;

pub use cell::{Cell, CellFlags, CellStyle, TermColor};
pub use grid::{Cursor, Grid, Row};
pub use input::{
    encode_key, encode_mouse, encode_paste, format_dropped_paths, Modifiers, MouseAction,
    MouseButton, TermKey,
};
pub use modes::{CursorShape, MouseEncoding, MouseMode, TermModes};
pub use notify::{
    AttentionRequest, Progress, ProgressState, TerminalNotification, TerminalSignal,
    activation_report, alive_report, close_report,
};
pub use parser::TerminalEvent;
pub use path_display::{format_path_unix, rewrite_windows_paths_in_str};
pub use search::{SearchMatch, url_at_col};
pub use selection::{GridPos, Selection, SelectionMode, word_bounds_at};

use parser::TerminalState;

/// Default maximum number of scrollback history lines kept on the primary screen.
pub const DEFAULT_SCROLLBACK: usize = 10_000;

/// Headless terminal emulator combining a streaming VT parser with primary/alternate grids.
pub struct Terminal {
    parser: vte::Parser,
    state: TerminalState,
    viewport_offset: usize,
}

impl Terminal {
    /// Creates a new terminal with `rows` by `cols` (clamped to at least 1x1) and default scrollback.
    pub fn new(rows: usize, cols: usize) -> Self {
        Self::with_scrollback(rows, cols, DEFAULT_SCROLLBACK)
    }

    /// Creates a new terminal with an explicit scrollback capacity.
    pub fn with_scrollback(rows: usize, cols: usize, max_scrollback: usize) -> Self {
        Self {
            parser: vte::Parser::new(),
            state: TerminalState::new(rows, cols, max_scrollback),
            viewport_offset: 0,
        }
    }

    /// Feeds raw bytes from a PTY (or test stream) into the terminal parser.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.state, bytes);
    }

    /// Resizes both primary and alternate screen grids to `rows` by `cols`.
    pub fn resize(&mut self, rows: usize, cols: usize) {
        self.state.primary.resize(rows, cols);
        self.state.alt.resize(rows, cols);
        let max_offset = self.scrollback_len();
        self.viewport_offset = self.viewport_offset.min(max_offset);
    }

    /// Active grid row count.
    #[inline]
    pub fn rows(&self) -> usize {
        self.state.active_grid().rows
    }

    /// Active grid column count.
    #[inline]
    pub fn cols(&self) -> usize {
        self.state.active_grid().cols
    }

    /// Current cursor position on the active screen.
    #[inline]
    pub fn cursor(&self) -> Cursor {
        self.state.active_grid().cursor
    }

    /// Current terminal mode flags.
    #[inline]
    pub fn modes(&self) -> &TermModes {
        &self.state.modes
    }

    /// Current window/tab title set via OSC 0/2.
    #[inline]
    pub fn title(&self) -> &str {
        &self.state.title
    }

    /// Display title for tabs and window chrome: returns the active program's `OSC 0/2`
    /// title when set, or falls back to the formatted current working directory (`OSC 7` /
    /// `OSC 9;9`) when idle or when Windows ConPTY has only reported the shell executable path.
    pub fn tab_title(&self) -> String {
        self.tab_title_with_unix_paths(false)
    }

    /// Same as [`Self::tab_title`], optionally rendering Windows path separators (`\`) as
    /// Unix-style forward slashes (`/`) for display only.
    pub fn tab_title_with_unix_paths(&self, unix_paths: bool) -> String {
        let home = std::env::var("USERPROFILE")
            .ok()
            .or_else(|| std::env::var("HOME").ok());
        self.tab_title_with_home(home.as_deref(), unix_paths)
    }

    fn tab_title_with_home(&self, home: Option<&str>, unix_paths: bool) -> String {
        let raw_title = self.state.title.as_str();
        if !raw_title.is_empty() && !is_default_shell_executable_title(raw_title) {
            return if unix_paths {
                rewrite_windows_paths_in_str(raw_title)
            } else {
                raw_title.to_string()
            };
        }
        if let Some(cwd) = self.state.cwd.as_deref() {
            let formatted = format_cwd_for_title(cwd, home);
            if !formatted.is_empty() {
                return if unix_paths {
                    format_path_unix(&formatted)
                } else {
                    formatted
                };
            }
        }
        if unix_paths {
            rewrite_windows_paths_in_str(raw_title)
        } else {
            raw_title.to_string()
        }
    }

    /// Monotonically increasing counter bumped whenever the terminal title or CWD changes.
    #[inline]
    pub fn title_version(&self) -> u64 {
        self.state.title_version
    }

    /// Monotonically increasing counter bumped whenever a [`TerminalSignal`] is queued
    /// or the [progress](Self::progress) changes.
    #[inline]
    pub fn signal_version(&self) -> u64 {
        self.state.notify.version()
    }

    /// The progress the running program reports with `OSC 9 ; 4`, if any.
    #[inline]
    pub fn progress(&self) -> Option<Progress> {
        self.state.notify.progress()
    }

    /// Current working directory reported via OSC 7 or OSC 9;9, if any.
    #[inline]
    pub fn cwd(&self) -> Option<&str> {
        self.state.cwd.as_deref()
    }

    /// Currently active OSC 8 hyperlink URI, if any.
    #[inline]
    pub fn active_hyperlink(&self) -> Option<&str> {
        self.state.active_hyperlink.as_deref()
    }

    /// Maps a visible viewport row (`0..self.rows()`) to an absolute row index
    /// (`0..scrollback_len + rows`) for selection anchoring.
    #[inline]
    pub fn visible_to_abs_row(&self, visible_row: usize) -> usize {
        if self.state.modes.alt_screen {
            return visible_row;
        }
        let sb_len = self.state.primary.scrollback.len();
        let offset = self.viewport_offset.min(sb_len);
        sb_len - offset + visible_row
    }

    /// Extracts the text covered by `selection` from the active grid (and scrollback).
    pub fn extract_selection(&self, selection: &Selection) -> String {
        selection::extract_selection(self.state.active_grid(), selection)
    }

    /// Searches scrollback and active screen for case-insensitive occurrences of `query`.
    pub fn search(&self, query: &str) -> Vec<SearchMatch> {
        search::search_grid(self.state.active_grid(), query)
    }

    /// Scrolls the viewport so `abs_row` is centered on screen (no-op in alternate screen).
    pub fn scroll_to_abs_row(&mut self, abs_row: usize) {
        if self.state.modes.alt_screen {
            return;
        }
        let grid = &self.state.primary;
        let sb_len = grid.scrollback.len();
        let half = grid.rows / 2;
        let desired_top = abs_row.saturating_sub(half);
        let desired_offset = sb_len.saturating_sub(desired_top);
        self.viewport_offset = desired_offset.min(sb_len);
    }

    /// Resolves any clickable hyperlink at `(visible_row, col)`: checks per-cell `OSC 8`
    /// hyperlinks first, then falls back to auto-detected `http://`/`https://` URLs.
    pub fn link_at(&self, visible_row: usize, col: usize) -> Option<String> {
        let row = self.visible_row(visible_row)?;
        let cell = row.cells().get(col)?;
        if cell.hyperlink != 0 {
            if let Some(uri) = self.state.hyperlink_uri(cell.hyperlink) {
                return Some(uri.to_string());
            }
        }
        search::url_at_col(row, col)
    }

    /// Number of lines currently stored in scrollback history.
    #[inline]
    pub fn scrollback_len(&self) -> usize {
        if self.state.modes.alt_screen {
            0
        } else {
            self.state.primary.scrollback.len()
        }
    }

    /// Current scrollback viewport offset from the live bottom (`0` = live screen).
    #[inline]
    pub fn viewport_offset(&self) -> usize {
        self.viewport_offset
    }

    /// Scrolls the viewport by `delta` lines (positive = up into history, negative = down toward live).
    pub fn scroll_viewport(&mut self, delta: isize) {
        let max_offset = self.scrollback_len();
        let next = (self.viewport_offset as isize + delta).clamp(0, max_offset as isize) as usize;
        self.viewport_offset = next;
    }

    /// Resets the viewport to the live bottom of the terminal.
    pub fn reset_viewport(&mut self) {
        self.viewport_offset = 0;
    }

    /// Returns the `row`-th visible row (`0..self.rows()`), accounting for `viewport_offset`.
    pub fn visible_row(&self, row: usize) -> Option<&Row> {
        let grid = self.state.active_grid();
        if row >= grid.rows {
            return None;
        }
        if self.state.modes.alt_screen || self.viewport_offset == 0 {
            return grid.lines.get(row);
        }
        let sb_len = grid.scrollback.len();
        let offset = self.viewport_offset.min(sb_len);
        if row < offset {
            grid.scrollback.get(sb_len - offset + row)
        } else {
            grid.lines.get(row - offset)
        }
    }

    /// Returns the row at absolute scrollback+screen index `abs_row` (`0` = oldest scrollback line).
    pub fn row_at_abs(&self, abs_row: usize) -> Option<&Row> {
        let grid = self.state.active_grid();
        if self.state.modes.alt_screen {
            return grid.lines.get(abs_row);
        }
        let sb_len = grid.scrollback.len();
        if abs_row < sb_len {
            grid.scrollback.get(abs_row)
        } else {
            grid.lines.get(abs_row - sb_len)
        }
    }

    /// Returns the `row`-th live screen row (`0..self.rows()`), ignoring `viewport_offset`.
    pub fn screen_row(&self, row: usize) -> Option<&Row> {
        self.state.active_grid().lines.get(row)
    }

    /// Returns the per-row dirty flags for the active screen.
    #[inline]
    pub fn dirty_rows(&self) -> &[bool] {
        &self.state.active_grid().dirty
    }

    /// Clears all dirty flags on the active screen.
    pub fn clear_dirty(&mut self) {
        self.state.active_grid_mut().dirty.fill(false);
    }

    /// Drains any pending response bytes (e.g. DSR/DA replies) that must be written back to the PTY.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.state.replies)
    }

    /// Drains any pending host events (title, CWD, notification, bell).
    pub fn take_events(&mut self) -> Vec<TerminalEvent> {
        std::mem::take(&mut self.state.events)
    }

    /// Drains the notifications, bells and attention requests waiting for the host.
    pub fn take_signals(&mut self) -> Vec<TerminalSignal> {
        self.state.notify.take_signals()
    }
}

/// Returns `true` when `title` is a bare Windows shell executable path emitted by ConPTY
/// (e.g. `C:\Program Files\PowerShell\7\pwsh.exe`), which should yield to the current directory
/// when nothing else is running.
fn is_default_shell_executable_title(title: &str) -> bool {
    let trimmed = title.trim();
    let lower = trimmed.to_ascii_lowercase();
    let file_name = lower
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(lower.as_str());
    matches!(file_name, "pwsh.exe" | "powershell.exe" | "cmd.exe")
}

/// Formats an `OSC 7` (`file://...`) or `OSC 9;9` directory path for display in a tab,
/// abbreviating the user's home directory to `~`.
fn format_cwd_for_title(raw_cwd: &str, home: Option<&str>) -> String {
    let mut path = if let Some(rest) = raw_cwd.strip_prefix("file://") {
        let path_part = match rest.find('/') {
            Some(idx) => &rest[idx..],
            None => return String::new(),
        };
        let decoded = percent_decode_utf8(path_part);
        // Windows `file:///C:/...` URIs include a leading slash before the drive letter.
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            decoded[1..].replace('/', "\\")
        } else {
            decoded
        }
    } else {
        raw_cwd.trim().to_string()
    };

    // Strip trailing slashes except for root paths (`/` or `C:\`).
    while path.len() > 1 && (path.ends_with('/') || path.ends_with('\\')) {
        let bytes = path.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        path.pop();
    }

    if let Some(home_raw) = home {
        let home_clean = home_raw.trim_end_matches(['/', '\\']);
        if !home_clean.is_empty() {
            let is_windows_path = path.as_bytes().get(1) == Some(&b':')
                || home_clean.as_bytes().get(1) == Some(&b':');
            let matches_home = if is_windows_path {
                path.eq_ignore_ascii_case(home_clean)
            } else {
                path == home_clean
            };
            if matches_home {
                return "~".to_string();
            }
            if path.len() > home_clean.len() {
                let prefix_matches = if is_windows_path {
                    path.get(..home_clean.len())
                        .is_some_and(|p| p.eq_ignore_ascii_case(home_clean))
                } else {
                    path.starts_with(home_clean)
                };
                let next_sep = path.as_bytes().get(home_clean.len()).copied();
                if prefix_matches && matches!(next_sep, Some(b'/' | b'\\')) {
                    return format!("~{}", &path[home_clean.len()..]);
                }
            }
        }
    }

    path
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen_lines(term: &Terminal) -> Vec<String> {
        (0..term.rows())
            .map(|r| term.visible_row(r).expect("row in bounds").text_trimmed())
            .collect()
    }

    #[test]
    fn prints_plain_text_and_crlf() {
        let mut term = Terminal::new(4, 10);
        term.feed(b"hello\r\nworld");

        assert_eq!(screen_lines(&term), vec!["hello", "world", "", ""]);
        assert_eq!(term.cursor().row, 1);
        assert_eq!(term.cursor().col, 5);
    }

    #[test]
    fn wraps_long_line_and_tracks_pending_wrap() {
        let mut term = Terminal::new(3, 5);
        term.feed(b"abcde");

        assert_eq!(screen_lines(&term), vec!["abcde", "", ""]);
        assert_eq!(term.cursor().row, 0);
        assert_eq!(term.cursor().col, 4);
        assert!(term.cursor().pending_wrap);

        term.feed(b"f");
        assert_eq!(screen_lines(&term), vec!["abcde", "f", ""]);
        assert!(term.screen_row(0).expect("row 0").is_wrapped());
        assert_eq!(term.cursor().row, 1);
        assert_eq!(term.cursor().col, 1);
        assert!(!term.cursor().pending_wrap);
    }

    #[test]
    fn handles_wide_cjk_characters_and_boundary_wrap() {
        let mut term = Terminal::new(2, 5);
        term.feed("a中b国".as_bytes());

        // Row 0: 'a' (0), '中' (1..2), 'b' (3), col 4 can't fit '国' (width 2) so wraps to row 1.
        assert_eq!(screen_lines(&term), vec!["a中b", "国"]);
        let row0 = term.screen_row(0).expect("row 0").cells();
        assert!(row0[1].style.flags.is_wide());
        assert!(row0[2].style.flags.is_wide_spacer());
        assert_eq!(term.cursor().row, 1);
        assert_eq!(term.cursor().col, 2);
    }

    #[test]
    fn parses_sgr_colors_and_attributes() {
        let mut term = Terminal::new(2, 10);
        term.feed(b"\x1b[1;3;38;2;10;20;30;48;5;200mA\x1b[0mB");

        let row0 = term.screen_row(0).expect("row 0").cells();
        assert_eq!(row0[0].c, 'A');
        assert!(row0[0].style.flags.contains(CellFlags::BOLD));
        assert!(row0[0].style.flags.contains(CellFlags::ITALIC));
        assert_eq!(row0[0].style.fg, TermColor::Rgb { r: 10, g: 20, b: 30 });
        assert_eq!(row0[0].style.bg, TermColor::Indexed(200));

        assert_eq!(row0[1].c, 'B');
        assert_eq!(row0[1].style, CellStyle::DEFAULT);
    }

    #[test]
    fn cursor_movement_and_erase_sequences() {
        let mut term = Terminal::new(3, 6);
        term.feed(b"123456\r\nabcdef\r\nABCDEF");
        // Move to row 2, col 3 (1-based) -> index (1, 2) and erase to end of line.
        term.feed(b"\x1b[2;3H\x1b[K");
        assert_eq!(screen_lines(&term), vec!["123456", "ab", "ABCDEF"]);

        // Erase entire display.
        term.feed(b"\x1b[2J");
        assert_eq!(screen_lines(&term), vec!["", "", ""]);
    }

    #[test]
    fn scrollback_and_viewport_scrolling() {
        let mut term = Terminal::with_scrollback(2, 6, 5);
        term.feed(b"line1\r\nline2\r\nline3\r\nline4");

        assert_eq!(screen_lines(&term), vec!["line3", "line4"]);
        assert_eq!(term.scrollback_len(), 2);

        term.scroll_viewport(2);
        assert_eq!(screen_lines(&term), vec!["line1", "line2"]);

        term.scroll_viewport(-1);
        assert_eq!(screen_lines(&term), vec!["line2", "line3"]);

        term.reset_viewport();
        assert_eq!(screen_lines(&term), vec!["line3", "line4"]);
    }

    #[test]
    fn scroll_region_scrolls_only_within_bounds() {
        let mut term = Terminal::new(4, 6);
        term.feed(b"hdr\r\naaa\r\nbbb\r\nftr");
        // Set scroll region rows 2..3 (1-based), move to row 3, emit LF.
        term.feed(b"\x1b[2;3r\x1b[3;1H\nccc");

        assert_eq!(screen_lines(&term), vec!["hdr", "bbb", "ccc", "ftr"]);
    }

    #[test]
    fn alt_screen_preserves_primary_buffer_and_cursor() {
        let mut term = Terminal::new(3, 8);
        term.feed(b"primary");
        let saved_cursor = term.cursor();

        // Enter alt screen (?1049h)
        term.feed(b"\x1b[?1049halt");
        assert!(term.modes().alt_screen);
        assert_eq!(screen_lines(&term), vec!["alt", "", ""]);

        // Leave alt screen (?1049l)
        term.feed(b"\x1b[?1049l");
        assert!(!term.modes().alt_screen);
        assert_eq!(screen_lines(&term), vec!["primary", "", ""]);
        assert_eq!(term.cursor().row, saved_cursor.row);
        assert_eq!(term.cursor().col, saved_cursor.col);
    }

    #[test]
    fn osc_title_cwd_bell_and_dsr_query_reply() {
        let mut term = Terminal::new(3, 10);
        term.feed(b"\x1b]2;Saltty\x07\x1b]7;file://host/tmp\x1b\\\x07\x1b[2;4H\x1b[6n");

        assert_eq!(term.title(), "Saltty");
        assert_eq!(term.cwd(), Some("file://host/tmp"));
        assert_eq!(term.take_replies(), b"\x1b[2;4R");

        let events = term.take_events();
        assert_eq!(
            events,
            vec![
                TerminalEvent::TitleChanged("Saltty".to_string()),
                TerminalEvent::CwdChanged("file://host/tmp".to_string()),
                TerminalEvent::Bell,
            ]
        );
    }

    #[test]
    fn osc_9_9_sets_cwd_and_drives_tab_title_when_idle() {
        let mut term = Terminal::new(3, 20);
        // ConPTY initially sets OSC 0 to the PowerShell executable path.
        term.feed(b"\x1b]0;C:\\Program Files\\PowerShell\\7\\pwsh.exe\x07");
        let ver_before = term.title_version();

        // Prompt emits OSC 9;9 with the user's home directory -> displays "~" and bumps version.
        term.feed(b"\x1b]9;9;C:\\Users\\lycut\x07");
        assert_eq!(term.cwd(), Some("C:\\Users\\lycut"));
        assert!(term.title_version() > ver_before);
        assert_eq!(term.tab_title_with_home(Some("C:\\Users\\lycut"), false), "~");
        assert_eq!(term.tab_title_with_home(Some("C:\\Users\\lycut"), true), "~");

        // Changing directory updates tab title to home-abbreviated path.
        term.feed(b"\x1b]9;9;C:\\Users\\lycut\\Desktop\\saltty\\\x07");
        assert_eq!(
            term.tab_title_with_home(Some("C:\\Users\\lycut"), false),
            "~\\Desktop\\saltty"
        );
        assert_eq!(
            term.tab_title_with_home(Some("C:\\Users\\lycut"), true),
            "~/Desktop/saltty"
        );

        // Non-home drive path with spaces converts cleanly when unix_paths is enabled.
        term.feed(b"\x1b]9;9;D:\\Work\\my app\\\x07");
        assert_eq!(
            term.tab_title_with_home(Some("C:\\Users\\lycut"), false),
            "D:\\Work\\my app"
        );
        assert_eq!(
            term.tab_title_with_home(Some("C:\\Users\\lycut"), true),
            "D:/Work/my app"
        );

        // A running program setting OSC 2 takes precedence over CWD, and unix_paths rewrites
        // Windows paths inside it without altering normal titles.
        term.feed(b"\x1b]2;claude\x07");
        assert_eq!(term.tab_title_with_home(Some("C:\\Users\\lycut"), false), "claude");
        assert_eq!(term.tab_title_with_home(Some("C:\\Users\\lycut"), true), "claude");

        term.feed(b"\x1b]2;vim C:\\Users\\lycut\\app.rs\x07");
        assert_eq!(
            term.tab_title_with_home(Some("C:\\Users\\lycut"), false),
            "vim C:\\Users\\lycut\\app.rs"
        );
        assert_eq!(
            term.tab_title_with_home(Some("C:\\Users\\lycut"), true),
            "vim C:/Users/lycut/app.rs"
        );

        // Returning to idle prompt clears OSC 2 -> falls back to current directory again.
        term.feed(b"\x1b]2;\x07");
        assert_eq!(
            term.tab_title_with_home(Some("C:\\Users\\lycut"), false),
            "D:\\Work\\my app"
        );
        assert_eq!(
            term.tab_title_with_home(Some("C:\\Users\\lycut"), true),
            "D:/Work/my app"
        );

        // OSC 9;9 must not emit a desktop notification.
        assert!(term.take_signals().is_empty());
    }

    #[test]
    fn osc_7_file_uri_formats_cwd_for_tab_title_on_unix_and_windows() {
        assert_eq!(
            format_cwd_for_title("file://mac.local/Users/me", Some("/Users/me")),
            "~"
        );
        assert_eq!(
            format_cwd_for_title("file://mac.local/Users/me/my%20app/", Some("/Users/me")),
            "~/my app"
        );
        assert_eq!(
            format_cwd_for_title("file:///C:/Users/lycut/Desktop/saltty", Some("C:\\Users\\lycut")),
            "~\\Desktop\\saltty"
        );
        assert_eq!(
            format_cwd_for_title("D:\\Work\\repo\\", Some("C:\\Users\\lycut")),
            "D:\\Work\\repo"
        );
        assert_eq!(format_cwd_for_title("C:\\", Some("C:\\Users\\lycut")), "C:\\");
        assert_eq!(format_cwd_for_title("/", Some("/Users/me")), "/");
    }

    #[test]
    fn resize_reflows_wrapped_lines_and_preserves_cursor() {
        // Narrowing reflows lines and pushes top lines into scrollback.
        let mut term = Terminal::with_scrollback(4, 6, 10);
        term.feed(b"hello\r\nworld");
        term.resize(4, 4);

        assert_eq!(term.rows(), 4);
        assert_eq!(term.cols(), 4);
        assert_eq!(screen_lines(&term), vec!["hell", "o", "worl", "d"]);
        assert_eq!(term.cursor().row, 3);
        assert_eq!(term.cursor().col, 1);

        // Widening rejoins the soft-wrapped lines back into single rows.
        term.resize(4, 8);
        assert_eq!(screen_lines(&term), vec!["hello", "world", "", ""]);
        assert_eq!(term.cursor().row, 1);
        assert_eq!(term.cursor().col, 5);
    }

    #[test]
    fn osc_9_777_and_99_desktop_notifications() {
        let mut term = Terminal::new(3, 20);
        assert_eq!(term.signal_version(), 0);

        // OSC 9;4 is a progress bar update, not a desktop notification.
        term.feed(b"\x1b]9;4;1;50\x07");
        assert!(term.take_signals().is_empty());
        let start = term.signal_version();

        // OSC 9 simple notification (preserving embedded semicolons).
        term.feed(b"\x1b]9;Build done; 0 errors\x07");
        assert_eq!(term.signal_version(), start + 1);

        // OSC 777;notify;<title>;<body>
        term.feed("\x1b]777;notify;Claude Code;Finished editing 🚀\x07".as_bytes());
        assert_eq!(term.signal_version(), start + 2);

        // OSC 99 single-chunk default (title only)
        term.feed(b"\x1b]99;;Ping from Kitty\x1b\\");
        assert_eq!(term.signal_version(), start + 3);

        // OSC 99 multi-chunk (d=0 title, then d=1 base64 body "hello" = "aGVsbG8=")
        term.feed(b"\x1b]99;i=job1:d=0:p=title;Codex\x1b\\");
        assert_eq!(term.signal_version(), start + 3);
        term.feed(b"\x1b]99;i=job1:d=1:p=body:e=1;aGVsbG8=\x1b\\");
        assert_eq!(term.signal_version(), start + 4);

        let notifications: Vec<TerminalNotification> = term
            .take_signals()
            .into_iter()
            .filter_map(|signal| match signal {
                TerminalSignal::Notify(notification) => Some(notification),
                _ => None,
            })
            .collect();
        assert_eq!(
            notifications,
            vec![
                TerminalNotification {
                    title: None,
                    body: "Build done; 0 errors".to_string(),
                    ..TerminalNotification::default()
                },
                TerminalNotification {
                    title: Some("Claude Code".to_string()),
                    body: "Finished editing 🚀".to_string(),
                    ..TerminalNotification::default()
                },
                TerminalNotification {
                    title: Some("Ping from Kitty".to_string()),
                    body: String::new(),
                    ..TerminalNotification::default()
                },
                TerminalNotification {
                    title: Some("Codex".to_string()),
                    body: "hello".to_string(),
                    id: Some("job1".to_string()),
                    ..TerminalNotification::default()
                },
            ]
        );
        assert!(term.take_signals().is_empty());
    }

    #[test]
    fn osc_52_clipboard_and_osc_8_hyperlinks() {
        let mut term = Terminal::new(2, 10);
        // "saltty" in base64 is "c2FsdHR5"
        term.feed(b"\x1b]52;c;c2FsdHR5\x07\x1b]8;;https://example.com\x1b\\link");

        assert_eq!(term.active_hyperlink(), Some("https://example.com"));
        assert_eq!(term.link_at(0, 1).as_deref(), Some("https://example.com"));
        assert_eq!(
            term.take_events(),
            vec![TerminalEvent::ClipboardSet("saltty".to_string())]
        );

        term.feed(b"\x1b]8;;\x1b\\");
        assert_eq!(term.active_hyperlink(), None);
    }

    #[test]
    fn kitty_keyboard_protocol_query_push_and_pop() {
        let mut term = Terminal::new(2, 10);
        term.feed(b"\x1b[?u");
        assert_eq!(term.take_replies(), b"\x1b[?0u");

        term.feed(b"\x1b[>1u\x1b[?u");
        assert_eq!(term.modes().kitty_keyboard_flags, 1);
        assert_eq!(term.take_replies(), b"\x1b[?1u");

        term.feed(b"\x1b[<1u\x1b[?u");
        assert_eq!(term.modes().kitty_keyboard_flags, 0);
        assert_eq!(term.take_replies(), b"\x1b[?0u");
    }

    #[test]
    fn dirty_rows_track_only_modified_lines() {
        let mut term = Terminal::new(3, 8);
        term.clear_dirty();
        assert_eq!(term.dirty_rows(), &[false, false, false]);

        term.feed(b"\x1b[2;1Hhi");
        assert_eq!(term.dirty_rows(), &[false, true, false]);
    }

    #[test]
    fn boundary_cases_empty_combining_split_streams_and_long_lines() {
        // Empty input & 1x1 terminal should never panic.
        let mut tiny = Terminal::new(0, 0);
        assert_eq!(tiny.rows(), 1);
        assert_eq!(tiny.cols(), 1);
        tiny.feed(b"");
        tiny.feed("中a".as_bytes());
        assert_eq!(screen_lines(&tiny), vec!["a"]);

        // Combining mark does not advance cursor; split UTF-8 and CSI across chunks work.
        let mut term = Terminal::new(3, 8);
        term.feed("e\u{0301}".as_bytes());
        assert_eq!(term.cursor().col, 1);

        let bytes = "\x1b[38:2::1:2:3m中".as_bytes();
        for chunk in bytes.chunks(1) {
            term.feed(chunk);
        }
        let row0 = term.screen_row(0).expect("row 0").cells();
        assert_eq!(row0[1].c, '中');
        assert_eq!(row0[1].style.fg, TermColor::Rgb { r: 1, g: 2, b: 3 });

        // Overwriting the second half of a wide char clears its leading half cleanly.
        term.feed(b"\x1b[1;3HX");
        let row0 = term.screen_row(0).expect("row 0").cells();
        assert_eq!(row0[1].c, ' ');
        assert!(!row0[1].style.flags.is_wide());
        assert_eq!(row0[2].c, 'X');

        // Very long line wraps cleanly into scrollback without panicking.
        let long = "x".repeat(500);
        term.feed(long.as_bytes());
        assert!(term.scrollback_len() > 0);
    }

    #[test]
    fn row_at_abs_reads_scrollback_live_rows_and_alt_screen() {
        let mut term = Terminal::with_scrollback(2, 6, 5);
        term.feed(b"L0\r\nL1\r\nL2\r\nL3");
        assert_eq!(term.scrollback_len(), 2);

        let text = |row: &Row| row.cells().iter().map(|c| c.c).collect::<String>().trim_end().to_string();
        assert_eq!(text(term.row_at_abs(0).expect("sb 0")), "L0");
        assert_eq!(text(term.row_at_abs(1).expect("sb 1")), "L1");
        assert_eq!(text(term.row_at_abs(2).expect("live 0")), "L2");
        assert_eq!(text(term.row_at_abs(3).expect("live 1")), "L3");
        assert!(term.row_at_abs(4).is_none());

        // In alternate screen, row_at_abs reads only active alt-screen rows.
        term.feed(b"\x1b[?1049hALT");
        assert_eq!(text(term.row_at_abs(0).expect("alt 0")), "ALT");
        assert!(term.row_at_abs(2).is_none());
    }
}
