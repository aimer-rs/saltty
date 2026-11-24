//! 2D terminal screen grid, cursor state, scrollback buffer, and dirty-row tracking.

use std::collections::VecDeque;
use unicode_width::UnicodeWidthChar;

use super::cell::{Cell, CellFlags, CellStyle};

/// Current cursor position on the active screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cursor {
    pub row: usize,
    pub col: usize,
    /// True when a character was written into the last column and the next printable char will wrap.
    pub pending_wrap: bool,
}

/// Snapshot stored by DECSC (`ESC 7`) / SCOSC (`CSI s`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedCursor {
    pub row: usize,
    pub col: usize,
    pub pending_wrap: bool,
    pub style: CellStyle,
    pub origin_mode: bool,
}

/// A single row of terminal cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub(crate) cells: Vec<Cell>,
    pub(crate) wrapped: bool,
}

impl Row {
    /// Creates a new row of `cols` blank cells.
    pub fn new(cols: usize, blank: Cell) -> Self {
        Self {
            cells: vec![blank; cols],
            wrapped: false,
        }
    }

    /// Returns the slice of cells in this row.
    #[inline]
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    /// Returns the number of columns in this row.
    #[inline]
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// Returns `true` if the row has zero columns.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Returns `true` if this row soft-wrapped onto the following row.
    #[inline]
    pub fn is_wrapped(&self) -> bool {
        self.wrapped
    }

    /// Returns the row's visible text with trailing spaces trimmed and wide-char spacers omitted.
    pub fn text_trimmed(&self) -> String {
        let mut out = String::with_capacity(self.cells.len());
        for cell in &self.cells {
            if !cell.style.flags.is_wide_spacer() {
                out.push(cell.c);
            }
        }
        let trimmed_len = out.trim_end_matches(' ').len();
        out.truncate(trimmed_len);
        out
    }

    fn clear_with(&mut self, blank: Cell) {
        self.cells.fill(blank);
        self.wrapped = false;
    }

    fn resize_cols(&mut self, new_cols: usize) {
        self.cells.resize(new_cols, Cell::EMPTY);
        // Ensure we don't leave an orphaned wide-char leading cell at the new right edge.
        if let Some(last) = self.cells.last_mut() {
            if last.style.flags.is_wide() {
                *last = Cell::EMPTY;
            }
        }
    }
}

/// Screen grid with scrollback, scroll region, tab stops, and per-row dirty flags.
#[derive(Debug, Clone)]
pub struct Grid {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    pub(crate) lines: Vec<Row>,
    pub(crate) scrollback: VecDeque<Row>,
    pub(crate) max_scrollback: usize,
    pub(crate) scroll_top: usize,
    pub(crate) scroll_bottom: usize,
    pub(crate) cursor: Cursor,
    pub(crate) saved_cursor: Option<SavedCursor>,
    pub(crate) tab_stops: Vec<bool>,
    pub(crate) dirty: Vec<bool>,
}

