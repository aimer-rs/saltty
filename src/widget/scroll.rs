//! Terminal scroll behavior settings and sub-line scroll math.

use std::time::{Duration, Instant};

/// Controls how mouse wheel and trackpad scrolling moves the terminal viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollMode {
    /// Continuous pixel-smooth scrolling with clipped top and bottom rows.
    #[default]
    Smooth,
    /// Classic terminal whole-line stepping.
    Line,
}

/// User-configurable terminal scrolling behavior.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollSettings {
    /// Whether scrolling moves continuously by pixels or snaps to whole lines.
    pub mode: ScrollMode,
    /// Sensitivity multiplier applied to scroll deltas (`0.5..=2.0`).
    pub speed: f32,
}

impl ScrollSettings {
    pub const MIN_SPEED: f32 = 0.5;
    pub const MAX_SPEED: f32 = 2.0;
    pub const DEFAULT_SPEED: f32 = 1.0;
    pub const SPEED_PRESETS: [f32; 4] = [0.5, 1.0, 1.5, 2.0];

    /// Creates settings with `mode` and a clamped `speed`.
    pub fn new(mode: ScrollMode, speed: f32) -> Self {
        Self {
            mode,
            speed: Self::clamp_speed(speed),
        }
    }

    /// Clamps a scroll speed multiplier to the supported range.
    #[inline]
    pub fn clamp_speed(speed: f32) -> f32 {
        if speed.is_finite() {
            speed.clamp(Self::MIN_SPEED, Self::MAX_SPEED)
        } else {
            Self::DEFAULT_SPEED
        }
    }
}

impl Default for ScrollSettings {
    fn default() -> Self {
        Self {
            mode: ScrollMode::Smooth,
            speed: Self::DEFAULT_SPEED,
        }
    }
}

/// Advances a continuous pixel scroll position `(viewport_offset, sub_row_px)` by `delta_px`.
///
/// Positive `delta_px` scrolls up into scrollback history; negative scrolls down toward live output.
/// Returns the new `(viewport_offset, sub_row_px)` with `viewport_offset <= scrollback_len` and
/// `sub_row_px` in `[0.0, cell_h)` (always `0.0` at the top of scrollback).
pub(crate) fn apply_smooth_scroll(
    viewport_offset: usize,
    sub_row_px: f32,
    delta_px: f32,
    cell_h: f32,
    scrollback_len: usize,
) -> (usize, f32) {
    if cell_h <= 0.0 || scrollback_len == 0 || !delta_px.is_finite() {
        return (0, 0.0);
    }
    let cur_vp = viewport_offset.min(scrollback_len);
    let cur_sub = if cur_vp >= scrollback_len || !sub_row_px.is_finite() {
        0.0
    } else {
        sub_row_px.clamp(0.0, cell_h)
    };
    let max_px = (scrollback_len as f32) * cell_h;
    let next_px = ((cur_vp as f32) * cell_h + cur_sub + delta_px).clamp(0.0, max_px);
    let mut next_vp = ((next_px / cell_h).floor() as usize).min(scrollback_len);
    let mut next_sub = if next_vp >= scrollback_len {
        0.0
    } else {
        (next_px - (next_vp as f32) * cell_h).max(0.0)
    };

    const EPS: f32 = 1e-4;
    if next_sub < EPS {
        next_sub = 0.0;
    } else if cell_h - next_sub < EPS && next_vp < scrollback_len {
        next_vp += 1;
        next_sub = 0.0;
    }
    (next_vp, next_sub)
}

/// Accumulates sub-line scroll pixel deltas so slow trackpad/momentum ticks never drop
/// in classic line-stepped scroll mode or PTY mouse-wheel forwarding.
pub(crate) fn accumulate_scroll_lines(remainder_px: &mut f32, delta_px: f32, cell_h: f32) -> isize {
    if delta_px == 0.0 || cell_h <= 0.0 || !delta_px.is_finite() {
        return 0;
    }
    // Reset stale remainder when reversing scroll direction.
    if (*remainder_px > 0.0 && delta_px < 0.0) || (*remainder_px < 0.0 && delta_px > 0.0) {
        *remainder_px = 0.0;
    }
    let total = *remainder_px + delta_px;
    let lines = (total / cell_h).trunc() as isize;
    *remainder_px = total - (lines as f32) * cell_h;
    lines
}

/// Computes the vertical scrollbar thumb top position from continuous scrollback progress.
pub(crate) fn scrollbar_thumb_y(
    track_top: f32,
    track_h: f32,
    thumb_h: f32,
    vp_offset: usize,
    sub_row_px: f32,
    cell_h: f32,
    sb_len: usize,
) -> f32 {
    if sb_len == 0 || cell_h <= 0.0 {
        return track_top + (track_h - thumb_h);
    }
    let max_px = (sb_len as f32) * cell_h;
    let offset_px = ((vp_offset as f32) * cell_h + sub_row_px.max(0.0)).clamp(0.0, max_px);
    let scroll_ratio = 1.0 - (offset_px / max_px);
    track_top + scroll_ratio * (track_h - thumb_h)
}

