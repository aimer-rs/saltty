//! Vertical scroll shift detection between two alternate-screen frames.

use crate::terminal::{Cell, CellFlags, Row, TermColor};

/// A detected vertical scroll shift within an alternate-screen TUI frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DetectedShift {
    /// Inclusive row band `[top_row..=bottom_row]` to animate (including entering edge rows).
    pub top_row: usize,
    pub bottom_row: usize,
    /// Inclusive column span `[left_col..=right_col]` of the scrolled content.
    pub left_col: usize,
    pub right_col: usize,
    /// Signed row delta (`+k` = content moved down / scrolled up; `-k` = content moved up).
    pub shift: isize,
}

impl DetectedShift {
    /// Largest per-frame jump recognized. A flick makes TUI apps move several rows per redraw.
    const MAX_SHIFT_ROWS: isize = 12;
    const MIN_MATCHED_ROWS: usize = 3;

    /// Number of rows in the band.
    pub(crate) fn height(&self) -> usize {
        self.bottom_row - self.top_row + 1
    }
}

/// Stands in the character grid for a cell that may belong to a floating overlay. An overlay stays
/// put while the content under it moves, so it says nothing about whether its row scrolled.
const FLOATING: char = '\0';

/// Whether a cell stands out from `base`, the background the app paints the screen with.
fn is_highlighted(cell: &Cell, base: TermColor) -> bool {
    cell.style.bg != base || cell.style.flags.contains(CellFlags::INVERSE)
}

/// The background most of the screen has. A themed app paints its own on every cell, so the
/// terminal's default cannot be assumed. Judged from a few columns of each row.
pub(crate) fn base_background(rows: &[Row]) -> TermColor {
    // Boyer-Moore majority vote: finds the majority without counting every colour.
    let (mut base, mut lead) = (TermColor::Default, 0usize);
    for row in rows {
        let cells = row.cells();
        for quarter in 1..=4 {
            let Some(cell) = cells.get((cells.len() * quarter / 4).saturating_sub(1)) else {
                continue;
            };
            if lead == 0 {
                base = cell.style.bg;
            }
            if cell.style.bg == base {
                lead += 1;
            } else {
                lead -= 1;
            }
        }
    }
    base
}

/// Replaces the characters of short highlighted runs in one row of the grid with a wildcard.
pub(crate) fn mask_floating(cells: &[Cell], chars: &mut [char], base: TermColor) {
    let width = chars.len();
    let mut start = 0;
    for col in 0..=width {
        if col < width && cells.get(col).is_some_and(|cell| is_highlighted(cell, base)) {
            continue;
        }
        let len = col - start;
        if len >= 2 && len * 2 < width {
            chars[start..col].fill(FLOATING);
        }
        start = col + 1;
    }
}

/// Whether most of the row has a background of its own, as headers and status bars do.
pub(crate) fn is_bar(row: &Row, base: TermColor) -> bool {
    row.cells().iter().filter(|cell| is_highlighted(cell, base)).count() * 2 > row.cells().len()
}

pub(crate) fn is_blank(chars: &[char]) -> bool {
    chars.iter().all(|&c| c == ' ' || c == FLOATING)
}

/// Whether two grid rows show the same text, wildcards matching anything.
pub(crate) fn same_line(a: &[char], b: &[char]) -> bool {
    a == b || a.iter().zip(b).all(|(&x, &y)| x == y || x == FLOATING || y == FLOATING)
}

/// A contiguous run of stationary floating cells inside an animated scroll band that must
/// stay completely unmoving on top of the sliding content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StationarySpan {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

impl StationarySpan {
    pub(crate) fn contains(&self, row: usize, col: usize) -> bool {
        self.row == row && (self.start_col..=self.end_col).contains(&col)
    }
}

