//! Terminal text selection model and text extraction across scrollback and active screen.

use super::grid::{Grid, Row};

/// Absolute grid coordinate where `abs_row = 0` is the oldest line in scrollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GridPos {
    pub abs_row: usize,
    pub col: usize,
}

/// Selection granularity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionMode {
    /// Character-by-character selection.
    #[default]
    Char,
    /// Word selection (double-click).
    Word,
    /// Full-line selection (triple-click).
    Line,
}

/// An active text selection anchored in absolute scrollback+screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: GridPos,
    pub end: GridPos,
    pub mode: SelectionMode,
}

impl Selection {
    /// Creates a new selection starting and ending at `pos`.
    pub const fn new(pos: GridPos, mode: SelectionMode) -> Self {
        Self {
            anchor: pos,
            end: pos,
            mode,
        }
    }

    /// Returns `(start, end)` ordered so `start <= end`.
    #[inline]
    pub fn ordered(&self) -> (GridPos, GridPos) {
        if self.anchor <= self.end {
            (self.anchor, self.end)
        } else {
            (self.end, self.anchor)
        }
    }

    /// Returns `true` if `(abs_row, col)` falls inside the selection.
    pub fn contains(&self, abs_row: usize, col: usize) -> bool {
        let (start, end) = self.ordered();
        if abs_row < start.abs_row || abs_row > end.abs_row {
            return false;
        }
        match self.mode {
            SelectionMode::Line => true,
            SelectionMode::Char | SelectionMode::Word => {
                if start.abs_row == end.abs_row {
                    col >= start.col && col <= end.col
                } else if abs_row == start.abs_row {
                    col >= start.col
                } else if abs_row == end.abs_row {
                    col <= end.col
                } else {
                    true
                }
            }
        }
    }
}

/// Returns the `(start_col, end_col)` inclusive word span containing `col` on `row`.
pub fn word_bounds_at(row: &Row, col: usize) -> (usize, usize) {
    let cells = row.cells();
    if cells.is_empty() {
        return (0, 0);
    }
    let col = col.min(cells.len() - 1);
    let target_is_word = is_word_char(cells[col].c);

    let mut start = col;
    while start > 0 && is_word_char(cells[start - 1].c) == target_is_word {
        start -= 1;
    }

    let mut end = col;
    while end + 1 < cells.len() && is_word_char(cells[end + 1].c) == target_is_word {
        end += 1;
    }

    (start, end)
}

#[inline]
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '~')
}

/// Extracts the selected text from `grid`, joining soft-wrapped lines without inserting newlines.
pub fn extract_selection(grid: &Grid, selection: &Selection) -> String {
    let total_rows = grid.scrollback.len() + grid.rows;
    if total_rows == 0 {
        return String::new();
    }

    let (start, end) = selection.ordered();
    let start_row = start.abs_row.min(total_rows - 1);
    let end_row = end.abs_row.min(total_rows - 1);

    let mut out = String::new();
    for abs_row in start_row..=end_row {
        let Some(row) = row_at_abs(grid, abs_row) else {
            continue;
        };
        let cells = row.cells();
        if cells.is_empty() {
            if abs_row < end_row && !row.is_wrapped() {
                out.push('\n');
            }
            continue;
        }

        let (c_start, c_end) = match selection.mode {
            SelectionMode::Line => (0, cells.len() - 1),
            SelectionMode::Char | SelectionMode::Word => {
                let s = if abs_row == start_row {
                    start.col.min(cells.len() - 1)
                } else {
                    0
                };
                let e = if abs_row == end_row {
                    end.col.min(cells.len() - 1)
                } else {
                    cells.len() - 1
                };
                (s, e)
            }
        };

        let mut line_buf = String::with_capacity(c_end.saturating_sub(c_start) + 1);
        for cell in &cells[c_start..=c_end] {
            if !cell.style.flags.is_wide_spacer() {
                line_buf.push(cell.c);
            }
        }

        let touches_right_edge = c_end + 1 == cells.len();
        if touches_right_edge && !row.is_wrapped() {
            let trimmed_len = line_buf.trim_end_matches(' ').len();
            line_buf.truncate(trimmed_len);
        }

        out.push_str(&line_buf);
        if abs_row < end_row && !row.is_wrapped() {
            out.push('\n');
        }
    }

    out
}

fn row_at_abs(grid: &Grid, abs_row: usize) -> Option<&Row> {
    let sb_len = grid.scrollback.len();
    if abs_row < sb_len {
        grid.scrollback.get(abs_row)
    } else {
        grid.lines.get(abs_row - sb_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Terminal;

    #[test]
    fn extracts_single_multiline_and_reversed_selections() {
        let mut term = Terminal::new(3, 10);
        term.feed(b"hello\r\nworld\r\nrust");

        // Reversed drag from (1, 3) back to (0, 2) -> "llo\nworl"
        let sel = Selection {
            anchor: GridPos { abs_row: 1, col: 3 },
            end: GridPos { abs_row: 0, col: 2 },
            mode: SelectionMode::Char,
        };
        assert_eq!(term.extract_selection(&sel), "llo\nworl");
    }

    #[test]
    fn joins_soft_wrapped_lines_without_spurious_newline() {
        let mut term = Terminal::new(3, 5);
        term.feed(b"abcdefgh");

        let sel = Selection {
            anchor: GridPos { abs_row: 0, col: 0 },
            end: GridPos { abs_row: 1, col: 2 },
            mode: SelectionMode::Char,
        };
        assert_eq!(term.extract_selection(&sel), "abcdefgh");
    }

    #[test]
    fn extracts_wide_cjk_and_word_bounds() {
        let mut term = Terminal::new(2, 10);
        term.feed("foo 中bar".as_bytes());

        let row0 = term.screen_row(0).expect("row 0");
        assert_eq!(word_bounds_at(row0, 1), (0, 2));

        let sel = Selection {
            anchor: GridPos { abs_row: 0, col: 4 },
            end: GridPos { abs_row: 0, col: 8 },
            mode: SelectionMode::Char,
        };
        assert_eq!(term.extract_selection(&sel), "中bar");
    }
}
