//! Visual-only smooth scroll animation for alternate-screen TUI apps.
//!
//! A TUI scrolls by redrawing its content a whole number of rows away. Each complete frame is
//! compared with the one before it, and a detected shift displaces the moved band back to where it
//! was, then a velocity-preserving critically damped spring brings it home. Rows that leave the
//! band are kept in a strip above and below it, so shifts that arrive mid-slide add up into one
//! continuous motion instead of snapping. The strip outlives the slide: it is also the memory of
//! what floating overlays cover, since the app never sends the text hidden under them.
//!
//! The animator also owns the frame being shown: a redraw that is still arriving (DEC synchronized
//! output, or a hidden cursor that was visible before) is held back, so half-drawn frames are
//! neither painted nor diffed.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Duration, Instant};

use super::tui_shift::{
    DetectedShift, StationarySpan, base_background, collect_stationary_spans,
    detect_vertical_shift, is_bar, is_blank, mask_floating, same_line, same_text,
};
use crate::terminal::{Cell, Row, TermColor, Terminal};

/// Active slide state needed to paint a gap-free animated TUI scroll band with frozen overlays.
pub(crate) struct ActiveSlideView<'a> {
    pub band: DetectedShift,
    /// Positive draws the band below its final place (content is moving up).
    pub offset_px: f32,
    /// Stationary floating spans inside `band` to paint unshifted on top of the sliding panel.
    pub stationary_spans: &'a [StationarySpan],
    screen: &'a [Row],
    patched: &'a [(usize, Row)],
    above: &'a VecDeque<Row>,
    below: &'a VecDeque<Row>,
}

impl<'a> ActiveSlideView<'a> {
    /// Screen row indices (possibly outside the band, or negative) that show inside the band at
    /// the current offset.
    pub(crate) fn strip_range(&self, cell_h: f32) -> Range<isize> {
        let rows = self.offset_px / cell_h;
        let first = (self.band.top_row as f32 - rows).floor() as isize;
        let end = ((self.band.bottom_row + 1) as f32 - rows).ceil() as isize;
        first..end
    }

    /// The row to draw at screen row `index` of the sliding strip, with floating overlays
    /// removed so that they do not slide along with the content.
    pub(crate) fn strip_row(&self, index: isize) -> Option<&'a Row> {
        strip_row(self.band, index, self.screen, self.patched, self.above, self.below)
    }
}

/// The content at screen row `index`, which may lie outside `band` or even off screen: the rows
/// kept around the band continue it, and inside it overlays are replaced by what they cover.
fn strip_row<'a>(
    band: DetectedShift,
    index: isize,
    screen: &'a [Row],
    patched: &'a [(usize, Row)],
    above: &'a VecDeque<Row>,
    below: &'a VecDeque<Row>,
) -> Option<&'a Row> {
    let top = band.top_row as isize;
    let bottom = band.bottom_row as isize;
    if index < top {
        let distance = (top - index) as usize;
        above.get(above.len().checked_sub(distance)?)
    } else if index > bottom {
        below.get((index - bottom - 1) as usize)
    } else {
        let row = index as usize;
        patched
            .iter()
            .find(|(patched, _)| *patched == row)
            .map(|(_, patched)| patched)
            .or_else(|| screen.get(row))
    }
}

struct ActiveSlide {
    band: DetectedShift,
    /// Current vertical displacement from final position in logical pixels.
    offset_px: f32,
    /// Current vertical velocity in logical pixels per second (preserved across ticks).
    velocity_px: f32,
    last_tick_at: Instant,
    cell_h: f32,
}

/// Tracks complete alternate-screen frames and drives visual-only spring slides between them.
#[derive(Default)]
pub(crate) struct TuiScrollAnim {
    /// Latest complete frame, and its character grid for shift detection (overlays masked).
    screen: Vec<Row>,
    chars: Vec<char>,
    /// Buffers of the frame before, reused for the next one.
    spare_screen: Vec<Row>,
    spare_chars: Vec<char>,
    dims: (usize, usize),
    /// Background the app paints most of the screen with.
    base_bg: TermColor,
    last_gen: u64,
    cursor_was_visible: bool,
    held_since: Option<Instant>,
    /// Last scrolled band: one gesture animates one stable region, and the strip continues it.
    region: Option<(DetectedShift, Instant)>,
    /// Rows whose content changed at the last shift.
    moved: Vec<bool>,
    /// Rows that text has been seen to scroll through.
    carried_text: Vec<bool>,
    active: Option<ActiveSlide>,
    /// Rows that left the band through its top (nearest last) and bottom (nearest first), with
    /// overlays removed.
    above: VecDeque<Row>,
    below: VecDeque<Row>,
    spans: Vec<StationarySpan>,
    /// Content hidden under the overlays, as `(row, col, cell)`.
    underlay: Vec<(usize, usize, Cell)>,
    /// Band rows with the overlays replaced by `underlay`.
    patched: Vec<(usize, Row)>,
}

impl TuiScrollAnim {
    /// Critically damped spring angular frequency (rad/s): zero overshoot, continuous velocity
    /// across consecutive scroll ticks.
    const SPRING_OMEGA: f32 = 36.0;
    /// Lag, in rows, at which the spring is twice as stiff. A flick then catches up instead of
    /// falling more than a screen behind, which no strip of rows could fill.
    const CATCH_UP_ROWS: f32 = 8.0;
    const SETTLE_EPS_PX: f32 = 0.25;
    const SETTLE_VEL_EPS: f32 = 8.0;
    /// Longest an unfinished redraw is held back before it is shown as it is.
    const HOLD_LIMIT: Duration = Duration::from_millis(100);
    /// Rows remembered beyond each edge of the band.
    const STRIP_ROWS: usize = 500;
    /// How long after a shift the next one still belongs to the same region.
    const REGION_MEMORY: Duration = Duration::from_millis(500);

    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Resets snapshots and cancels any active slide animation.
    pub(crate) fn reset(&mut self) {
        self.screen.clear();
        self.chars.clear();
        self.dims = (0, 0);
        self.last_gen = 0;
        self.cursor_was_visible = false;
        self.held_since = None;
        self.forget();
    }

    /// Drops the slide and everything remembered about the scrolled content.
    fn forget(&mut self) {
        self.region = None;
        self.active = None;
        self.carried_text.clear();
        self.above.clear();
        self.below.clear();
        self.spans.clear();
        self.underlay.clear();
        self.patched.clear();
    }

    /// Whether an unfinished redraw is being held back, so the caller must keep ticking.
    pub(crate) fn is_holding(&self) -> bool {
        self.held_since.is_some()
    }

    pub(crate) fn is_sliding(&self) -> bool {
        self.active.is_some()
    }

    /// Terminal generation of the frame returned by [`Self::frame`].
    pub(crate) fn generation(&self) -> u64 {
        self.last_gen
    }

