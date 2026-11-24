//! Terminal cell representation, colors, and style flags.

/// A terminal foreground or background color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TermColor {
    /// Use the theme's default foreground or background color.
    #[default]
    Default,
    /// An index into the 256-color palette (0..=15 standard/bright, 16..=231 cube, 232..=255 grayscale).
    Indexed(u8),
    /// 24-bit truecolor RGB.
    Rgb { r: u8, g: u8, b: u8 },
}

/// Compact bitmask of cell visual attributes and wide-character markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellFlags(u16);

impl CellFlags {
    pub const EMPTY: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const DIM: Self = Self(1 << 1);
    pub const ITALIC: Self = Self(1 << 2);
    pub const UNDERLINE: Self = Self(1 << 3);
    pub const BLINK: Self = Self(1 << 4);
    pub const INVERSE: Self = Self(1 << 5);
    pub const HIDDEN: Self = Self(1 << 6);
    pub const STRIKETHROUGH: Self = Self(1 << 7);
    pub const DOUBLE_UNDERLINE: Self = Self(1 << 8);
    /// Leading cell of a 2-column-wide glyph (e.g. CJK or emoji).
    pub const WIDE_CHAR: Self = Self(1 << 9);
    /// Trailing placeholder cell occupied by the second column of a wide glyph.
    pub const WIDE_CHAR_SPACER: Self = Self(1 << 10);

    /// Returns `true` if all bits in `other` are set in `self`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Sets all bits in `other`.
    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Clears all bits in `other`.
    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Returns a copy with `other` bits set.
    #[inline]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns a copy with `other` bits cleared.
    #[inline]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Returns `true` if no flags are set.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if this cell is the leading cell of a wide glyph.
    #[inline]
    pub const fn is_wide(self) -> bool {
        self.contains(Self::WIDE_CHAR)
    }

    /// Returns `true` if this cell is the trailing spacer of a wide glyph.
    #[inline]
    pub const fn is_wide_spacer(self) -> bool {
        self.contains(Self::WIDE_CHAR_SPACER)
    }
}

/// Foreground color, background color, and attribute flags for a terminal cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellStyle {
    pub fg: TermColor,
    pub bg: TermColor,
    pub flags: CellFlags,
}

impl CellStyle {
    /// Default style with theme default colors and no attributes.
    pub const DEFAULT: Self = Self {
        fg: TermColor::Default,
        bg: TermColor::Default,
        flags: CellFlags::EMPTY,
    };

    /// Returns a style suitable for erased/blank cells (Background Color Erase).
    #[inline]
    pub const fn blank_style(self) -> Self {
        Self {
            fg: TermColor::Default,
            bg: self.bg,
            flags: CellFlags::EMPTY,
        }
    }
}

/// A single character cell on the terminal grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub c: char,
    pub style: CellStyle,
    /// Optional 1-based OSC 8 hyperlink table ID (`0` = no hyperlink).
    pub hyperlink: u32,
}

impl Cell {
    /// Blank space cell with default colors and attributes.
    pub const EMPTY: Self = Self {
        c: ' ',
        style: CellStyle::DEFAULT,
        hyperlink: 0,
    };

    /// Creates a blank cell preserving the background color for BCE.
    #[inline]
    pub const fn blank(style: CellStyle) -> Self {
        Self {
            c: ' ',
            style: style.blank_style(),
            hyperlink: 0,
        }
    }

    /// Creates a trailing spacer cell for a 2-column-wide glyph.
    #[inline]
    pub const fn wide_spacer(style: CellStyle) -> Self {
        Self {
            c: ' ',
            style: CellStyle {
                fg: style.fg,
                bg: style.bg,
                flags: style.flags.without(CellFlags::WIDE_CHAR).with(CellFlags::WIDE_CHAR_SPACER),
            },
            hyperlink: 0,
        }
    }
}

impl Default for Cell {
    fn default() -> Self {
        Self::EMPTY
    }
}