/// Whether two rows show the same characters in every column of `band` that `skip` does not
/// exclude.
pub(crate) fn same_text(a: &Row, b: &Row, band: DetectedShift, skip: impl Fn(usize) -> bool) -> bool {
    (band.left_col..=band.right_col)
        .filter(|&col| !skip(col))
        .all(|col| a.cells().get(col).map(|cell| cell.c) == b.cells().get(col).map(|cell| cell.c))
}

/// Finds floating overlays (pills, popups) inside `band`: short runs of cells with their own
/// background that did not scroll with the content around them. Such a run either stayed
/// identical in place, or appeared on a line that otherwise scrolled there from `source(row)`.
///
/// Plain text is never treated as an overlay, since newly entered text often repeats a few
/// characters of what was there before. A run of half the band or wider is a content row with a
/// background (a prompt bar, a diff line), not something floating.
pub(crate) fn collect_stationary_spans<'a>(
    prev: &[Row],
    curr: &[Row],
    band: DetectedShift,
    base: TermColor,
    source: impl Fn(usize) -> Option<&'a Row>,
    spans: &mut Vec<StationarySpan>,
) {
    spans.clear();
    let width = band.right_col - band.left_col + 1;
    for row in band.top_row..=band.bottom_row {
        let (Some(curr_row), Some(prev_row)) = (curr.get(row), prev.get(row)) else {
            continue;
        };
        let source = source(row);
        let cells = curr_row.cells();
        let end_col = (band.right_col + 1).min(cells.len());
        let mut start = band.left_col;
        while start < end_col {
            if !is_highlighted(&cells[start], base) {
                start += 1;
                continue;
            }
            let bg = cells[start].style.bg;
            let mut end = start + 1;
            while end < end_col && is_highlighted(&cells[end], base) && cells[end].style.bg == bg {
                end += 1;
            }
            let run = start..end;
            start = end;
            if run.len() < 2 || run.len() * 2 >= width {
                continue;
            }
            let here = &cells[run.clone()];
            // Text that is where the scroll would put it moved with the content, even if its
            // colours changed on the way, as a cursor line or a highlighted word does.
            let scrolled_here = source
                .and_then(|src| src.cells().get(run.clone()))
                .is_some_and(|there| there.iter().map(|c| c.c).eq(here.iter().map(|c| c.c)));
            if scrolled_here {
                continue;
            }
            let stayed = prev_row.cells().get(run.clone()) == Some(here);
            if stayed
                || source.is_some_and(|src| {
                    same_text(src, curr_row, band, |col| run.contains(&col))
                })
            {
                spans.push(StationarySpan { row, start_col: run.start, end_col: run.end - 1 });
            }
        }
    }
}

/// Detects the dominant contiguous vertical cell shift (`1..=12` rows) between `prev` and `curr`.
pub(crate) fn detect_vertical_shift(
    prev: &[char],
    curr: &[char],
    rows: usize,
    cols: usize,
) -> Option<DetectedShift> {
    if rows < 4 || cols == 0 || prev.len() != rows * cols || curr.len() != rows * cols {
        return None;
    }
    // Typing and spinners redraw a row or two. Too few to prove a shift, so skip the search.
    let changed_rows = prev
        .chunks_exact(cols)
        .zip(curr.chunks_exact(cols))
        .filter(|(before, after)| before != after)
        .count();
    if changed_rows < DetectedShift::MIN_MATCHED_ROWS {
        return None;
    }

    let mut best: Option<(DetectedShift, usize)> = None;

    for abs_shift in 1..=DetectedShift::MAX_SHIFT_ROWS {
        for shift in [-abs_shift, abs_shift] {
            if let Some((candidate, score)) = evaluate_shift(prev, curr, rows, cols, shift) {
                let is_better = match best {
                    None => true,
                    Some((prev_best, prev_score)) => {
                        score > prev_score
                            || (score == prev_score
                                && candidate.shift.abs() < prev_best.shift.abs())
                    }
                };
                if is_better {
                    best = Some((candidate, score));
                }
            }
        }
    }

    best.map(|(band, _)| band)
}