    /// The latest complete frame, when it matches a `rows` x `cols` screen.
    pub(crate) fn frame(&self, rows: usize, cols: usize) -> Option<&[Row]> {
        (self.dims == (rows, cols) && self.screen.len() == rows).then_some(self.screen.as_slice())
    }

    /// Takes in the current terminal frame and starts or extends a slide when its content moved
    /// vertically since the last complete one.
    pub(crate) fn observe(&mut self, term: &Terminal, generation: u64, cell_h: f32, now: Instant) {
        if !term.modes().alt_screen || cell_h <= 0.0 {
            if !self.screen.is_empty() {
                self.reset();
            }
            return;
        }
        if generation == self.last_gen && !self.screen.is_empty() && self.held_since.is_none() {
            return;
        }

        let rows = term.rows();
        let cols = term.cols();
        let modes = term.modes();
        let same_size = self.dims == (rows, cols) && !self.screen.is_empty();
        let unfinished =
            modes.synchronized_output || (self.cursor_was_visible && !modes.cursor_visible);
        if unfinished && same_size {
            let since = *self.held_since.get_or_insert(now);
            if now.saturating_duration_since(since) < Self::HOLD_LIMIT {
                return;
            }
        }
        self.held_since = None;
        self.cursor_was_visible = modes.cursor_visible;
        self.snapshot_into_spare(term);

        if same_size {
            match detect_vertical_shift(&self.chars, &self.spare_chars, rows, cols) {
                Some(detected) => self.apply_shift(detected, cell_h, now),
                None => {
                    if self.band_was_replaced() {
                        self.forget();
                    } else {
                        // An update that does not scroll can still pin a bar or draw or remove
                        // an overlay.
                        self.release_pinned_bars();
                        if let Some((band, _)) = self.region {
                            self.find_overlays(DetectedShift { shift: 0, ..band });
                        }
                    }
                }
            }
        } else {
            self.forget();
        }

        std::mem::swap(&mut self.screen, &mut self.spare_screen);
        std::mem::swap(&mut self.chars, &mut self.spare_chars);
        self.dims = (rows, cols);
        self.last_gen = generation;
        self.patch_overlays();
    }

    /// Copies the terminal's screen into the spare buffers, reusing their allocations.
    fn snapshot_into_spare(&mut self, term: &Terminal) {
        let rows = term.rows();
        let cols = term.cols();
        self.spare_screen.truncate(rows);
        self.spare_chars.clear();
        self.spare_chars.reserve(rows * cols);
        for r in 0..rows {
            let cells = term.screen_row(r).map_or(&[][..], Row::cells);
            match self.spare_screen.get_mut(r) {
                Some(row) => {
                    row.cells.clear();
                    row.cells.extend_from_slice(cells);
                }
                None => self.spare_screen.push(Row { cells: cells.to_vec(), wrapped: false }),
            }
            self.spare_chars
                .extend((0..cols).map(|c| cells.get(c).map_or(' ', |cell| cell.c)));
        }
        self.base_bg = base_background(&self.spare_screen);
        for (row, chars) in self.spare_screen.iter().zip(self.spare_chars.chunks_mut(cols.max(1))) {
            mask_floating(row.cells(), chars, self.base_bg);
        }
    }

    /// An empty cell of the app's own background.
    fn blank_cell(&self) -> Cell {
        let mut cell = Cell::EMPTY;
        cell.style.bg = self.base_bg;
        cell
    }

    /// Whether most of the scrolled band changed without being a shift, as when the app switches
    /// views, so the rows kept around it no longer belong to what is on screen.
    fn band_was_replaced(&self) -> bool {
        let Some((band, _)) = self.region else {
            return false;
        };
        let cols = self.dims.1;
        let changed = (band.top_row..=band.bottom_row)
            .filter(|r| {
                let span = r * cols..(r + 1) * cols;
                self.chars[span.clone()] != self.spare_chars[span]
            })
            .count();
        changed * 2 > band.height()
    }

    /// Widens `detected` back to the region of the running gesture. Detection sees less of it
    /// whenever rows at an edge are blank or covered by an overlay, and a band that changes
    /// height from frame to frame flickers.
    fn stable_band(&self, mut detected: DetectedShift, now: Instant) -> DetectedShift {
        let Some((region, at)) = self.region else {
            return detected;
        };
        let recent = self.active.is_some() || now.saturating_duration_since(at) < Self::REGION_MEMORY;
        if !recent
            || region.left_col != detected.left_col
            || region.right_col != detected.right_col
            || region.top_row > detected.bottom_row
            || region.bottom_row < detected.top_row
        {
            return detected;
        }

        let (rows, cols) = self.dims;
        // A row that stayed put although it does not match the shift is a header or a footer.
        let is_static = |r: usize| {
            let span = r * cols + detected.left_col..=r * cols + detected.right_col;
            let current = &self.spare_chars[span.clone()];
            if !same_line(current, &self.chars[span]) || is_blank(current) {
                return false;
            }
            let source = r as isize - detected.shift;
            if source < 0 || source >= rows as isize {
                return true;
            }
            let source = source as usize * cols;
            !same_line(current, &self.chars[source + detected.left_col..=source + detected.right_col])
        };
        let mut top = detected.top_row;
        while top > region.top_row && !is_static(top - 1) {
            top -= 1;
        }
        let mut bottom = detected.bottom_row;
        while bottom < region.bottom_row && !is_static(bottom + 1) {
            bottom += 1;
        }
        // An incoming line may read the same as the one it replaces and so look static. A row
        // that was scrolling a moment ago and is not a bar is taken to be that. So is a blank
        // row, which looks the same whether it slides or not.
        let was_scrolling = |r: usize| {
            let span = r * cols + detected.left_col..=r * cols + detected.right_col;
            (self.moved.get(r) == Some(&true) || is_blank(&self.spare_chars[span]))
                && !is_bar(&self.spare_screen[r], self.base_bg)
        };
        if detected.shift > 0 {
            while top > region.top_row && was_scrolling(top - 1) {
                top -= 1;
            }
        } else {
            while bottom < region.bottom_row && was_scrolling(bottom + 1) {
                bottom += 1;
            }
        }
        detected.top_row = top;
        detected.bottom_row = bottom;
        detected
    }

