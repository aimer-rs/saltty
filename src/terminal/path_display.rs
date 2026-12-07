//! Render-only Windows-to-Unix path separator display helpers.
//!
//! Converts Windows backslash path separators (`\`) to forward slashes (`/`) purely for display
//! in tab/titlebar labels and terminal grid rows without mutating the underlying terminal buffer,
//! selection/clipboard text, or PTY stream.

use std::borrow::Cow;

use super::cell::Cell;
use super::Terminal;

/// Converts all Windows path separators (`\`) in a known filesystem path to `/`.
///
/// Used for directory paths reported via `OSC 7` / `OSC 9;9` in tab titles.
pub fn format_path_unix(path: &str) -> String {
    if !path.contains('\\') {
        return path.to_string();
    }
    path.replace('\\', "/")
}

/// Rewrites detected Windows-style paths inside an arbitrary display string (such as an `OSC 2`
/// window title) to use `/` separators without altering non-path backslashes.
pub fn rewrite_windows_paths_in_str(input: &str) -> String {
    if !input.contains('\\') {
        return input.to_string();
    }
    let chars: Vec<char> = input.chars().collect();
    let mut mask = vec![false; chars.len()];
    if !mark_windows_path_slashes(&chars, &mut mask) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    for (ch, replace) in chars.into_iter().zip(mask) {
        out.push(if replace { '/' } else { ch });
    }
    out
}

/// Returns `true` when typing `'/'` at the terminal's current cursor position should be
/// translated to `'\\'` for Windows path input while Unix-style path mode is enabled.
///
/// Only activates on the primary screen (never in alternate-screen TUIs like vim or less) and
/// inspects the token immediately before the cursor so URLs (`https://...`), leading flags and
/// slash commands (`/c`, `/clear`), and arithmetic (`10 / 2`) keep literal `'/'`.
pub(crate) fn should_translate_terminal_slash(term: &Terminal) -> bool {
    if term.modes().alt_screen {
        return false;
    }
    let cursor = term.cursor();
    let Some(row) = term.screen_row(cursor.row) else {
        return false;
    };
    let cells = row.cells();
    let end = cursor.col.min(cells.len());
    let mut prefix = Vec::with_capacity(end.min(64));
    let mut i = end;
    while i > 0 {
        i -= 1;
        let cell = cells[i];
        if cell.style.flags.is_wide_spacer() {
            continue;
        }
        if is_input_token_delimiter(cell.c) {
            break;
        }
        prefix.push(cell.c);
    }
    prefix.reverse();
    should_translate_input_slash_for_token(&prefix)
}