/// Outcome of advancing [`ScrollSnap`] by one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SnapStep {
    /// Already aligned to a whole row boundary; no animation frames needed.
    Idle,
    /// Waiting for the scroll gesture to settle before snapping.
    Waiting,
    /// Advanced the smooth follower or snap animation to `(vp_offset, sub_row_px)`.
    Updated {
        vp_offset: usize,
        sub_row_px: f32,
        done: bool,
    },
}

/// Smoothly settles a fractional pixel scroll offset onto the nearest whole terminal row
/// once scrolling stops.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ScrollSnap {
    last_scroll_at: Option<Instant>,
    /// Active snap animation `(start_time, start_total_px, target_total_px)`.
    anim: Option<(Instant, f32, f32)>,
}

impl ScrollSnap {
    /// Quiet period after the last scroll event before snapping begins.
    pub(crate) const SETTLE_DELAY: Duration = Duration::from_millis(140);
    /// Duration of the ease-out snap to the nearest cell row boundary.
    pub(crate) const SNAP_DURATION: Duration = Duration::from_millis(120);

    pub(crate) const fn new() -> Self {
        Self {
            last_scroll_at: None,
            anim: None,
        }
    }

    /// Records a new user scroll event, cancelling any in-flight snap animation.
    pub(crate) fn on_scroll(&mut self, now: Instant) {
        self.last_scroll_at = Some(now);
        self.anim = None;
    }

    /// Clears all pending settle/snap state (e.g. on reset, zoom, or switching to Line mode).
    pub(crate) fn clear(&mut self) {
        self.last_scroll_at = None;
        self.anim = None;
    }