/// A contiguous run of rows that agree with one candidate shift.
#[derive(Clone, Copy)]
struct Run {
    top: usize,
    bottom: usize,
    /// Rows that changed and match the shift. Neutral rows are not counted.
    matched_rows: usize,
    score: usize,
    left: usize,
    right: usize,
}

impl Run {
    /// A run that has no evidence yet, so its column span is still empty.
    fn at(row: usize, cols: usize) -> Self {
        Self { top: row, bottom: row, matched_rows: 0, score: 0, left: cols, right: 0 }
    }
}

fn evaluate_shift(
    prev: &[char],
    curr: &[char],
    rows: usize,
    cols: usize,
    shift: isize,
) -> Option<(DetectedShift, usize)> {
    let mut best_run: Option<Run> = None;
    let mut cur_run: Option<Run> = None;
    let mut gap_rows = 0usize;

    for r in 0..rows {
        let src_r = r as isize - shift;
        if src_r < 0 || src_r >= rows as isize {
            flush_run(&mut cur_run, &mut best_run);
            gap_rows = 0;
            continue;
        }
        let src_r = src_r as usize;
        let curr_row = &curr[r * cols..(r + 1) * cols];
        let prev_same = &prev[r * cols..(r + 1) * cols];
        let prev_shifted = &prev[src_r * cols..(src_r + 1) * cols];

        let mut changed_non_space = 0usize;
        let mut changed_matched = 0usize;
        let mut row_left = cols;
        let mut row_right = 0usize;
        let mut all_blank = true;

        for c in 0..cols {
            let ch = curr_row[c];
            if ch == FLOATING {
                continue;
            }
            if ch != ' ' {
                all_blank = false;
            }
            if ch == prev_same[c] || prev_same[c] == FLOATING || prev_shifted[c] == FLOATING {
                continue;
            }
            if ch != ' ' {
                changed_non_space += 1;
                if ch == prev_shifted[c] {
                    changed_matched += 1;
                    row_left = row_left.min(c);
                    row_right = row_right.max(c);
                }
            }
        }

        let is_shifted_row =
            changed_matched >= 1 && changed_matched * 5 >= changed_non_space * 3;

        if is_shifted_row {
            while row_left > 0 {
                let c = row_left - 1;
                let ch = curr_row[c];
                if ch != ' ' && ch != FLOATING && ch == prev_same[c] && ch != prev_shifted[c] {
                    break;
                }
                if ch == ' ' && prev_same[c] == ' ' && prev_shifted[c] == ' ' {
                    break;
                }
                row_left = c;
            }

            gap_rows = 0;
            let run = cur_run.get_or_insert(Run::at(r, cols));
            run.bottom = r;
            run.matched_rows += 1;
            // A row copied exactly is far stronger evidence than a few changed characters that
            // agree, which numbered or repetitive lines produce at many wrong distances.
            run.score += if same_line(curr_row, prev_shifted) {
                curr_row.iter().filter(|&&ch| ch != ' ' && ch != FLOATING).count()
            } else {
                changed_matched
            };
            run.left = run.left.min(row_left);
            run.right = run.right.max(row_right);
        } else if same_line(curr_row, prev_shifted) {
            // Blank rows and rows that repeat in place agree with the shift without proving it.
            gap_rows = 0;
            cur_run.get_or_insert(Run::at(r, cols)).bottom = r;
        } else if all_blank && cur_run.is_some() && gap_rows < 2 {
            gap_rows += 1;
            if let Some(run) = cur_run.as_mut() {
                run.bottom = r;
            }
        } else {
            flush_run(&mut cur_run, &mut best_run);
            gap_rows = 0;
        }
    }
    flush_run(&mut cur_run, &mut best_run);

    let Run { mut top, mut bottom, matched_rows, score, left: mut left_col, right: mut right_col } =
        best_run?;
    if matched_rows < DetectedShift::MIN_MATCHED_ROWS || left_col > right_col {
        return None;
    }

    if !has_stationary_sidebar(prev, curr, cols, top, bottom, shift, 0..left_col) {
        left_col = 0;
    }
    if !has_stationary_sidebar(prev, curr, cols, top, bottom, shift, (right_col + 1)..cols) {
        right_col = cols - 1;
    }

    let abs_s = shift.unsigned_abs();
    if shift > 0 {
        for _ in 0..abs_s {
            if top == 0 {
                break;
            }
            let cand = top - 1;
            if row_may_enter(prev, curr, cols, cand, left_col, right_col) {
                top = cand;
            } else {
                break;
            }
        }
    } else {
        for _ in 0..abs_s {
            if bottom + 1 >= rows {
                break;
            }
            let cand = bottom + 1;
            if row_may_enter(prev, curr, cols, cand, left_col, right_col) {
                bottom = cand;
            } else {
                break;
            }
        }
    }

    Some((
        DetectedShift {
            top_row: top,
            bottom_row: bottom,
            left_col,
            right_col,
            shift,
        },
        score,
    ))
}