/// Translates path-context `'/'` characters in a text input chunk (e.g. IME commit or synthetic
/// typing) to `'\\'` using the terminal's current token prefix before the cursor.
pub(crate) fn translate_terminal_slash_text<'a>(term: &Terminal, text: &'a str) -> Cow<'a, str> {
    if !text.contains('/') || term.modes().alt_screen {
        return Cow::Borrowed(text);
    }
    let cursor = term.cursor();
    let mut token = Vec::new();
    if let Some(row) = term.screen_row(cursor.row) {
        let cells = row.cells();
        let end = cursor.col.min(cells.len());
        let mut i = end;
        while i > 0 {
            i -= 1;
            let cell = cells[i];
            if cell.style.flags.is_wide_spacer() {
                continue;
            }
            if is_input_token_delimiter(cell.c) {
                break;
            }
            token.push(cell.c);
        }
        token.reverse();
    }

    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for ch in text.chars() {
        if ch == '/' && should_translate_input_slash_for_token(&token) {
            out.push('\\');
            token.push('\\');
            changed = true;
        } else {
            out.push(ch);
            if is_input_token_delimiter(ch) {
                token.clear();
            } else {
                token.push(ch);
            }
        }
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

fn is_input_token_delimiter(ch: char) -> bool {
    is_hard_delimiter(ch) || ch == '"' || ch == '\''
}

fn should_translate_input_slash_for_token(token: &[char]) -> bool {
    let Some(&last) = token.last() else {
        // Start of line or immediately after whitespace/delimiter (`/clear`, `cmd /c`, `10 / 2`).
        return false;
    };
    if token[0] == '/' || last == '\\' {
        return false;
    }
    if token.windows(3).any(|w| w == [':', '/', '/']) || token.ends_with(&[':', '/']) {
        return false;
    }
    if last == ':' {
        // Drive letter (`C:` -> `C:\`) translates; URI schemes (`http:`, `https:`) do not.
        return token.len() == 2 && token[0].is_ascii_alphabetic();
    }
    if token == ['.'] || token == ['.', '.'] || token == ['~'] {
        return true;
    }
    is_path_segment_char(last)
}

/// Marks which cell indices in a terminal row hold a Windows path `\` that should be rendered
/// as `/` when Unix-style path display is enabled.
///
/// Reuses caller-owned scratch buffers (`chars`, `cell_indices`, `char_mask`, `row_mask`) so
/// steady-state rendering allocates nothing per row, and returns `false` immediately when the row
/// contains no backslashes.
pub(crate) fn mark_row_windows_path_slashes(
    cells: &[Cell],
    cols: usize,
    chars: &mut Vec<char>,
    cell_indices: &mut Vec<usize>,
    char_mask: &mut Vec<bool>,
    row_mask: &mut Vec<bool>,
) -> bool {
    let len = cols.min(cells.len());
    if !cells[..len]
        .iter()
        .any(|cell| !cell.style.flags.is_wide_spacer() && cell.c == '\\')
    {
        return false;
    }

    chars.clear();
    cell_indices.clear();
    for (idx, cell) in cells[..len].iter().enumerate() {
        if cell.style.flags.is_wide_spacer() {
            continue;
        }
        chars.push(cell.c);
        cell_indices.push(idx);
    }

    char_mask.clear();
    char_mask.resize(chars.len(), false);
    if !mark_windows_path_slashes(chars, char_mask) {
        return false;
    }

    row_mask.clear();
    row_mask.resize(len, false);
    for (&cell_idx, &replace) in cell_indices.iter().zip(char_mask.iter()) {
        if replace {
            row_mask[cell_idx] = true;
        }
    }
    true
}

/// Marks indices in `chars` whose `\` belongs to a Windows-style path.
///
/// Returns `true` if at least one `\` was marked.
fn mark_windows_path_slashes(chars: &[char], mask: &mut [bool]) -> bool {
    let mut any = false;
    let mut i = 0usize;
    let n = chars.len();

    while i < n {
        let ch = chars[i];
        if ch == '"' || ch == '\'' {
            if let Some(close_rel) = chars[i + 1..].iter().position(|&c| c == ch) {
                let inner_start = i + 1;
                let inner_end = inner_start + close_rel;
                any |= mark_quoted_span(chars, inner_start, inner_end, mask);
                i = inner_end + 1;
                continue;
            }
            i += 1;
            continue;
        }
        if is_hard_delimiter(ch) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && !is_hard_delimiter(chars[i]) && chars[i] != '"' && chars[i] != '\'' {
            i += 1;
        }
        any |= mark_token(chars, start, i, false, mask);
    }

    any
}

/// Scans the interior of a quoted span (`"..."` or `'...'`).
///
/// If the quoted span begins with an anchored Windows path (such as `"C:\Program Files\App"` or
/// `".\My Folder\file"`), spaces inside the quotes are treated as part of the path. Otherwise,
/// whitespace-separated sub-tokens are checked with stricter quote-aware heuristics so string
/// escapes like `"hello\nworld"` are left intact.
fn mark_quoted_span(chars: &[char], start: usize, end: usize, mask: &mut [bool]) -> bool {
    if start >= end || !chars[start..end].contains(&'\\') {
        return false;
    }

    let slice = &chars[start..end];
    if is_unc_path(slice) {
        return mark_all_backslashes(chars, start, end, mask);
    }
    if has_anchored_prefix(slice) && !has_consecutive_backslashes(slice) {
        return mark_all_backslashes(chars, start, end, mask);
    }

    let mut any = false;
    let mut i = start;
    while i < end {
        if is_hard_delimiter(chars[i]) {
            i += 1;
            continue;
        }
        let tok_start = i;
        while i < end && !is_hard_delimiter(chars[i]) {
            i += 1;
        }
        any |= mark_token(chars, tok_start, i, true, mask);
    }
    any
}

fn mark_token(
    chars: &[char],
    start: usize,
    end: usize,
    in_quotes: bool,
    mask: &mut [bool],
) -> bool {
    let tok = &chars[start..end];
    if !tok.contains(&'\\') {
        return false;
    }

    if is_unc_path(tok) {
        return mark_all_backslashes(chars, start, end, mask);
    }
    if has_consecutive_backslashes(tok) {
        return false;
    }
    if has_anchored_prefix(tok) {
        return mark_all_backslashes(chars, start, end, mask);
    }

    // Unanchored candidate: must not start with `\` (avoids `\n`, `\x1b`, `\d+`, `\/`, `\|`).
    if tok[0] == '\\' {
        return false;
    }

    let mut slash_count = 0usize;
    let mut first_slash = 0usize;
    for (offset, &ch) in tok.iter().enumerate() {
        if ch != '\\' {
            continue;
        }
        if slash_count == 0 {
            first_slash = offset;
        }
        slash_count += 1;

        let prev = tok[offset - 1];
        if !is_path_segment_char(prev) {
            return false;
        }
        if let Some(&next) = tok.get(offset + 1) {
            if !is_path_segment_char(next) {
                return false;
            }
            // Reject regex escaped-dot patterns like `foo\.+` or `a\.*`, while allowing
            // dot-prefixed path entries like `repo\.github\workflows`.
            if next == '.' {
                let after_dot = tok.get(offset + 2).copied();
                if !after_dot.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    return false;
                }
            }
        }
    }

    let has_trailing_slash = tok.last() == Some(&'\\');
    if slash_count == 1 && has_trailing_slash {
        // Allow unquoted directory prefixes like `Desktop\` or `src\` (at least 2 path chars
        // before `\`) so typing `cd Desktop/` immediately displays as `cd Desktop/`, while
        // keeping single-char or quoted trailing backslashes untouched.
        let stem = &tok[..tok.len() - 1];
        if in_quotes
            || stem.len() < 2
            || !stem.iter().all(|&c| is_path_segment_char(c))
            || !stem.iter().any(|c| c.is_alphanumeric())
        {
            return false;
        }
    }

    // Reject `\r\n`-style escape runs or escape-like segments (e.g. `hello\n`, `world\t!`).
    if contains_crlf_escape_pair(tok) {
        return false;
    }

    let mut seg_start = first_slash + 1;
    while seg_start < tok.len() {
        let seg_end = tok[seg_start..]
            .iter()
            .position(|&c| c == '\\')
            .map_or(tok.len(), |rel| seg_start + rel);
        let seg = &tok[seg_start..seg_end];
        let trimmed = seg
            .iter()
            .position(|&c| !is_path_segment_char(c))
            .map_or(seg, |pos| &seg[..pos]);
        if !trimmed.is_empty() && looks_like_escape_suffix(trimmed) {
            return false;
        }
        seg_start = seg_end + 1;
    }

    if slash_count == 1 {
        let right = &tok[first_slash + 1..];
        if in_quotes && !has_file_extension(right) {
            return false;
        }
    }

    mark_all_backslashes(chars, start, end, mask)
}