    /// Leaves out edge rows that are not really part of the scrolled viewport, such as a blank
    /// spacer above an input box. Taking one for content would put it in the strip in place of a
    /// real line on every step.
    ///
    /// A row is dropped when text has never scrolled through it and it is either blank in both
    /// frames, or blank where the scroll should have brought or taken text. A bar on the first or
    /// last screen row that was not scrolled there is a pinned header or status line, whatever
    /// the row held before.
    fn trim_to_viewport(&mut self, band: DetectedShift) -> DetectedShift {
        let (rows, cols) = self.dims;
        let columns = band.left_col..band.right_col + 1;
        let (prev, next) = (&self.chars, &self.spare_chars);
        let line = |r: usize| r * cols + columns.start..r * cols + columns.end;
        let empty = |grid: &[char], r: usize| grid[line(r)].iter().all(|&c| c == ' ');
        // The row `shift` away from `row`, if it is inside the band.
        let partner = |row: usize, shift: isize| {
            usize::try_from(row as isize + shift)
                .ok()
                .filter(|r| (band.top_row..=band.bottom_row).contains(r) && *r < rows)
        };
        let agree = |from: usize, to: usize| same_line(&prev[line(from)], &next[line(to)]);

        self.carried_text.resize(rows, false);
        let scrolled: Vec<bool> = (0..rows)
            .map(|r| {
                (band.top_row..=band.bottom_row).contains(&r)
                    && (partner(r, -band.shift)
                        .is_some_and(|src| !empty(next, r) && agree(src, r))
                        || partner(r, band.shift)
                            .is_some_and(|dst| !empty(prev, r) && agree(r, dst)))
            })
            .collect();
        let mut ruled_out = vec![false; rows];
        for r in band.top_row..=band.bottom_row {
            if scrolled[r] {
                self.carried_text[r] = true;
                continue;
            }
            let known = |other: usize| scrolled[other] || self.carried_text[other];
            // Text should have arrived from a row that carries it, or left towards one.
            ruled_out[r] = partner(r, -band.shift).is_some_and(|src| {
                known(src) && !agree(src, r) && is_blank(&next[line(r)])
            }) || partner(r, band.shift).is_some_and(|dst| {
                known(dst) && !agree(r, dst) && is_blank(&prev[line(r)])
            });
        }
        for r in band.top_row..=band.bottom_row {
            if ruled_out[r] {
                self.carried_text[r] = false;
            }
        }

        let outside = |r: usize| {
            let pinned = (r == 0 || r + 1 == rows)
                && is_bar(&self.spare_screen[r], self.base_bg)
                && !partner(r, -band.shift).is_some_and(|src| agree(src, r));
            pinned || (!self.carried_text[r] && (ruled_out[r] || (empty(prev, r) && empty(next, r))))
        };
        let mut trimmed = band;
        while trimmed.top_row < trimmed.bottom_row && outside(trimmed.top_row) {
            trimmed.top_row += 1;
        }
        while trimmed.top_row < trimmed.bottom_row && outside(trimmed.bottom_row) {
            trimmed.bottom_row -= 1;
        }
        trimmed
    }

    /// Takes an edge row of the region that has just become a bar with other text out of it: the
    /// app pinned a header, context or status line there. Only rows with nothing but bars between
    /// them and the screen edge qualify. The line each covered moves into the strip.
    fn release_pinned_bars(&mut self) {
        let Some((mut band, _)) = self.region else {
            return;
        };
        let (rows, cols) = self.dims;
        let base = self.base_bg;
        let pinned = |anim: &Self, row: usize| {
            let span = row * cols..(row + 1) * cols;
            is_bar(&anim.spare_screen[row], base)
                && !is_bar(&anim.screen[row], base)
                && anim.chars[span.clone()] != anim.spare_chars[span]
        };
        let bars = |anim: &Self, mut range: Range<usize>| {
            range.all(|row| is_bar(&anim.spare_screen[row], base))
        };
        let before = band;

        while band.top_row < band.bottom_row
            && bars(self, 0..band.top_row)
            && pinned(self, band.top_row)
        {
            if let Some(covered) = self.previous_row(band, band.top_row as isize).cloned() {
                self.above.push_back(covered);
            }
            if let Some(carried) = self.carried_text.get_mut(band.top_row) {
                *carried = false;
            }
            band.top_row += 1;
        }
        while band.top_row < band.bottom_row
            && bars(self, band.bottom_row + 1..rows)
            && pinned(self, band.bottom_row)
        {
            if let Some(covered) = self.previous_row(band, band.bottom_row as isize).cloned() {
                self.below.push_front(covered);
            }
            if let Some(carried) = self.carried_text.get_mut(band.bottom_row) {
                *carried = false;
            }
            band.bottom_row -= 1;
        }

        if band == before {
            return;
        }
        if let Some((region, _)) = self.region.as_mut() {
            *region = band;
        }
        if let Some(slide) = self.active.as_mut() {
            slide.band = DetectedShift { shift: slide.band.shift, ..band };
        }
    }

    /// Content at `index` as of the frame before. `self.screen` must still hold that frame.
    fn previous_row(&self, band: DetectedShift, index: isize) -> Option<&Row> {
        strip_row(band, index, &self.screen, &self.patched, &self.above, &self.below)
    }

    /// Makes the rows kept around the band continue `band` instead of the one before it.
    fn align_strip(&mut self, band: DetectedShift) {
        let Some((old, _)) = self.region.filter(|(old, _)| {
            old.left_col == band.left_col
                && old.right_col == band.right_col
                && old.top_row <= band.bottom_row
                && old.bottom_row >= band.top_row
        }) else {
            self.forget();
            return;
        };
        // Rows the band grew over are on screen again; rows it let go of are beyond its edge.
        for row in (band.top_row..old.top_row).rev() {
            let kept = self.above.pop_back();
            self.uncover(row, kept);
        }
        for row in old.top_row..band.top_row {
            if let Some(leaving) = self.previous_row(old, row as isize).cloned() {
                self.above.push_back(leaving);
            }
        }
        for row in old.bottom_row + 1..=band.bottom_row {
            let kept = self.below.pop_front();
            self.uncover(row, kept);
        }
        for row in (band.bottom_row + 1..=old.bottom_row).rev() {
            if let Some(leaving) = self.previous_row(old, row as isize).cloned() {
                self.below.push_front(leaving);
            }
        }
    }

    /// Called for a row the band grew over, with what the strip held at its place. If the row
    /// showed a pinned bar that the new frame removes, the bar is not content and must not be
    /// kept as such: the frame before is corrected to what the bar covered.
    fn uncover(&mut self, row: usize, kept: Option<Row>) {
        if !is_bar(&self.screen[row], self.base_bg) || is_bar(&self.spare_screen[row], self.base_bg) {
            return;
        }
        match kept {
            Some(covered) => self.screen[row] = covered,
            None => {
                let blank = self.blank_cell();
                self.screen[row].cells.fill(blank);
            }
        }
    }

