//! What a tab shows besides its title: an attention dot and a progress bar.

use aimer::canvas::{Canvas, Rect, RenderColor};

use crate::terminal::{Progress, ProgressState};

/// What a tab shows besides its title.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TabBadge {
    /// A dot: something happened here that has not been looked at.
    pub attention: bool,
    /// A bar along the bottom: the progress the program reports.
    pub progress: Option<Progress>,
}

impl TabBadge {
    const ATTENTION_DOT: f32 = 6.0;
    const PROGRESS_HEIGHT: f32 = 2.0;
    /// Keeps the progress bar clear of a pill's rounded ends.
    pub(crate) const PROGRESS_INSET: f32 = 10.0;

    /// The filled share of the progress bar, in percent, and its color.
    fn bar(progress: Progress) -> (u8, [u8; 4]) {
        match progress.state {
            ProgressState::Normal => (progress.percent, [244, 114, 182, 255]),
            // An error is shown even when the program gave no percentage.
            ProgressState::Error if progress.percent == 0 => (100, [240, 82, 108, 255]),
            ProgressState::Error => (progress.percent, [240, 82, 108, 255]),
            ProgressState::Paused => (progress.percent, [245, 194, 78, 255]),
            // An unknown percentage is a dim full bar: animating it would keep an
            // otherwise idle window drawing.
            ProgressState::Indeterminate => (100, [244, 114, 182, 110]),
        }
    }

    /// Draws the badge inside `area`, the tab's own.
    pub(crate) fn paint(self, canvas: &Canvas, area: Rect) {
        let Rect { x, y, width, height } = area;
        if self.attention && width >= Self::ATTENTION_DOT * 2.0 {
            let size = Self::ATTENTION_DOT;
            canvas.fill_rect_with_border(
                Rect::new(x + 3.0, y + (height - size) * 0.5, size, size),
                RenderColor::rgba8(244, 114, 182, 255),
                [size * 0.5; 4],
                0.0,
                RenderColor::transparent(),
            );
        }
        let Some(progress) = self.progress else {
            return;
        };
        let track = width - Self::PROGRESS_INSET * 2.0;
        if track <= 0.0 {
            return;
        }
        let (percent, color) = Self::bar(progress);
        canvas.fill_rect(
            Rect::new(
                x + Self::PROGRESS_INSET,
                y + height - Self::PROGRESS_HEIGHT,
                track * f32::from(percent) / 100.0,
                Self::PROGRESS_HEIGHT,
            ),
            color,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_follows_the_state_and_an_error_is_always_visible() {
        let bar = |state, percent| TabBadge::bar(Progress { state, percent }).0;
        assert_eq!(bar(ProgressState::Normal, 0), 0);
        assert_eq!(bar(ProgressState::Normal, 40), 40);
        assert_eq!(bar(ProgressState::Error, 0), 100);
        assert_eq!(bar(ProgressState::Error, 30), 30);
        assert_eq!(bar(ProgressState::Paused, 7), 7);
        assert_eq!(bar(ProgressState::Indeterminate, 0), 100);
    }
}