fn mark_all_backslashes(chars: &[char], start: usize, end: usize, mask: &mut [bool]) -> bool {
    let mut any = false;
    for idx in start..end {
        if chars[idx] == '\\' {
            mask[idx] = true;
            any = true;
        }
    }
    any
}

fn is_hard_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '<' | '>' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '=' | '`'
        )
}

fn is_path_segment_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '$' | '+' | '@' | '#' | '~')
}

fn has_consecutive_backslashes(tok: &[char]) -> bool {
    tok.windows(2).any(|w| w[0] == '\\' && w[1] == '\\')
}

fn has_anchored_prefix(tok: &[char]) -> bool {
    // Drive letter: `C:\...`
    if tok.len() >= 3 && tok[0].is_ascii_alphabetic() && tok[1] == ':' && tok[2] == '\\' {
        return true;
    }
    // Home or current dir: `~\...`, `.\...`
    if tok.len() >= 2 && matches!(tok[0], '~' | '.') && tok[1] == '\\' {
        return true;
    }
    // Parent dir: `..\...`
    if tok.len() >= 3 && tok[0] == '.' && tok[1] == '.' && tok[2] == '\\' {
        return true;
    }
    false
}

/// Matches Windows UNC paths like `\\server\share` or `\\wsl$\Ubuntu\home`.
fn is_unc_path(tok: &[char]) -> bool {
    if tok.len() < 5 || tok[0] != '\\' || tok[1] != '\\' {
        return false;
    }
    let rest = &tok[2..];
    if rest[0] == '\\' || has_consecutive_backslashes(rest) {
        return false;
    }
    let Some(sep) = rest.iter().position(|&c| c == '\\') else {
        return false;
    };
    if sep == 0 || sep + 1 >= rest.len() {
        return false;
    }
    let host = &rest[..sep];
    let share_first = rest[sep + 1];
    host.iter().all(|&c| is_path_segment_char(c)) && is_path_segment_char(share_first)
}

