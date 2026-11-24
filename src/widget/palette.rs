//! Terminal color palette and theme resolution.

use crate::terminal::TermColor;

/// Visual theme for a terminal viewport (injectable by standalone Saltty or Refractor).
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalTheme {
    pub background: [u8; 4],
    pub foreground: [u8; 4],
    /// Cursor accent color (pink by default per Saltty/Refractor theme conventions).
    pub cursor: [u8; 4],
    /// Selection highlight overlay color (semi-transparent pink by default).
    pub selection: [u8; 4],
    /// Muted foreground used for the optional standalone titlebar label.
    pub title_muted: [u8; 4],
    /// Standard 16 ANSI colors (0..=7 normal, 8..=15 bright).
    pub ansi: [[u8; 4]; 16],
}

impl Default for TerminalTheme {
    fn default() -> Self {
        Self {
            background: [27, 30, 36, 255],
            foreground: [238, 240, 246, 255],
            cursor: [244, 114, 182, 255],
            selection: [244, 114, 182, 82],
            title_muted: [166, 173, 190, 255],
            ansi: [
                [40, 44, 52, 255],    // 0  black
                [240, 82, 108, 255],  // 1  red
                [98, 214, 126, 255],  // 2  green
                [245, 194, 78, 255],  // 3  yellow
                [86, 160, 255, 255],  // 4  blue
                [214, 122, 248, 255], // 5  magenta
                [64, 214, 206, 255],  // 6  cyan
                [216, 222, 236, 255], // 7  white
                [108, 116, 136, 255], // 8  bright black
                [255, 108, 132, 255], // 9  bright red
                [128, 238, 152, 255], // 10 bright green
                [255, 216, 104, 255], // 11 bright yellow
                [118, 184, 255, 255], // 12 bright blue
                [232, 152, 255, 255], // 13 bright magenta
                [96, 238, 230, 255],  // 14 bright cyan
                [255, 255, 255, 255], // 15 bright white
            ],
        }
    }
}

impl TerminalTheme {
    /// Resolves a `TermColor` to an RGBA8 color using this theme's palette.
    #[inline]
    pub fn resolve(&self, color: TermColor, is_fg: bool) -> [u8; 4] {
        match color {
            TermColor::Default => {
                if is_fg {
                    self.foreground
                } else {
                    self.background
                }
            }
            TermColor::Indexed(idx) => self.resolve_indexed(idx),
            TermColor::Rgb { r, g, b } => [r, g, b, 255],
        }
    }

    #[inline]
    fn resolve_indexed(&self, idx: u8) -> [u8; 4] {
        match idx {
            0..=15 => self.ansi[idx as usize],
            16..=231 => {
                let n = idx - 16;
                let r = cube_channel(n / 36);
                let g = cube_channel((n / 6) % 6);
                let b = cube_channel(n % 6);
                [r, g, b, 255]
            }
            232..=255 => {
                let v = 8 + (idx - 232) * 10;
                [v, v, v, 255]
            }
        }
    }
}

#[inline]
const fn cube_channel(step: u8) -> u8 {
    if step == 0 {
        0
    } else {
        55 + step * 40
    }
}
