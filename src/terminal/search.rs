//! Scrollback + screen text search and URL detection for terminal cells.

use super::grid::{Grid, Row};

/// A match range in absolute scrollback+screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    /// Absolute row index (`0` = oldest line in scrollback).
    pub abs_row: usize,
    /// Inclusive starting column.
    pub start_col: usize,
    /// Inclusive ending column.
    pub end_col: usize,
}

/// Performs a case-insensitive substring search across scrollback and active screen rows.
pub fn search_grid(grid: &Grid, query: &str) -> Vec<SearchMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    let total_rows = grid.scrollback.len() + grid.rows;
    for abs_row in 0..total_rows {
        let row = if abs_row < grid.scrollback.len() {
            &grid.scrollback[abs_row]
        } else {
            &grid.lines[abs_row - grid.scrollback.len()]
        };
        search_row(row, abs_row, &needle, &mut matches);
    }
    matches
}

fn search_row(row: &Row, abs_row: usize, needle: &[char], out: &mut Vec<SearchMatch>) {
    // Collect `(col, lower_char)` skipping wide-char spacers so column indices stay exact.
    let mut chars_with_col: Vec<(usize, char)> = Vec::with_capacity(row.cells.len());
    for (col, cell) in row.cells.iter().enumerate() {
        if cell.style.flags.is_wide_spacer() {
            continue;
        }
        for lc in cell.c.to_lowercase() {
            chars_with_col.push((col, lc));
        }
    }

    let n_len = needle.len();
    if chars_with_col.len() < n_len {
        return;
    }

    let mut i = 0;
    while i + n_len <= chars_with_col.len() {
        let mut matched = true;
        for j in 0..n_len {
            if chars_with_col[i + j].1 != needle[j] {
                matched = false;
                break;
            }
        }
        if matched {
            let start_col = chars_with_col[i].0;
            let last_col = chars_with_col[i + n_len - 1].0;
            let end_col = if row
                .cells
                .get(last_col)
                .is_some_and(|c| c.style.flags.is_wide())
            {
                (last_col + 1).min(row.cells.len().saturating_sub(1))
            } else {
                last_col
            };
            out.push(SearchMatch {
                abs_row,
                start_col,
                end_col,
            });
            i += n_len;
        } else {
            i += 1;
        }
    }
}

/// Detects an `http://` or `https://` URL covering column `col` on `row`.
pub fn url_at_col(row: &Row, col: usize) -> Option<String> {
    if col >= row.cells.len() {
        return None;
    }
    let mut line = String::with_capacity(row.cells.len());
    let mut col_to_byte: Vec<usize> = Vec::with_capacity(row.cells.len());
    for cell in &row.cells {
        col_to_byte.push(line.len());
        if !cell.style.flags.is_wide_spacer() {
            line.push(cell.c);
        }
    }
    let target_byte = col_to_byte[col];

    let mut search_from = 0usize;
    while search_from < line.len() {
        let rest = &line[search_from..];
        let rel = rest
            .find("https://")
            .into_iter()
            .chain(rest.find("http://"))
            .min()?;
        let start = search_from + rel;
        let tail = &line[start..];
        let end_rel = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`'))
            .unwrap_or(tail.len());
        let raw = &tail[..end_rel];
        let trimmed = raw.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'));
        let end = start + trimmed.len();
        if target_byte >= start && target_byte < end && trimmed.len() > "http://".len() {
            return Some(trimmed.to_string());
        }
        search_from = start + end_rel.max(1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Terminal;

    #[test]
    fn searches_case_insensitively_across_scrollback_and_screen() {
        let mut term = Terminal::with_scrollback(2, 20, 10);
        term.feed(b"Hello world\r\nfoo BAR baz\r\nbar again");

        let matches = term.search("bar");
        assert_eq!(
            matches,
            vec![
                SearchMatch {
                    abs_row: 1,
                    start_col: 4,
                    end_col: 6,
                },
                SearchMatch {
                    abs_row: 2,
                    start_col: 0,
                    end_col: 2,
                },
            ]
        );
        assert!(term.search("").is_empty());
    }

    #[test]
    fn detects_http_and_https_urls_under_cursor() {
        let mut term = Terminal::new(2, 50);
        term.feed(b"visit https://example.com/docs?a=1. ok");

        let row0 = term.screen_row(0).expect("row 0");
        assert_eq!(url_at_col(row0, 0), None);
        assert_eq!(
            url_at_col(row0, 10).as_deref(),
            Some("https://example.com/docs?a=1")
        );
        assert_eq!(url_at_col(row0, 36), None);
    }
}