fn has_stationary_sidebar(
    prev: &[char],
    curr: &[char],
    cols: usize,
    top: usize,
    bottom: usize,
    shift: isize,
    col_range: std::ops::Range<usize>,
) -> bool {
    if col_range.is_empty() {
        return false;
    }
    let rows = prev.len() / cols;
    let mut stationary_rows = 0usize;
    for r in top..=bottom {
        let src_r = r as isize - shift;
        if src_r < 0 || src_r >= rows as isize {
            continue;
        }
        let src_r = src_r as usize;
        let base = r * cols;
        let src_base = src_r * cols;
        let has_stationary = col_range.clone().any(|c| {
            let ch = curr[base + c];
            ch != ' ' && ch != FLOATING && ch == prev[base + c] && ch != prev[src_base + c]
        });
        if has_stationary {
            stationary_rows += 1;
        }
    }
    stationary_rows >= 2
}

fn flush_run(cur: &mut Option<Run>, best: &mut Option<Run>) {
    if let Some(run) = cur.take()
        && best.is_none_or(|prev| run.score > prev.score)
    {
        *best = Some(run);
    }
}

/// Whether `row` can belong to the entering edge: it was redrawn, or it is blank in both frames.
fn row_may_enter(
    prev: &[char],
    curr: &[char],
    cols: usize,
    row: usize,
    left_col: usize,
    right_col: usize,
) -> bool {
    let span = row * cols + left_col..=row * cols + right_col;
    !same_line(&prev[span.clone()], &curr[span.clone()]) || is_blank(&curr[span])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid_from_lines(lines: &[&str], cols: usize) -> Vec<char> {
        let mut out = Vec::with_capacity(lines.len() * cols);
        for line in lines {
            let mut chars = line.chars();
            for _ in 0..cols {
                out.push(chars.next().unwrap_or(' '));
            }
        }
        out
    }

    #[test]
    fn detects_vertical_scroll_full_width_while_excluding_header_and_status_bar() {
        let prev = grid_from_lines(
            &[
                "HEADER TITLE        ",
                "  - line 01 alpha   ",
                "  - line 02 beta    ",
                "  - line 03 gamma   ",
                "  - line 04 delta   ",
                "  - line 05 epsilon ",
                "STATUS: NORMAL      ",
            ],
            20,
        );
        let curr = grid_from_lines(
            &[
                "HEADER TITLE        ",
                "  - line 02 beta    ",
                "  - line 03 gamma   ",
                "  - line 04 delta   ",
                "  - line 05 epsilon ",
                "  - line 06 zeta    ",
                "STATUS: NORMAL      ",
            ],
            20,
        );

        let detected = detect_vertical_shift(&prev, &curr, 7, 20).expect("should detect shift");
        assert_eq!(detected.shift, -1);
        assert_eq!(detected.top_row, 1);
        assert_eq!(detected.bottom_row, 5);
        assert_eq!(detected.left_col, 0);
        assert_eq!(detected.right_col, 19);
    }

    #[test]
    fn isolates_vertical_split_pane_without_moving_stationary_sidebar() {
        let prev = grid_from_lines(
            &[
                "TREE | fn alpha()   ",
                "src/ | fn beta()    ",
                "lib  | fn gamma()   ",
                "mod  | fn delta()   ",
                "end  | fn epsilon() ",
            ],
            20,
        );
        let curr = grid_from_lines(
            &[
                "TREE | fn zero()    ",
                "src/ | fn alpha()   ",
                "lib  | fn beta()    ",
                "mod  | fn gamma()   ",
                "end  | fn delta()   ",
            ],
            20,
        );

        let detected = detect_vertical_shift(&prev, &curr, 5, 20).expect("should detect shift");
        assert_eq!(detected.shift, 1);
        assert_eq!(detected.top_row, 0);
        assert_eq!(detected.bottom_row, 4);
        assert!(detected.left_col >= 7);
        assert_eq!(detected.right_col, 19);
    }

    #[test]
    fn detects_fast_six_row_tui_scroll_shift() {
        let prev_lines: Vec<String> = (0..14).map(|i| format!("content line {i:02}    ")).collect();
        let curr_lines: Vec<String> = (6..20).map(|i| format!("content line {i:02}    ")).collect();
        let prev_refs: Vec<&str> = prev_lines.iter().map(String::as_str).collect();
        let curr_refs: Vec<&str> = curr_lines.iter().map(String::as_str).collect();
        let prev = grid_from_lines(&prev_refs, 19);
        let curr = grid_from_lines(&curr_refs, 19);

        let detected = detect_vertical_shift(&prev, &curr, 14, 19).expect("should detect 6-row shift");
        assert_eq!(detected.shift, -6);
        assert_eq!(detected.top_row, 0);
        assert_eq!(detected.bottom_row, 13);
    }

    #[test]
    fn ignores_single_line_edits_and_unrelated_full_redraws() {
        let prev = grid_from_lines(
            &[
                "line 01 alpha       ",
                "line 02 beta        ",
                "line 03 gamma       ",
                "line 04 delta       ",
                "clock: 12:00:01     ",
            ],
            20,
        );
        let clock_tick = grid_from_lines(
            &[
                "line 01 alpha       ",
                "line 02 beta        ",
                "line 03 gamma       ",
                "line 04 delta       ",
                "clock: 12:00:02     ",
            ],
            20,
        );
        assert!(detect_vertical_shift(&prev, &clock_tick, 5, 20).is_none());
    }

    #[test]
    fn a_row_repeating_in_place_does_not_split_the_scroll_region() {
        let prev = grid_from_lines(
            &["aaaa one", "bbbb two", "  ran 1", "cccc three", "  ran 1", "dddd four", "eeee five", "ffff six"],
            12,
        );
        let curr = grid_from_lines(
            &["  ran 1", "cccc three", "  ran 1", "dddd four", "eeee five", "ffff six", "gggg seven", "hhhh eight"],
            12,
        );
        let detected = detect_vertical_shift(&prev, &curr, 8, 12).expect("should detect shift");
        assert_eq!((detected.shift, detected.top_row, detected.bottom_row), (-2, 0, 7));
    }

    #[test]
    fn detects_a_flick_of_ten_rows_in_one_frame() {
        let prev: Vec<String> = (0..16).map(|i| format!("content line {i:02}")).collect();
        let curr: Vec<String> = (10..26).map(|i| format!("content line {i:02}")).collect();
        let prev: Vec<&str> = prev.iter().map(String::as_str).collect();
        let curr: Vec<&str> = curr.iter().map(String::as_str).collect();
        let detected = detect_vertical_shift(
            &grid_from_lines(&prev, 16),
            &grid_from_lines(&curr, 16),
            16,
            16,
        )
        .expect("should detect 10-row shift");
        assert_eq!(detected.shift, -10);
    }
}