    /// Moves the rows that left the band into the strip and displaces the band by the shift.
    /// `self.screen` still holds the frame before, `self.spare_screen` the new one.
    fn apply_shift(&mut self, detected: DetectedShift, cell_h: f32, now: Instant) {
        let band = self.stable_band(detected, now);
        let band = self.trim_to_viewport(band);
        let (rows, cols) = self.dims;
        self.moved.clear();
        self.moved.extend((0..rows).map(|r| {
            let span = r * cols..(r + 1) * cols;
            !same_line(&self.chars[span.clone()], &self.spare_chars[span])
        }));
        let height = band.height();
        let count = band.shift.unsigned_abs().min(height);

        if let Some(slide) = self.active.as_mut() {
            step_spring(slide, now);
        }
        self.align_strip(band);

        // Reads the strip as it was, so it comes before the rows move.
        self.find_overlays(band);

        if band.shift < 0 {
            for row in band.top_row..band.top_row + count {
                let leaving = self.leaving_row(band, row);
                self.above.push_back(leaving);
                self.below.pop_front();
            }
        } else {
            for row in (band.bottom_row + 1 - count..=band.bottom_row).rev() {
                let leaving = self.leaving_row(band, row);
                self.below.push_front(leaving);
                self.above.pop_back();
            }
        }
        while self.above.len() > Self::STRIP_ROWS {
            self.above.pop_front();
        }
        self.below.truncate(Self::STRIP_ROWS);

        let (offset, velocity) = self
            .active
            .as_ref()
            .map_or((0.0, 0.0), |slide| (slide.offset_px, slide.velocity_px));
        // Never displace further than the strip can fill, or a blank edge would show, nor
        // further than one screen of it.
        let min = -(self.below.len().min(height) as f32) * cell_h;
        let max = self.above.len().min(height) as f32 * cell_h;
        self.active = Some(ActiveSlide {
            band,
            offset_px: (offset - band.shift as f32 * cell_h).clamp(min, max),
            velocity_px: velocity,
            last_tick_at: now,
            cell_h,
        });
        self.region = Some((band, now));
    }

    /// Finds the overlays of the new frame and what each hides. The new frame cannot say, but the
    /// strip showed that content at the row it scrolled from (`band.shift` rows away, or the same
    /// row when nothing scrolled). It is used only if the rest of the line still agrees.
    fn find_overlays(&mut self, band: DetectedShift) {
        let source = |row: usize| self.previous_row(band, row as isize - band.shift);
        let mut spans = Vec::new();
        let base = self.base_bg;
        collect_stationary_spans(&self.screen, &self.spare_screen, band, base, source, &mut spans);
        let mut underlay = Vec::new();
        for span in &spans {
            let covered = |col| spans.iter().any(|other| other.contains(span.row, col));
            let hidden = source(span.row)
                .filter(|src| same_text(src, &self.spare_screen[span.row], band, covered));
            for col in span.start_col..=span.end_col {
                let cell = hidden
                    .and_then(|src| src.cells().get(col).copied())
                    .unwrap_or_else(|| self.blank_cell());
                underlay.push((span.row, col, cell));
            }
        }
        self.spans = spans;
        self.underlay = underlay;
    }

    /// A copy of the content at `row` of the frame before, to keep beyond the band's edge.
    fn leaving_row(&self, band: DetectedShift, row: usize) -> Row {
        let mut copy = self
            .previous_row(band, row as isize)
            .unwrap_or(&self.screen[row])
            .clone();
        // Blank any overlay that had not been recognized as one yet.
        for span in self.spans.iter().filter(|span| span.row == row) {
            for col in span.start_col..=span.end_col {
                let overlay = self.spare_screen[row].cells().get(col);
                if let Some(cell) = copy.cells.get_mut(col)
                    && Some(&*cell) == overlay
                {
                    *cell = self.blank_cell();
                }
            }
        }
        copy
    }

    fn patch_overlays(&mut self) {
        self.patched.clear();
        for &(row, col, cell) in &self.underlay {
            if self.patched.last().is_none_or(|(last, _)| *last != row) {
                let Some(source) = self.screen.get(row) else {
                    continue;
                };
                self.patched.push((row, source.clone()));
            }
            if let Some(target) = self
                .patched
                .last_mut()
                .and_then(|(_, patched)| patched.cells.get_mut(col))
            {
                *target = cell;
            }
        }
    }

    /// Advances the spring to `now`, ending the slide once it has settled.
    pub(crate) fn advance(&mut self, now: Instant) {
        let Some(slide) = self.active.as_mut() else {
            return;
        };
        step_spring(slide, now);
        if slide.offset_px.abs() < Self::SETTLE_EPS_PX
            && slide.velocity_px.abs() < Self::SETTLE_VEL_EPS
        {
            self.active = None;
        }
    }

    /// The running slide as of the last [`Self::advance`].
    pub(crate) fn slide(&self) -> Option<ActiveSlideView<'_>> {
        let slide = self.active.as_ref()?;
        Some(ActiveSlideView {
            band: slide.band,
            offset_px: slide.offset_px,
            stationary_spans: &self.spans,
            screen: &self.screen,
            patched: &self.patched,
            above: &self.above,
            below: &self.below,
        })
    }

    /// [`Self::advance`] followed by [`Self::slide`].
    #[cfg(test)]
    pub(crate) fn current_slide(&mut self, now: Instant) -> Option<ActiveSlideView<'_>> {
        self.advance(now);
        self.slide()
    }
}