fn contains_crlf_escape_pair(tok: &[char]) -> bool {
    tok.windows(4)
        .any(|w| w[0] == '\\' && w[1] == 'r' && w[2] == '\\' && w[3] == 'n')
}

fn looks_like_escape_suffix(right: &[char]) -> bool {
    if right.len() == 1 {
        return matches!(
            right[0],
            'n' | 'r' | 't' | '0' | 'a' | 'b' | 'f' | 'v' | 'd' | 's' | 'w' | 'D' | 'S' | 'W' | 'B'
                | 'x' | 'u'
        );
    }
    if right.len() == 3 && right[0] == 'x' && right[1].is_ascii_hexdigit() && right[2].is_ascii_hexdigit() {
        return true;
    }
    if right.len() == 5
        && right[0] == 'u'
        && right[1..].iter().all(|c| c.is_ascii_hexdigit())
    {
        return true;
    }
    false
}

fn has_file_extension(segment: &[char]) -> bool {
    let Some(dot) = segment.iter().rposition(|&c| c == '.') else {
        return false;
    };
    let ext = &segment[dot + 1..];
    dot > 0 && !ext.is_empty() && ext.len() <= 8 && ext.iter().all(|c| c.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{CellFlags, CellStyle};

    #[test]
    fn formats_known_paths_with_forward_slashes() {
        assert_eq!(
            format_path_unix(r"~\Desktop\AimerFramework\saltty"),
            "~/Desktop/AimerFramework/saltty"
        );
        assert_eq!(format_path_unix(r"D:\work\my app"), "D:/work/my app");
        assert_eq!(format_path_unix("~/already/unix"), "~/already/unix");
        assert_eq!(format_path_unix(""), "");
    }

    #[test]
    fn rewrites_windows_paths_in_terminal_lines_without_touching_non_paths() {
        assert_eq!(
            rewrite_windows_paths_in_str(r"PS C:\Users\lycut\Desktop\AimerFramework\saltty> "),
            "PS C:/Users/lycut/Desktop/AimerFramework/saltty> "
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"PS C:\Program Files\PowerShell\7>"),
            "PS C:/Program Files/PowerShell/7>"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"cd .\Desktop\AimerFramework\refractor\"),
            "cd ./Desktop/AimerFramework/refractor/"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"cd ..\aimer\Cargo.toml"),
            "cd ../aimer/Cargo.toml"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"cd ~\Desktop\saltty"),
            "cd ~/Desktop/saltty"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"  --> src\widget\terminal_view.rs:538:9"),
            "  --> src/widget/terminal_view.rs:538:9"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"src\main.rs"),
            "src/main.rs"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"\\wsl$\Ubuntu\home\lycut"),
            "//wsl$/Ubuntu/home/lycut"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r#"cd "C:\Program Files\My App\bin""#),
            r#"cd "C:/Program Files/My App/bin""#
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"PATH=C:\Tools\bin;D:\work\app"),
            "PATH=C:/Tools/bin;D:/work/app"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"C:\Users\测试\文档\file.txt"),
            "C:/Users/测试/文档/file.txt"
        );
    }

    #[test]
    fn preserves_escapes_regexes_ascii_art_and_line_continuations() {
        assert_eq!(
            rewrite_windows_paths_in_str(r#"printf "hello\nworld\t!""#),
            r#"printf "hello\nworld\t!""#
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"foo\n bar\t baz\r\n"),
            r"foo\n bar\t baz\r\n"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"regex: \d+\.\d+ \s+ \w+"),
            r"regex: \d+\.\d+ \s+ \w+"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"art: /\ \/ |\ \| _\ \_"),
            r"art: /\ \/ |\ \| _\ \_"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"escaped: C:\\Users\\lycut"),
            r"escaped: C:\\Users\\lycut"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"echo hello \"),
            r"echo hello \"
        );
        assert_eq!(
            rewrite_windows_paths_in_str(r"cd Desktop\"),
            "cd Desktop/"
        );
    }

    #[test]
    fn translates_slash_input_only_in_path_context_on_primary_screen() {
        let mut term = Terminal::new(4, 60);

        // Start of line / after space: `/clear`, `cmd /c`, `10 / 2` stay literal `/`.
        term.feed(b"PS C:\\Users\\lycut> ");
        assert!(!should_translate_terminal_slash(&term));
        assert_eq!(translate_terminal_slash_text(&term, "/clear"), "/clear");
        assert_eq!(translate_terminal_slash_text(&term, "cmd /c dir"), "cmd /c dir");
        assert_eq!(
            translate_terminal_slash_text(&term, "https://example.com/a/b"),
            "https://example.com/a/b"
        );

        // Path prefixes translate `/` to `\`.
        assert_eq!(
            translate_terminal_slash_text(&term, "cd ./Desktop/saltty/"),
            r"cd .\Desktop\saltty\"
        );
        assert_eq!(
            translate_terminal_slash_text(&term, "cd ../aimer/src"),
            r"cd ..\aimer\src"
        );
        assert_eq!(
            translate_terminal_slash_text(&term, "cd ~/Desktop"),
            r"cd ~\Desktop"
        );
        assert_eq!(
            translate_terminal_slash_text(&term, "cd C:/Users/lycut"),
            r"cd C:\Users\lycut"
        );
        assert_eq!(
            translate_terminal_slash_text(&term, "cd Desktop/"),
            r"cd Desktop\"
        );

        // Single-char typing right after `.` on the screen translates `/` to `\`.
        term.feed(b"cd .");
        assert!(should_translate_terminal_slash(&term));

        // Alternate screen (vim `/search`, less `/find`) never translates `/`.
        term.feed(b"\x1b[?1049hfoo");
        assert!(!should_translate_terminal_slash(&term));
        assert_eq!(translate_terminal_slash_text(&term, "./foo"), "./foo");
    }

    #[test]
    fn marks_wide_char_paths_across_styled_runs_without_splitting_spacers() {
        let mut wide_style = CellStyle::DEFAULT;
        wide_style.flags.insert(CellFlags::WIDE_CHAR);
        let mut spacer_style = CellStyle::DEFAULT;
        spacer_style.flags.insert(CellFlags::WIDE_CHAR_SPACER);
        let mut dim_style = CellStyle::DEFAULT;
        dim_style.flags.insert(CellFlags::DIM);

        // `.\中文\saltty` where `\saltty` is styled DIM (simulating PSReadLine prediction).
        let cells = vec![
            Cell { c: '.', style: CellStyle::DEFAULT, hyperlink: 0 },
            Cell { c: '\\', style: CellStyle::DEFAULT, hyperlink: 0 },
            Cell { c: '中', style: wide_style, hyperlink: 0 },
            Cell { c: ' ', style: spacer_style, hyperlink: 0 },
            Cell { c: '文', style: wide_style, hyperlink: 0 },
            Cell { c: ' ', style: spacer_style, hyperlink: 0 },
            Cell { c: '\\', style: dim_style, hyperlink: 0 },
            Cell { c: 's', style: dim_style, hyperlink: 0 },
        ];

        let mut chars = Vec::new();
        let mut cell_indices = Vec::new();
        let mut char_mask = Vec::new();
        let mut row_mask = Vec::new();
        let changed = mark_row_windows_path_slashes(
            &cells,
            cells.len(),
            &mut chars,
            &mut cell_indices,
            &mut char_mask,
            &mut row_mask,
        );
        assert!(changed);
        assert!(row_mask[1], "first backslash after `.` should be marked");
        assert!(row_mask[6], "second backslash in DIM run should be marked");
        assert!(!row_mask[3], "wide spacer must not be marked");
    }
}