    /// Advances the settle timer or snap animation for `now`.
    pub(crate) fn tick(
        &mut self,
        now: Instant,
        vp_offset: usize,
        sub_row_px: f32,
        cell_h: f32,
        scrollback_len: usize,
    ) -> SnapStep {
        if cell_h <= 0.0 || scrollback_len == 0 {
            self.clear();
            return SnapStep::Idle;
        }

        if self.anim.is_none() {
            if sub_row_px <= 1e-4 {
                self.last_scroll_at = None;
                return SnapStep::Idle;
            }
            let Some(last_at) = self.last_scroll_at else {
                self.last_scroll_at = Some(now);
                return SnapStep::Waiting;
            };
            if now.saturating_duration_since(last_at) < Self::SETTLE_DELAY {
                return SnapStep::Waiting;
            }
            let cur_vp = vp_offset.min(scrollback_len);
            let start_px = (cur_vp as f32) * cell_h + sub_row_px.clamp(0.0, cell_h);
            let target_vp = if sub_row_px >= cell_h * 0.5 && cur_vp < scrollback_len {
                cur_vp + 1
            } else {
                cur_vp
            };
            let target_px = (target_vp as f32) * cell_h;
            self.anim = Some((last_at + Self::SETTLE_DELAY, start_px, target_px));
        }

        let Some((start_at, start_px, target_px)) = self.anim else {
            return SnapStep::Idle;
        };
        let elapsed = now.saturating_duration_since(start_at).as_secs_f32();
        let t = (elapsed / Self::SNAP_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        if t >= 1.0 {
            self.clear();
            let final_vp = ((target_px / cell_h).round() as usize).min(scrollback_len);
            return SnapStep::Updated {
                vp_offset: final_vp,
                sub_row_px: 0.0,
                done: true,
            };
        }

        // Cubic ease-out for a crisp, natural settle onto the row boundary.
        let eased = 1.0 - (1.0 - t).powi(3);
        let cur_px = start_px + (target_px - start_px) * eased;
        let (next_vp, next_sub) = apply_smooth_scroll(0, 0.0, cur_px, cell_h, scrollback_len);
        SnapStep::Updated {
            vp_offset: next_vp,
            sub_row_px: next_sub,
            done: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_scroll_advances_sub_line_and_carries_across_row_boundaries() {
        // Scroll up 5px inside a 20px row -> stays at vp_offset 0 with 5px sub-row offset.
        let (vp, sub) = apply_smooth_scroll(0, 0.0, 5.0, 20.0, 10);
        assert_eq!(vp, 0);
        assert!((sub - 5.0).abs() < 1e-4);

        // Another +15px crosses the 20px row boundary cleanly into vp_offset 1, sub 0.
        let (vp, sub) = apply_smooth_scroll(vp, sub, 15.0, 20.0, 10);
        assert_eq!(vp, 1);
        assert!(sub.abs() < 1e-4);

        // Scrolling down 5px retreats to vp_offset 0, sub 15px.
        let (vp, sub) = apply_smooth_scroll(vp, sub, -5.0, 20.0, 10);
        assert_eq!(vp, 0);
        assert!((sub - 15.0).abs() < 1e-4);

        // Scrolling down past the bottom clamps to (0, 0.0).
        let (vp, sub) = apply_smooth_scroll(vp, sub, -50.0, 20.0, 10);
        assert_eq!((vp, sub), (0, 0.0));
    }

    #[test]
    fn smooth_scroll_clamps_at_top_of_scrollback_and_empty_history() {
        let (vp, sub) = apply_smooth_scroll(9, 10.0, 40.0, 20.0, 10);
        assert_eq!((vp, sub), (10, 0.0));

        // Empty scrollback always returns (0, 0.0).
        assert_eq!(apply_smooth_scroll(0, 0.0, 25.0, 20.0, 0), (0, 0.0));
    }

    #[test]
    fn accumulates_small_trackpad_scroll_deltas_smoothly() {
        let mut rem = 0.0f32;
        let mut total_lines = 0isize;
        // Ten 3px ticks with 18px line height -> 30px total -> 1 line + 12px remainder.
        for _ in 0..10 {
            total_lines += accumulate_scroll_lines(&mut rem, 3.0, 18.0);
        }
        assert_eq!(total_lines, 1);
        assert!((rem - 12.0).abs() < 1e-4);

        // Two more 3px ticks -> +6px -> 18px -> 1 more line, 0 remainder.
        total_lines += accumulate_scroll_lines(&mut rem, 3.0, 18.0);
        total_lines += accumulate_scroll_lines(&mut rem, 3.0, 18.0);
        assert_eq!(total_lines, 2);
        assert!(rem.abs() < 1e-4);

        // Reversing direction clears stale remainder immediately.
        rem = 10.0;
        let rev = accumulate_scroll_lines(&mut rem, -18.0, 18.0);
        assert_eq!(rev, -1);
        assert!(rem.abs() < 1e-4);
    }

    #[test]
    fn scrollbar_thumb_moves_continuously_with_sub_row_offset() {
        let y_bottom = scrollbar_thumb_y(10.0, 200.0, 40.0, 0, 0.0, 20.0, 10);
        let y_half_row = scrollbar_thumb_y(10.0, 200.0, 40.0, 0, 10.0, 20.0, 10);
        let y_one_row = scrollbar_thumb_y(10.0, 200.0, 40.0, 1, 0.0, 20.0, 10);
        let y_top = scrollbar_thumb_y(10.0, 200.0, 40.0, 10, 0.0, 20.0, 10);

        assert!((y_bottom - 170.0).abs() < 1e-4);
        assert!(y_half_row < y_bottom && y_half_row > y_one_row);
        assert!((y_top - 10.0).abs() < 1e-4);
    }

    #[test]
    fn scroll_settings_clamps_invalid_speeds() {
        assert_eq!(ScrollSettings::clamp_speed(0.1), ScrollSettings::MIN_SPEED);
        assert_eq!(ScrollSettings::clamp_speed(5.0), ScrollSettings::MAX_SPEED);
        assert_eq!(ScrollSettings::clamp_speed(f32::NAN), ScrollSettings::DEFAULT_SPEED);
        assert_eq!(ScrollSettings::default().mode, ScrollMode::Smooth);
        assert_eq!(ScrollSettings::default().speed, 1.0);
    }

    #[test]
    fn scroll_snap_waits_then_eases_to_nearest_cell_row() {
        let t0 = Instant::now();
        let mut snap = ScrollSnap::new();

        // 14px into a 20px row (> half) should snap up to row 3.
        snap.on_scroll(t0);
        assert_eq!(
            snap.tick(t0 + Duration::from_millis(30), 2, 14.0, 20.0, 10),
            SnapStep::Waiting
        );

        let mid = snap.tick(
            t0 + ScrollSnap::SETTLE_DELAY + Duration::from_millis(40),
            2,
            14.0,
            20.0,
            10,
        );
        assert!(matches!(mid, SnapStep::Updated { vp_offset: 2, sub_row_px, done: false } if sub_row_px > 14.0));

        let end = snap.tick(
            t0 + ScrollSnap::SETTLE_DELAY + ScrollSnap::SNAP_DURATION,
            2,
            18.0,
            20.0,
            10,
        );
        assert_eq!(
            end,
            SnapStep::Updated {
                vp_offset: 3,
                sub_row_px: 0.0,
                done: true,
            }
        );

        // 6px into a 20px row (< half) should snap back down to row 2.
        let t1 = t0 + Duration::from_secs(1);
        snap.on_scroll(t1);
        let _ = snap.tick(t1 + ScrollSnap::SETTLE_DELAY, 2, 6.0, 20.0, 10);
        let end_down = snap.tick(
            t1 + ScrollSnap::SETTLE_DELAY + ScrollSnap::SNAP_DURATION,
            2,
            2.0,
            20.0,
            10,
        );
        assert_eq!(
            end_down,
            SnapStep::Updated {
                vp_offset: 2,
                sub_row_px: 0.0,
                done: true,
            }
        );
    }
}