/// Exact analytical integration of a critically damped harmonic oscillator toward `0.0`.
fn step_spring(slide: &mut ActiveSlide, now: Instant) {
    let dt = now
        .saturating_duration_since(slide.last_tick_at)
        .as_secs_f32();
    slide.last_tick_at = now;
    if dt <= 0.0 {
        return;
    }
    let x = slide.offset_px;
    let rows_behind = x.abs() / slide.cell_h;
    let omega =
        TuiScrollAnim::SPRING_OMEGA * (1.0 + rows_behind / TuiScrollAnim::CATCH_UP_ROWS);
    let v = slide.velocity_px;
    let exp = (-omega * dt).exp();
    let v_plus_ox = v + omega * x;
    slide.offset_px = (x + v_plus_ox * dt) * exp;
    slide.velocity_px = (v - v_plus_ox * omega * dt) * exp;
    // The stiffness changes with the lag, so speed gathered while far behind can carry the offset
    // past rest, to a side the strip holds no rows for. Stop at rest instead.
    if slide.offset_px * x < 0.0 {
        slide.offset_px = 0.0;
        slide.velocity_px = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(row: &Row) -> String {
        row.cells().iter().map(|cell| cell.c).collect::<String>().trim_end().to_string()
    }

    fn alt_terminal(lines: &[&str]) -> Terminal {
        let mut term = Terminal::new(lines.len(), 20);
        term.feed(b"\x1b[?1049h");
        term.feed(&screen(lines.len(), 20, lines));
        term
    }

    #[test]
    fn preserves_stationary_floating_overlay_pill_on_top_of_scrolling_panel() {
        let mut term = Terminal::new(6, 30);
        term.feed(b"\x1b[?1049h");
        // Draw 5 scrolling lines, with a floating dark-gray pill `[JUMP]` sitting at cols 15..21 on row 3.
        term.feed(
            b"\x1b[1;1Halpha one\x1b[2;1Hbeta two\x1b[3;1Hgamma three    \x1b[48;5;238m[JUMP]\x1b[0m\x1b[4;1Hdelta four\x1b[5;1Hepsilon five\x1b[6;1HSTATUS",
        );

        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);

        // Scroll lines 1..5 up by 1 row while keeping `[JUMP]` frozen at row 3 cols 15..21.
        term.feed(
            b"\x1b[1;1Hbeta two\x1b[K\x1b[2;1Hgamma three\x1b[K\x1b[3;1Hdelta four     \x1b[48;5;238m[JUMP]\x1b[0m\x1b[K\x1b[4;1Hepsilon five\x1b[K\x1b[5;1Hzeta six\x1b[K",
        );
        anim.observe(&term, 2, 20.0, t0);

        let view = anim.current_slide(t0).expect("slide should start");
        assert_eq!(view.band.top_row, 0);
        assert_eq!(view.band.bottom_row, 4);
        assert!(
            view.stationary_spans
                .iter()
                .any(|s| s.row == 2 && s.start_col == 15 && s.end_col == 20),
            "floating [JUMP] pill at row 2 cols 15..=20 must stay frozen, got {:?}",
            view.stationary_spans
        );
    }

    #[test]
    fn spring_preserves_velocity_across_ticks_and_settles_smoothly() {
        let mut term = Terminal::new(6, 20);
        term.feed(b"\x1b[?1049h");
        term.feed(
            b"\x1b[1;1HHEADER\x1b[2;1Hrow A\x1b[3;1Hrow B\x1b[4;1Hrow C\x1b[5;1Hrow D\x1b[6;1HFOOTER",
        );

        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);

        // Synchronized output partial frame is skipped.
        term.feed(b"\x1b[?2026h\x1b[2;1Hrow B\x1b[K\x1b[3;1Hrow C\x1b[K");
        anim.observe(&term, 2, 20.0, t0);
        assert!(anim.current_slide(t0).is_none());

        // Complete frame starts spring at +20px.
        term.feed(b"\x1b[4;1Hrow D\x1b[K\x1b[5;1Hrow E\x1b[K\x1b[?2026l");
        anim.observe(&term, 3, 20.0, t0);
        let start = anim.current_slide(t0).expect("slide should start").offset_px;
        assert!((start - 20.0).abs() < 0.5);

        let mid = anim
            .current_slide(t0 + Duration::from_millis(32))
            .expect("spring should still be moving")
            .offset_px;
        assert!(mid > 0.0 && mid < start);

        // Settles cleanly within 300ms with no overshoot.
        assert!(
            anim.current_slide(t0 + Duration::from_millis(300))
                .is_none(),
            "spring should settle to 0"
        );
    }

    fn screen(rows: usize, cols: usize, lines: &[&str]) -> Vec<u8> {
        let mut out = String::new();
        for (r, line) in lines.iter().enumerate().take(rows) {
            out.push_str(&format!("\x1b[{};1H{line:<cols$}", r + 1));
        }
        out.into_bytes()
    }

    #[test]
    fn a_second_shift_mid_slide_adds_to_the_remaining_distance() {
        let mut term = Terminal::new(6, 20);
        term.feed(b"\x1b[?1049h");
        term.feed(&screen(6, 20, &["HEADER", "row A", "row B", "row C", "row D", "FOOTER"]));
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);

        term.feed(&screen(6, 20, &["HEADER", "row B", "row C", "row D", "row E", "FOOTER"]));
        anim.observe(&term, 2, 20.0, t0);
        let later = t0 + Duration::from_millis(16);
        let remaining = anim.current_slide(later).expect("sliding").offset_px;

        term.feed(&screen(6, 20, &["HEADER", "row C", "row D", "row E", "row F", "FOOTER"]));
        anim.observe(&term, 3, 20.0, later);
        let offset = anim.current_slide(later).expect("sliding").offset_px;
        assert!(
            (offset - (remaining + 20.0)).abs() < 0.5,
            "offset must not snap: {remaining} + 20 != {offset}"
        );
    }

    #[test]
    fn plain_text_that_happens_to_stay_in_place_is_not_frozen_as_an_overlay() {
        let mut term = Terminal::new(6, 20);
        term.feed(b"\x1b[?1049h");
        term.feed(&screen(6, 20, &["one locked", "two files", "three here", "four there", "five more", "STATUS"]));
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);
        // The entering row 4 keeps " more" in place by coincidence.
        term.feed(&screen(6, 20, &["two files", "three here", "four there", "five more", "sixx more", "STATUS"]));
        anim.observe(&term, 2, 20.0, t0);
        let view = anim.current_slide(t0).expect("sliding");
        assert!(view.stationary_spans.is_empty(), "{:?}", view.stationary_spans);
    }

    #[test]
    fn rows_scrolled_out_stay_in_the_strip_above_the_band() {
        let mut term = alt_terminal(&["HEADER", "row A", "row B", "row C", "row D", "FOOTER"]);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);
        term.feed(&screen(6, 20, &["HEADER", "row B", "row C", "row D", "row E", "FOOTER"]));
        anim.observe(&term, 2, 20.0, t0);
        term.feed(&screen(6, 20, &["HEADER", "row C", "row D", "row E", "row F", "FOOTER"]));
        anim.observe(&term, 3, 20.0, t0);

        let view = anim.current_slide(t0).expect("sliding");
        assert_eq!(view.offset_px, 40.0);
        let drawn: Vec<String> = view
            .strip_range(20.0)
            .map(|i| text(view.strip_row(i).expect("strip must have no gap")))
            .collect();
        assert_eq!(drawn, ["row A", "row B", "row C", "row D"]);
    }

    #[test]
    fn reversing_mid_slide_keeps_a_continuous_strip() {
        let mut term = alt_terminal(&["HEADER", "row A", "row B", "row C", "row D", "FOOTER"]);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);
        term.feed(&screen(6, 20, &["HEADER", "row B", "row C", "row D", "row E", "FOOTER"]));
        anim.observe(&term, 2, 20.0, t0);
        let later = t0 + Duration::from_millis(40);
        let remaining = anim.current_slide(later).expect("sliding").offset_px;
        term.feed(&screen(6, 20, &["HEADER", "row A", "row B", "row C", "row D", "FOOTER"]));
        anim.observe(&term, 3, 20.0, later);

        let view = anim.current_slide(later).expect("sliding");
        assert!((view.offset_px - (remaining - 20.0)).abs() < 0.5);
        for i in view.strip_range(20.0) {
            assert!(view.strip_row(i).is_some(), "gap at strip row {i}");
        }
    }

    #[test]
    fn a_redraw_with_the_cursor_hidden_is_held_until_it_completes() {
        let mut term = alt_terminal(&["HEADER", "row A", "row B", "row C", "row D", "FOOTER"]);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);

        term.feed(b"\x1b[?25l\x1b[2;1Hrow B\x1b[3;1Hrow C");
        anim.observe(&term, 2, 20.0, t0);
        assert!(anim.is_holding());
        assert_eq!(text(&anim.frame(6, 20).expect("frame")[1]), "row A");

        term.feed(b"\x1b[4;1Hrow D\x1b[5;1Hrow E\x1b[?25h");
        anim.observe(&term, 3, 20.0, t0);
        assert!(!anim.is_holding());
        assert_eq!(text(&anim.frame(6, 20).expect("frame")[1]), "row B");
        assert_eq!(anim.current_slide(t0).expect("one clean shift").offset_px, 20.0);
    }

    #[test]
    fn a_cursor_that_stays_hidden_is_not_held_forever() {
        let mut term = alt_terminal(&["row A", "row B", "row C", "row D"]);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);

        term.feed(b"\x1b[?25l\x1b[1;1Hmenu ");
        anim.observe(&term, 2, 20.0, t0);
        anim.observe(&term, 2, 20.0, t0 + TuiScrollAnim::HOLD_LIMIT);
        assert!(!anim.is_holding());
        assert_eq!(text(&anim.frame(4, 20).expect("frame")[0]), "menu");

        // Later frames of an app that keeps its cursor hidden are taken at once.
        term.feed(b"\x1b[1;1Hother");
        anim.observe(&term, 3, 20.0, t0 + TuiScrollAnim::HOLD_LIMIT);
        assert!(!anim.is_holding());
    }

    #[test]
    fn a_floating_pill_does_not_slide_with_the_content_under_it() {
        let mut term = alt_terminal(&["alpha one", "beta two", "gamma three", "delta four", "epsilon five", "STATUS"]);
        let pill = b"\x1b[3;14H\x1b[48;5;238mPILL\x1b[0m";
        term.feed(pill);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);
        term.feed(&screen(6, 20, &["beta two", "gamma three", "delta four", "epsilon five", "zeta six", "STATUS"]));
        term.feed(pill);
        anim.observe(&term, 2, 20.0, t0);

        let view = anim.current_slide(t0).expect("sliding");
        for i in view.strip_range(20.0) {
            let line = text(view.strip_row(i).expect("row"));
            assert!(!line.contains("PILL"), "pill slid along on {i}: {line}");
        }
    }

    #[test]
    fn switching_to_an_unrelated_view_cancels_the_slide() {
        let mut term = alt_terminal(&["HEADER", "row A", "row B", "row C", "row D", "FOOTER"]);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);
        term.feed(&screen(6, 20, &["HEADER", "row B", "row C", "row D", "row E", "FOOTER"]));
        anim.observe(&term, 2, 20.0, t0);
        term.feed(&screen(6, 20, &["HEADER", "settings", "[x] one", "[ ] two", "close", "FOOTER"]));
        anim.observe(&term, 3, 20.0, t0);
        assert!(anim.current_slide(t0).is_none());
    }

    #[test]
    fn handles_wide_glyphs_combining_marks_and_tiny_screens() {
        let mut term = alt_terminal(&["漢字 one", "e\u{301} two", "🙂 three", "four", "five"]);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);
        term.feed(b"\x1b[1S");
        anim.observe(&term, 2, 20.0, t0);
        let view = anim.current_slide(t0).expect("sliding");
        for i in view.strip_range(20.0) {
            assert!(view.strip_row(i).is_some());
        }

        for rows in 1..4 {
            let mut tiny = Terminal::new(rows, 1);
            tiny.feed(b"\x1b[?1049hx");
            anim.observe(&tiny, 3, 20.0, t0);
            tiny.feed(b"\x1b[1S");
            anim.observe(&tiny, 4, 20.0, t0);
            assert!(anim.current_slide(t0).is_none());
        }
    }

    #[test]
    fn a_hard_flick_never_lags_far_enough_behind_to_snap() {
        let lines = |first: usize| -> Vec<String> {
            (first..first + 20).map(|i| format!("entry number {i:03}")).collect()
        };
        let draw = |term: &mut Terminal, first: usize| {
            let owned = lines(first);
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            term.feed(&screen(20, 20, &refs));
        };
        let mut term = Terminal::new(20, 20);
        term.feed(b"\x1b[?1049h");
        draw(&mut term, 0);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);

        // Two rows every 5 ms, 8000 px/s, for a fifth of a second.
        for step in 1..=40u64 {
            let now = t0 + Duration::from_millis(5 * step);
            let before = anim.current_slide(now).map_or(0.0, |view| view.offset_px);
            draw(&mut term, 2 * step as usize);
            anim.observe(&term, step + 1, 20.0, now);
            let after = anim.current_slide(now).expect("sliding").offset_px;
            assert!(
                (after - before - 40.0).abs() < 0.5,
                "step {step} snapped: {before} -> {after}"
            );
        }
    }

    #[test]
    fn a_pill_over_a_blank_line_stays_in_the_band_without_the_spacer_below() {
        let pill = b"\x1b[6;8H\x1b[48;5;238mPILL\x1b[0m";
        let mut term = alt_terminal(&[
            "HEADER", "row A", "row B", "row C", "row D", "", "", "----------",
        ]);
        term.feed(pill);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);

        // Content moves up one row and the line arriving under the pill is blank.
        term.feed(&screen(8, 20, &[
            "HEADER", "row B", "row C", "row D", "", "", "", "----------",
        ]));
        term.feed(pill);
        anim.observe(&term, 2, 20.0, t0);

        let band = anim.current_slide(t0).expect("sliding").band;
        assert_eq!((band.top_row, band.bottom_row), (1, 5));
    }

    #[test]
    fn a_line_repeating_at_the_entering_edge_does_not_clip_a_running_gesture() {
        let mut term = alt_terminal(&[
            "HEADER", "row D", "row E", "row F", "row G", "row H", "row I", "FOOTER",
        ]);
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        anim.observe(&term, 1, 20.0, t0);
        term.feed(&screen(8, 20, &[
            "HEADER", "  ran 1", "row D", "row E", "row F", "row G", "row H", "FOOTER",
        ]));
        anim.observe(&term, 2, 20.0, t0);
        // The next line to enter reads the same as the one already there.
        term.feed(&screen(8, 20, &[
            "HEADER", "  ran 1", "  ran 1", "row D", "row E", "row F", "row G", "FOOTER",
        ]));
        anim.observe(&term, 3, 20.0, t0);

        let band = anim.current_slide(t0).expect("sliding").band;
        assert_eq!((band.top_row, band.bottom_row), (1, 6));
    }

    /// A scrolling document laid out as Claude Code does it: a header, eight transcript rows
    /// with a pill floating over the last one whenever the view is not at the end, a blank row
    /// that never scrolls, and a footer.
    struct PillView {
        term: Terminal,
        anim: TuiScrollAnim,
        generation: u64,
        now: Instant,
        first: usize,
    }

    impl PillView {
        const END: usize = 80;
        const HEIGHT: usize = 8;

        /// Paragraphs of three lines, separated by a blank one.
        fn doc(index: usize) -> String {
            if index % 4 == 3 {
                String::new()
            } else {
                format!("{index:02} entry {index:02} tail")
            }
        }

        fn at_end() -> Self {
            let mut term = Terminal::new(Self::HEIGHT + 3, 20);
            term.feed(b"\x1b[?1049h");
            let mut view = Self {
                term,
                anim: TuiScrollAnim::new(),
                generation: 0,
                now: Instant::now(),
                first: Self::END,
            };
            view.show(Self::END);
            view
        }

        fn draw_lines(&mut self, first: usize) {
            let mut lines = vec!["HEADER".to_string()];
            lines.extend((first..first + Self::HEIGHT).map(Self::doc));
            lines.push(String::new());
            lines.push("FOOTER".to_string());
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            self.term.feed(&screen(Self::HEIGHT + 3, 20, &lines));
        }

        fn draw_pill(&mut self) {
            self.term.feed(b"\x1b[9;7H\x1b[48;5;238mPILL\x1b[0m");
        }

        fn show(&mut self, first: usize) {
            self.draw_lines(first);
            if first != Self::END {
                self.draw_pill();
            }
            self.first = first;
            self.generation += 1;
            self.anim.observe(&self.term, self.generation, 20.0, self.now);
        }

        fn assert_strip_has_no_holes(&mut self) {
            let first = self.first as isize;
            let view = self.anim.current_slide(self.now).expect("sliding");
            assert_eq!(view.band.top_row, 1, "showing {first}");
            assert_eq!(view.band.bottom_row, Self::HEIGHT, "showing {first}");
            for i in view.strip_range(20.0) {
                let row = view.strip_row(i).expect("strip must have no gap");
                let index = (first + i - view.band.top_row as isize) as usize;
                assert_eq!(text(row), Self::doc(index), "strip row {i}, showing {first}");
            }
        }

        fn settle(&mut self) {
            self.now += Duration::from_secs(2);
            assert!(self.anim.current_slide(self.now).is_none());
        }
    }

    #[test]
    fn rows_passing_under_a_pill_keep_their_text() {
        let mut view = PillView::at_end();
        for first in [77, 74, 73, 72, 71, 68, 65] {
            view.show(first);
            view.assert_strip_has_no_holes();
        }
    }

    #[test]
    fn text_hidden_by_a_pill_is_remembered_between_gestures() {
        let mut view = PillView::at_end();
        for first in [77, 74, 71] {
            view.show(first);
        }
        view.settle();
        for first in [68, 65] {
            view.show(first);
            view.assert_strip_has_no_holes();
        }
        view.settle();
        // Back down over the same lines, which now enter from underneath the pill.
        for first in [68, 71, 74, 77] {
            view.show(first);
            view.assert_strip_has_no_holes();
        }
    }

    #[test]
    fn a_pill_drawn_by_a_later_update_does_not_slide() {
        let mut view = PillView::at_end();
        // The app scrolls first and draws its pill with a second update.
        view.draw_lines(77);
        view.first = 77;
        view.anim.observe(&view.term, 10, 20.0, view.now);
        view.draw_pill();
        view.anim.observe(&view.term, 11, 20.0, view.now);
        view.assert_strip_has_no_holes();
    }

    #[test]
    fn single_row_steps_never_fill_the_strip_with_the_blank_row_below_the_transcript() {
        let mut view = PillView::at_end();
        for first in (50..80).rev() {
            view.show(first);
            view.assert_strip_has_no_holes();
        }
    }

    #[test]
    fn the_spring_never_swings_past_rest_into_rows_the_strip_does_not_have() {
        let now = Instant::now();
        let mut slide = ActiveSlide {
            band: DetectedShift { top_row: 0, bottom_row: 7, left_col: 0, right_col: 19, shift: 1 },
            offset_px: -4.0,
            // Still carrying the speed of a flick although it is nearly at rest.
            velocity_px: 2000.0,
            last_tick_at: now,
            cell_h: 20.0,
        };
        for ms in 1..100 {
            step_spring(&mut slide, now + Duration::from_millis(ms));
            assert!(slide.offset_px <= 0.0, "swung to {} after {ms} ms", slide.offset_px);
        }
    }

    #[test]
    fn a_sticky_header_bar_never_joins_a_band_that_once_reached_the_first_row() {
        // At the end of its history the app draws content from row 0. Scrolled up, it pins a
        // header bar there, whose text changes with the section being read.
        let doc = |i: usize| format!("{i:02} entry {i:02} tail");
        let draw = |term: &mut Terminal, first: usize, header: Option<&str>| {
            let mut lines: Vec<String> = (first..first + 6).map(doc).collect();
            if let Some(header) = header {
                lines[0] = header.to_string();
            }
            lines.push("FOOTER".to_string());
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            term.feed(&screen(7, 20, &refs));
            if let Some(header) = header {
                term.feed(format!("\x1b[1;1H\x1b[48;5;238m{header:<20}\x1b[0m").as_bytes());
            }
        };
        let mut term = Terminal::new(7, 20);
        term.feed(b"\x1b[?1049h");
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        draw(&mut term, 9, None);
        anim.observe(&term, 1, 20.0, t0);

        let steps = [(8, "> one"), (7, "> one"), (6, "> two"), (7, "> two"), (8, "> three")];
        for (n, (first, header)) in steps.into_iter().enumerate() {
            draw(&mut term, first, Some(header));
            anim.observe(&term, 2 + n as u64, 20.0, t0);
            let view = anim.current_slide(t0).expect("sliding");
            assert_eq!(view.band.top_row, 1, "showing {first}");
            for i in view.strip_range(20.0) {
                if let Some(row) = view.strip_row(i) {
                    assert!(!text(row).starts_with('>'), "header slid along at {i}");
                }
            }
        }
    }

    #[test]
    fn a_header_bar_pinned_by_a_later_update_leaves_the_band() {
        let doc = |i: usize| format!("{i:02} entry {i:02} tail");
        let draw = |term: &mut Terminal, first: usize| {
            let mut lines: Vec<String> = (first..first + 6).map(doc).collect();
            lines.push("FOOTER".to_string());
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            term.feed(&screen(7, 20, &refs));
        };
        let mut term = Terminal::new(7, 20);
        term.feed(b"\x1b[?1049h");
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        draw(&mut term, 9);
        anim.observe(&term, 1, 20.0, t0);
        draw(&mut term, 8);
        anim.observe(&term, 2, 20.0, t0);
        term.feed(format!("\x1b[1;1H\x1b[48;5;238m{:<20}\x1b[0m", "> one").as_bytes());
        anim.observe(&term, 3, 20.0, t0);

        let view = anim.current_slide(t0).expect("sliding");
        assert_eq!((view.band.top_row, view.band.bottom_row), (1, 5));
        // The line the header covered stays in the strip, just above the band.
        assert_eq!(view.strip_row(0).map(text), Some(doc(8)));
    }

    #[test]
    fn a_header_bar_that_goes_away_is_not_kept_as_a_line_of_content() {
        let doc = |i: usize| format!("{i:02} entry {i:02} tail");
        let draw = |term: &mut Terminal, first: usize, header: bool| {
            let mut lines: Vec<String> = (first..first + 6).map(doc).collect();
            lines.push("FOOTER".to_string());
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            term.feed(&screen(7, 20, &refs));
            if header {
                term.feed(format!("\x1b[1;1H\x1b[48;5;238m{:<20}\x1b[0m", "> one").as_bytes());
            }
        };
        let mut term = Terminal::new(7, 20);
        term.feed(b"\x1b[?1049h");
        let t0 = Instant::now();
        let mut anim = TuiScrollAnim::new();
        for (n, (first, header)) in [(6, false), (7, true), (8, true), (10, false)].into_iter().enumerate() {
            draw(&mut term, first, header);
            anim.observe(&term, 1 + n as u64, 20.0, t0);
        }

        let view = anim.current_slide(t0).expect("sliding");
        assert_eq!((view.band.top_row, view.band.bottom_row), (0, 5));
        let strip: Vec<String> = view.strip_range(20.0).filter_map(|i| view.strip_row(i)).map(text).collect();
        // The slide is still four rows behind, so the strip is read from the line it started at.
        assert_eq!(strip, (7..7 + strip.len()).map(doc).collect::<Vec<_>>());
    }

    /// A file seen in an editor that paints its own background on every cell, as a themed Neovim
    /// does: a line number, then the line. The cursor line has a bold number and a lighter
    /// background after it.
    struct Editor {
        term: Terminal,
        anim: TuiScrollAnim,
        generation: u64,
        now: Instant,
    }

    impl Editor {
        const ROWS: usize = 8;
        const BASE: &str = "\x1b[0;48;2;2;2;34m";
        const LIT: &str = "\x1b[48;2;26;26;58m";

        fn new() -> Self {
            let mut term = Terminal::new(Self::ROWS, 20);
            term.feed(b"\x1b[?1049h");
            Self { term, anim: TuiScrollAnim::new(), generation: 0, now: Instant::now() }
        }

        /// Shows the lines from `first`, then draws `extra` over them in one update.
        fn show(&mut self, first: usize, cursor: Option<usize>, extra: &str) {
            let mut out = String::new();
            for row in 0..Self::ROWS {
                let number = first + row;
                let body = format!(" word {number:02}");
                out += &format!("\x1b[{};1H{}", row + 1, Self::BASE);
                if cursor == Some(row) {
                    out += &format!("\x1b[1m{number:>3}\x1b[22m{}{body:<17}", Self::LIT);
                } else {
                    out += &format!("{number:>3}{body:<17}");
                }
            }
            out += extra;
            self.term.feed(out.as_bytes());
            self.generation += 1;
            self.anim.observe(&self.term, self.generation, 20.0, self.now);
        }

        fn slide(&mut self) -> ActiveSlideView<'_> {
            self.anim.current_slide(self.now).expect("sliding")
        }
    }

    #[test]
    fn the_cursor_line_number_scrolls_with_its_line() {
        let mut editor = Editor::new();
        editor.show(10, Some(3), "");
        editor.show(13, Some(3), "");

        assert_eq!(editor.slide().stationary_spans, []);
    }

    #[test]
    fn a_word_highlighted_after_it_scrolled_is_not_an_overlay() {
        let mut editor = Editor::new();
        editor.show(10, None, "");
        let highlight = format!("\x1b[3;5H{}word", Editor::LIT);
        editor.show(13, None, &highlight);

        assert_eq!(editor.slide().stationary_spans, []);
    }

    #[test]
    fn rows_in_the_apps_own_background_are_not_bars() {
        let mut editor = Editor::new();
        editor.show(10, None, "");
        editor.show(13, None, "");

        let band = editor.slide().band;
        assert_eq!((band.top_row, band.bottom_row), (0, Editor::ROWS - 1));
    }

    #[test]
    fn an_overlay_is_still_found_over_the_apps_own_background() {
        let mut editor = Editor::new();
        let pill = format!("\x1b[7;9H{}PILL", Editor::LIT);
        editor.show(20, None, "");
        editor.show(17, None, &pill);

        assert_eq!(
            editor.slide().stationary_spans,
            [StationarySpan { row: 6, start_col: 8, end_col: 11 }]
        );
    }

    /// A full-width bar of the editor on `row`.
    fn bar(row: usize, text: &str) -> String {
        format!("\x1b[{};1H{}{text:<20}", row + 1, Editor::LIT)
    }

    #[test]
    fn a_context_line_pinned_under_the_tab_bar_stays_out_of_the_band() {
        let mut editor = Editor::new();
        editor.show(10, None, &bar(0, "tabs"));
        editor.show(13, None, &(bar(0, "tabs") + &bar(1, "fn outer")));

        let view = editor.slide();
        assert_eq!(view.band.top_row, 2);
        for i in view.strip_range(20.0) {
            if let Some(row) = view.strip_row(i) {
                assert!(!text(row).starts_with("fn outer"), "context line slid at {i}");
            }
        }
    }

    #[test]
    fn a_context_line_pinned_by_a_later_update_leaves_the_band() {
        let mut editor = Editor::new();
        editor.show(13, None, &bar(0, "tabs"));
        editor.show(10, None, &bar(0, "tabs"));
        editor.term.feed(bar(1, "fn outer").as_bytes());
        editor.generation += 1;
        editor.anim.observe(&editor.term, editor.generation, 20.0, editor.now);

        assert_eq!(editor.slide().band.top_row, 2);
    }

    #[test]
    fn a_coloured_line_scrolling_in_under_the_tab_bar_is_content() {
        let mut editor = Editor::new();
        editor.show(13, None, &bar(0, "tabs"));
        editor.show(10, None, &(bar(0, "tabs") + &bar(1, "+ added line")));

        assert_eq!(editor.slide().band.top_row, 1);
    }

    #[test]
    fn a_one_line_step_is_all_but_done_within_110_ms() {
        let now = Instant::now();
        let mut slide = ActiveSlide {
            band: DetectedShift { top_row: 0, bottom_row: 7, left_col: 0, right_col: 19, shift: 1 },
            offset_px: -20.0,
            velocity_px: 0.0,
            last_tick_at: now,
            cell_h: 20.0,
        };
        // Frames of a 120 Hz display.
        for frame in 1..=13 {
            step_spring(&mut slide, now + Duration::from_micros(8_333 * frame));
        }
        assert!(slide.offset_px.abs() <= 2.0, "still {} px away", slide.offset_px);
    }
}