impl Grid {
    /// Creates a new grid of `rows` by `cols` (clamped to at least 1x1).
    pub fn new(rows: usize, cols: usize, max_scrollback: usize) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let lines = (0..rows).map(|_| Row::new(cols, Cell::EMPTY)).collect();
        let tab_stops = Self::default_tab_stops(cols);
        Self {
            rows,
            cols,
            lines,
            scrollback: VecDeque::new(),
            max_scrollback,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            cursor: Cursor::default(),
            saved_cursor: None,
            tab_stops,
            dirty: vec![true; rows],
        }
    }

    fn default_tab_stops(cols: usize) -> Vec<bool> {
        (0..cols).map(|c| c > 0 && c % 8 == 0).collect()
    }

    #[inline]
    pub(crate) fn mark_dirty(&mut self, row: usize) {
        if let Some(slot) = self.dirty.get_mut(row) {
            *slot = true;
        }
    }

    #[inline]
    pub(crate) fn mark_all_dirty(&mut self) {
        self.dirty.fill(true);
    }

    /// Resets grid contents, scroll region, cursor, and tab stops while keeping dimensions.
    pub(crate) fn reset(&mut self) {
        for line in &mut self.lines {
            line.clear_with(Cell::EMPTY);
        }
        self.scrollback.clear();
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.cursor = Cursor::default();
        self.saved_cursor = None;
        self.tab_stops = Self::default_tab_stops(self.cols);
        self.mark_all_dirty();
    }

    /// Clears any wide-char partner cell when overwriting `(row, col)`.
    fn clear_wide_overlap(&mut self, row: usize, col: usize, blank: Cell) {
        let cells = &mut self.lines[row].cells;
        if col >= cells.len() {
            return;
        }
        let flags = cells[col].style.flags;
        if flags.is_wide() && col + 1 < cells.len() {
            cells[col + 1] = blank;
        } else if flags.is_wide_spacer() && col > 0 {
            cells[col - 1] = blank;
        }
    }

    /// Writes a printable character at the current cursor position.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn put_char(
        &mut self,
        c: char,
        style: CellStyle,
        hyperlink: u32,
        auto_wrap: bool,
        insert_mode: bool,
        record_scrollback: bool,
    ) {
        let width = UnicodeWidthChar::width(c).unwrap_or(0);
        if width == 0 {
            // Combining / zero-width characters do not advance the cursor.
            return;
        }
        // A 2-column glyph cannot fit in a 1-column terminal; skip cleanly without panicking.
        if width == 2 && self.cols < 2 {
            return;
        }

        if self.cursor.pending_wrap {
            if auto_wrap {
                self.lines[self.cursor.row].wrapped = true;
                self.cursor.col = 0;
                self.cursor.pending_wrap = false;
                self.linefeed(record_scrollback, style);
            } else {
                self.cursor.pending_wrap = false;
                self.cursor.col = self.cols - 1;
            }
        }

        // If a wide character does not fit in the remaining single column, wrap first.
        if width == 2 && self.cursor.col + 1 >= self.cols {
            if auto_wrap {
                let row = self.cursor.row;
                let blank = Cell::blank(style);
                self.clear_wide_overlap(row, self.cursor.col, blank);
                self.lines[row].cells[self.cursor.col] = blank;
                self.lines[row].wrapped = true;
                self.mark_dirty(row);
                self.cursor.col = 0;
                self.linefeed(record_scrollback, style);
            } else {
                return;
            }
        }

        if insert_mode {
            self.insert_blank_chars(width, style);
        }

        let row = self.cursor.row;
        let col = self.cursor.col;
        let blank = Cell::blank(style);
        self.clear_wide_overlap(row, col, blank);

        if width == 2 {
            self.clear_wide_overlap(row, col + 1, blank);
            let mut wide_style = style;
            wide_style.flags.insert(CellFlags::WIDE_CHAR);
            wide_style.flags.remove(CellFlags::WIDE_CHAR_SPACER);
            self.lines[row].cells[col] = Cell {
                c,
                style: wide_style,
                hyperlink,
            };
            let mut spacer = Cell::wide_spacer(style);
            spacer.hyperlink = hyperlink;
            self.lines[row].cells[col + 1] = spacer;
        } else {
            let mut single_style = style;
            single_style.flags.remove(CellFlags::WIDE_CHAR);
            single_style.flags.remove(CellFlags::WIDE_CHAR_SPACER);
            self.lines[row].cells[col] = Cell {
                c,
                style: single_style,
                hyperlink,
            };
        }
        self.mark_dirty(row);

        if col + width >= self.cols {
            self.cursor.col = self.cols - 1;
            self.cursor.pending_wrap = auto_wrap;
        } else {
            self.cursor.col = col + width;
            self.cursor.pending_wrap = false;
        }
    }

    /// Moves cursor down one line, scrolling the active scroll region if at its bottom.
    pub(crate) fn linefeed(&mut self, record_scrollback: bool, style: CellStyle) {
        self.cursor.pending_wrap = false;
        if self.cursor.row == self.scroll_bottom {
            self.scroll_up(1, record_scrollback, style);
        } else if self.cursor.row + 1 < self.rows {
            self.cursor.row += 1;
        }
    }

    /// Moves cursor up one line, scrolling down if at the top of the scroll region (RI / `ESC M`).
    pub(crate) fn reverse_index(&mut self, style: CellStyle) {
        self.cursor.pending_wrap = false;
        if self.cursor.row == self.scroll_top {
            self.scroll_down(1, style);
        } else if self.cursor.row > 0 {
            self.cursor.row -= 1;
        }
    }

    /// Scrolls the active scroll region up by `count` lines, inserting blank lines at the bottom.
    pub(crate) fn scroll_up(&mut self, count: usize, record_scrollback: bool, style: CellStyle) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom;
        let region_len = bottom - top + 1;
        let count = count.min(region_len);
        if count == 0 {
            return;
        }

        let blank = Cell::blank(style);
        let full_screen = top == 0 && bottom == self.rows - 1;

        if full_screen && record_scrollback && self.max_scrollback > 0 {
            for row in self.lines.iter().take(count) {
                if self.scrollback.len() == self.max_scrollback {
                    self.scrollback.pop_front();
                }
                self.scrollback.push_back(row.clone());
            }
        }

        // Rotate existing rows in-place to reuse their `Vec<Cell>` allocations.
        self.lines[top..=bottom].rotate_left(count);
        for row in &mut self.lines[(bottom + 1 - count)..=bottom] {
            row.clear_with(blank);
        }
        for r in top..=bottom {
            self.mark_dirty(r);
        }
    }

    /// Scrolls the active scroll region down by `count` lines, inserting blank lines at the top.
    pub(crate) fn scroll_down(&mut self, count: usize, style: CellStyle) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom;
        let region_len = bottom - top + 1;
        let count = count.min(region_len);
        if count == 0 {
            return;
        }

        let blank = Cell::blank(style);
        self.lines[top..=bottom].rotate_right(count);
        for row in &mut self.lines[top..(top + count)] {
            row.clear_with(blank);
        }
        for r in top..=bottom {
            self.mark_dirty(r);
        }
    }

    /// Sets the vertical scroll region (`DECSTBM`), 0-based inclusive bounds.
    pub(crate) fn set_scroll_region(&mut self, top: usize, bottom: usize, origin_mode: bool) {
        let top = top.min(self.rows - 1);
        let bottom = bottom.min(self.rows - 1);
        if top < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = self.rows - 1;
        }
        self.move_cursor_to(0, 0, origin_mode);
    }

    /// Moves cursor to 0-based `(row, col)`, respecting `origin_mode` (`DECOM`).
    pub(crate) fn move_cursor_to(&mut self, row: usize, col: usize, origin_mode: bool) {
        self.cursor.pending_wrap = false;
        let (min_row, max_row) = if origin_mode {
            (self.scroll_top, self.scroll_bottom)
        } else {
            (0, self.rows - 1)
        };
        let target_row = if origin_mode {
            min_row.saturating_add(row).min(max_row)
        } else {
            row.min(max_row)
        };
        self.cursor.row = target_row;
        self.cursor.col = col.min(self.cols - 1);
    }

    /// Moves cursor vertically within bounds (respecting scroll region when inside it).
    pub(crate) fn move_cursor_up(&mut self, count: usize) {
        self.cursor.pending_wrap = false;
        let min_row = if self.cursor.row >= self.scroll_top {
            self.scroll_top
        } else {
            0
        };
        self.cursor.row = self.cursor.row.saturating_sub(count).max(min_row);
    }

    /// Moves cursor down within bounds (respecting scroll region when inside it).
    pub(crate) fn move_cursor_down(&mut self, count: usize) {
        self.cursor.pending_wrap = false;
        let max_row = if self.cursor.row <= self.scroll_bottom {
            self.scroll_bottom
        } else {
            self.rows - 1
        };
        self.cursor.row = self.cursor.row.saturating_add(count).min(max_row);
    }

    /// Moves cursor right by `count`, clamped to last column.
    pub(crate) fn move_cursor_right(&mut self, count: usize) {
        self.cursor.pending_wrap = false;
        self.cursor.col = self.cursor.col.saturating_add(count).min(self.cols - 1);
    }

    /// Moves cursor left by `count`, clamped to column 0.
    pub(crate) fn move_cursor_left(&mut self, count: usize) {
        self.cursor.pending_wrap = false;
        self.cursor.col = self.cursor.col.saturating_sub(count);
    }

    /// Erases part or all of the display (`ED` / `CSI Ps J`).
    pub(crate) fn erase_display(&mut self, mode: u16, style: CellStyle) {
        let blank = Cell::blank(style);
        let row = self.cursor.row;
        let col = self.cursor.col;
        match mode {
            0 => {
                // Cursor to end of display.
                self.erase_line(0, style);
                for r in (row + 1)..self.rows {
                    self.lines[r].clear_with(blank);
                    self.mark_dirty(r);
                }
            }
            1 => {
                // Start of display to cursor.
                for r in 0..row {
                    self.lines[r].clear_with(blank);
                    self.mark_dirty(r);
                }
                self.erase_line(1, style);
            }
            2 => {
                // Entire display.
                for r in 0..self.rows {
                    self.lines[r].clear_with(blank);
                    self.mark_dirty(r);
                }
            }
            3 => {
                // Erase scrollback buffer (xterm extension).
                self.scrollback.clear();
            }
            _ => {
                let _ = col;
            }
        }
    }

    /// Erases part or all of the current line (`EL` / `CSI Ps K`).
    pub(crate) fn erase_line(&mut self, mode: u16, style: CellStyle) {
        let blank = Cell::blank(style);
        let row = self.cursor.row;
        let col = self.cursor.col;
        match mode {
            0 => {
                // Cursor to end of line.
                self.clear_wide_overlap(row, col, blank);
                self.lines[row].cells[col..].fill(blank);
                self.lines[row].wrapped = false;
                self.mark_dirty(row);
            }
            1 => {
                // Start of line to cursor (inclusive).
                self.clear_wide_overlap(row, col, blank);
                self.lines[row].cells[..=col].fill(blank);
                self.mark_dirty(row);
            }
            2 => {
                // Entire line.
                self.lines[row].clear_with(blank);
                self.mark_dirty(row);
            }
            _ => {}
        }
    }

    /// Erases `count` characters starting at the cursor without shifting (`ECH` / `CSI Ps X`).
    pub(crate) fn erase_chars(&mut self, count: usize, style: CellStyle) {
        let blank = Cell::blank(style);
        let row = self.cursor.row;
        let start = self.cursor.col;
        let end = (start + count).min(self.cols);
        if start >= end {
            return;
        }
        self.clear_wide_overlap(row, start, blank);
        self.clear_wide_overlap(row, end - 1, blank);
        self.lines[row].cells[start..end].fill(blank);
        self.mark_dirty(row);
    }

    /// Inserts `count` blank characters at the cursor, shifting right (`ICH` / `CSI Ps @`).
    pub(crate) fn insert_blank_chars(&mut self, count: usize, style: CellStyle) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        let blank = Cell::blank(style);
        let remaining = self.cols - col;
        let count = count.min(remaining);
        if count == 0 {
            return;
        }
        self.clear_wide_overlap(row, col, blank);
        self.lines[row].cells[col..].rotate_right(count);
        self.lines[row].cells[col..(col + count)].fill(blank);
        if let Some(last) = self.lines[row].cells.last_mut() {
            if last.style.flags.is_wide() {
                *last = blank;
            }
        }
        self.lines[row].wrapped = false;
        self.mark_dirty(row);
    }

    /// Deletes `count` characters at the cursor, shifting left (`DCH` / `CSI Ps P`).
    pub(crate) fn delete_chars(&mut self, count: usize, style: CellStyle) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        let blank = Cell::blank(style);
        let remaining = self.cols - col;
        let count = count.min(remaining);
        if count == 0 {
            return;
        }
        self.clear_wide_overlap(row, col, blank);
        self.clear_wide_overlap(row, col + count - 1, blank);
        self.lines[row].cells[col..].rotate_left(count);
        let fill_start = self.cols - count;
        self.lines[row].cells[fill_start..].fill(blank);
        self.lines[row].wrapped = false;
        self.mark_dirty(row);
    }

    /// Inserts `count` blank lines at the cursor row within the scroll region (`IL` / `CSI Ps L`).
    pub(crate) fn insert_lines(&mut self, count: usize, style: CellStyle) {
        if self.cursor.row < self.scroll_top || self.cursor.row > self.scroll_bottom {
            return;
        }
        let saved_top = self.scroll_top;
        self.scroll_top = self.cursor.row;
        self.scroll_down(count, style);
        self.scroll_top = saved_top;
        self.cursor.col = 0;
        self.cursor.pending_wrap = false;
    }

    /// Deletes `count` lines at the cursor row within the scroll region (`DL` / `CSI Ps M`).
    pub(crate) fn delete_lines(&mut self, count: usize, style: CellStyle) {
        if self.cursor.row < self.scroll_top || self.cursor.row > self.scroll_bottom {
            return;
        }
        let saved_top = self.scroll_top;
        self.scroll_top = self.cursor.row;
        self.scroll_up(count, false, style);
        self.scroll_top = saved_top;
        self.cursor.col = 0;
        self.cursor.pending_wrap = false;
    }

    /// Advances cursor to the `count`-th next tab stop.
    pub(crate) fn tab_forward(&mut self, count: usize) {
        self.cursor.pending_wrap = false;
        for _ in 0..count {
            let mut next = self.cursor.col + 1;
            while next < self.cols && !self.tab_stops[next] {
                next += 1;
            }
            self.cursor.col = next.min(self.cols - 1);
            if self.cursor.col == self.cols - 1 {
                break;
            }
        }
    }

    /// Moves cursor backward to the `count`-th previous tab stop.
    pub(crate) fn tab_backward(&mut self, count: usize) {
        self.cursor.pending_wrap = false;
        for _ in 0..count {
            if self.cursor.col == 0 {
                break;
            }
            let mut prev = self.cursor.col - 1;
            while prev > 0 && !self.tab_stops[prev] {
                prev -= 1;
            }
            self.cursor.col = prev;
        }
    }

    /// Sets a horizontal tab stop at the current cursor column (`HTS` / `ESC H`).
    pub(crate) fn set_tab_stop(&mut self) {
        if let Some(stop) = self.tab_stops.get_mut(self.cursor.col) {
            *stop = true;
        }
    }

    /// Clears tab stops (`TBC` / `CSI Ps g`): 0 = current column, 3 = all columns.
    pub(crate) fn clear_tab_stop(&mut self, mode: u16) {
        match mode {
            0 => {
                if let Some(stop) = self.tab_stops.get_mut(self.cursor.col) {
                    *stop = false;
                }
            }
            3 => self.tab_stops.fill(false),
            _ => {}
        }
    }

    /// Saves cursor position, style, and origin mode (`DECSC`).
    pub(crate) fn save_cursor(&mut self, style: CellStyle, origin_mode: bool) {
        self.saved_cursor = Some(SavedCursor {
            row: self.cursor.row,
            col: self.cursor.col,
            pending_wrap: self.cursor.pending_wrap,
            style,
            origin_mode,
        });
    }

    /// Restores the previously saved cursor, returning its saved style and origin mode if any.
    pub(crate) fn restore_cursor(&mut self) -> Option<(CellStyle, bool)> {
        let saved = self.saved_cursor?;
        self.cursor.row = saved.row.min(self.rows - 1);
        self.cursor.col = saved.col.min(self.cols - 1);
        self.cursor.pending_wrap = saved.pending_wrap;
        Some((saved.style, saved.origin_mode))
    }

    /// Resizes the grid to `new_rows` by `new_cols` (clamped to at least 1x1).
    ///
    /// On primary grids (`max_scrollback > 0`), changing column width reflows soft-wrapped lines
    /// and preserves the cursor's logical position.
    pub(crate) fn resize(&mut self, new_rows: usize, new_cols: usize) {
        let new_rows = new_rows.max(1);
        let new_cols = new_cols.max(1);
        if new_rows == self.rows && new_cols == self.cols {
            return;
        }

        if self.max_scrollback > 0 && new_cols != self.cols {
            self.reflow_resize(new_rows, new_cols);
            return;
        }

        if new_cols != self.cols {
            for row in &mut self.lines {
                row.resize_cols(new_cols);
            }
            self.tab_stops = Self::default_tab_stops(new_cols);
        }

        if new_rows > self.rows {
            let extra = new_rows - self.rows;
            self.lines
                .extend((0..extra).map(|_| Row::new(new_cols, Cell::EMPTY)));
        } else if new_rows < self.rows {
            self.lines.truncate(new_rows);
        }

        self.rows = new_rows;
        self.cols = new_cols;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.cursor.row = self.cursor.row.min(new_rows - 1);
        self.cursor.col = self.cursor.col.min(new_cols - 1);
        self.cursor.pending_wrap = false;
        self.dirty = vec![true; new_rows];
    }

    fn reflow_resize(&mut self, new_rows: usize, new_cols: usize) {
        let old_sb_len = self.scrollback.len();
        let cursor_abs_row = old_sb_len + self.cursor.row;
        let cursor_col = self.cursor.col;

        // Collect all physical rows in order (scrollback + active screen).
        let mut all_rows: Vec<Row> = Vec::with_capacity(old_sb_len + self.rows);
        all_rows.extend(self.scrollback.drain(..));
        all_rows.extend(self.lines.drain(..));

        // Trim trailing completely blank rows below the cursor so shrinking/widening doesn't
        // push empty bottom rows into scrollback.
        let mut active_end = all_rows.len();
        while active_end > cursor_abs_row + 1 {
            let row = &all_rows[active_end - 1];
            if !row.wrapped && row.cells.iter().all(|c| *c == Cell::EMPTY) {
                active_end -= 1;
            } else {
                break;
            }
        }
        all_rows.truncate(active_end);

        let mut reflowed: Vec<Row> = Vec::with_capacity(all_rows.len());
        let mut new_cursor_abs_row = 0usize;
        let mut new_cursor_col = 0usize;
        let mut cursor_placed = false;

        let mut i = 0usize;
        while i < all_rows.len() {
            let group_start = i;
            while i + 1 < all_rows.len() && all_rows[i].wrapped {
                i += 1;
            }
            let group_end = i;
            i += 1;

            // Flatten logical line cells and track cursor offset within this logical line.
            let mut logical_cells: Vec<Cell> = Vec::new();
            let mut cursor_logical_idx: Option<usize> = None;

            for (offset_row, row) in all_rows[group_start..=group_end].iter().enumerate() {
                let abs_r = group_start + offset_row;
                let is_last = abs_r == group_end;
                let mut row_len = row.cells.len();
                if is_last {
                    while row_len > 0 && row.cells[row_len - 1] == Cell::EMPTY {
                        row_len -= 1;
                    }
                }
                if abs_r == cursor_abs_row {
                    let target_len = row_len.max(cursor_col.min(row.cells.len()));
                    cursor_logical_idx = Some(logical_cells.len() + cursor_col);
                    logical_cells.extend_from_slice(&row.cells[..target_len]);
                } else {
                    logical_cells.extend_from_slice(&row.cells[..row_len]);
                }
            }

            // Re-wrap logical_cells into rows of `new_cols`.
            let mut current = Row::new(new_cols, Cell::EMPTY);
            let mut col = 0usize;

            for (idx, &cell) in logical_cells.iter().enumerate() {
                if cursor_logical_idx == Some(idx) {
                    new_cursor_abs_row = reflowed.len();
                    new_cursor_col = col.min(new_cols - 1);
                    cursor_placed = true;
                }
                if cell.style.flags.is_wide_spacer() {
                    continue;
                }
                let width = if cell.style.flags.is_wide() && new_cols >= 2 {
                    2
                } else {
                    1
                };
                if col + width > new_cols {
                    current.wrapped = true;
                    reflowed.push(current);
                    current = Row::new(new_cols, Cell::EMPTY);
                    col = 0;
                    if cursor_logical_idx == Some(idx) {
                        new_cursor_abs_row = reflowed.len();
                        new_cursor_col = 0;
                    }
                }
                if width == 2 {
                    current.cells[col] = cell;
                    current.cells[col + 1] = Cell::wide_spacer(cell.style);
                } else {
                    let mut single = cell;
                    single.style.flags.remove(CellFlags::WIDE_CHAR);
                    single.style.flags.remove(CellFlags::WIDE_CHAR_SPACER);
                    current.cells[col] = single;
                }
                col += width;
            }

            if cursor_logical_idx == Some(logical_cells.len()) {
                if col >= new_cols {
                    current.wrapped = true;
                    reflowed.push(current);
                    current = Row::new(new_cols, Cell::EMPTY);
                    col = 0;
                }
                new_cursor_abs_row = reflowed.len();
                new_cursor_col = col.min(new_cols - 1);
                cursor_placed = true;
            }

            reflowed.push(current);
        }

        if reflowed.is_empty() {
            reflowed.push(Row::new(new_cols, Cell::EMPTY));
        }

        // Split reflowed rows into scrollback (top) and active screen (bottom `new_rows`).
        let sb_count = reflowed.len().saturating_sub(new_rows);
        let drop_count = sb_count.saturating_sub(self.max_scrollback);

        self.scrollback.clear();
        self.scrollback
            .extend(reflowed.drain(..sb_count).skip(drop_count));

        self.lines = reflowed;
        while self.lines.len() < new_rows {
            self.lines.push(Row::new(new_cols, Cell::EMPTY));
        }

        self.rows = new_rows;
        self.cols = new_cols;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.tab_stops = Self::default_tab_stops(new_cols);
        if cursor_placed {
            let screen_row = new_cursor_abs_row.saturating_sub(sb_count);
            self.cursor.row = screen_row.min(new_rows - 1);
            self.cursor.col = new_cursor_col.min(new_cols - 1);
        } else {
            self.cursor.row = self.cursor.row.min(new_rows - 1);
            self.cursor.col = self.cursor.col.min(new_cols - 1);
        }
        self.cursor.pending_wrap = false;
        self.dirty = vec![true; new_rows];
    }
}
