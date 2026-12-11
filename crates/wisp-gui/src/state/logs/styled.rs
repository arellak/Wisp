use std::fmt::Write;

use slint::{Color as SlintColor, StyledText};

use super::ansi::{Color, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub fn slint(self) -> SlintColor {
        SlintColor::from_rgb_u8(self.0, self.1, self.2)
    }

    pub fn slint_alpha(self, alpha: u8) -> SlintColor {
        SlintColor::from_argb_u8(alpha, self.0, self.1, self.2)
    }
}

/// The 16 theme colors of the log view, matching `Theme` in `theme.slint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    pub fg: Rgb,
    pub bg: Rgb,
    pub muted: Rgb,
    pub hit: Rgb,
    pub current_hit: Rgb,
    pub colors: [Rgb; 16],
}

pub const DARK: Palette = Palette {
    fg: Rgb(0xe6, 0xe7, 0xea),
    bg: Rgb(0x1b, 0x1d, 0x22),
    muted: Rgb(0x9a, 0xa0, 0xab),
    hit: Rgb(0xb4, 0x8a, 0x1e),
    current_hit: Rgb(0xf5, 0x9e, 0x0b),
    colors: [
        Rgb(0x6e, 0x76, 0x81),
        Rgb(0xf1, 0x4c, 0x4c),
        Rgb(0x23, 0xd1, 0x8b),
        Rgb(0xf5, 0xf5, 0x43),
        Rgb(0x3b, 0x8e, 0xea),
        Rgb(0xd6, 0x70, 0xd6),
        Rgb(0x29, 0xb8, 0xdb),
        Rgb(0xcc, 0xcc, 0xcc),
        Rgb(0x8b, 0x92, 0x9c),
        Rgb(0xff, 0x6b, 0x6b),
        Rgb(0x4a, 0xde, 0x80),
        Rgb(0xff, 0xe0, 0x66),
        Rgb(0x6a, 0xa1, 0xff),
        Rgb(0xe8, 0x8c, 0xe8),
        Rgb(0x5c, 0xd5, 0xf0),
        Rgb(0xff, 0xff, 0xff),
    ],
};

pub const LIGHT: Palette = Palette {
    fg: Rgb(0x1b, 0x1d, 0x22),
    bg: Rgb(0xff, 0xff, 0xff),
    muted: Rgb(0x5b, 0x62, 0x70),
    hit: Rgb(0xfd, 0xe6, 0x8a),
    current_hit: Rgb(0xf5, 0x9e, 0x0b),
    colors: [
        Rgb(0x1b, 0x1d, 0x22),
        Rgb(0xc6, 0x28, 0x28),
        Rgb(0x15, 0x80, 0x3d),
        Rgb(0x94, 0x6c, 0x00),
        Rgb(0x1d, 0x4f, 0xd8),
        Rgb(0xa2, 0x1c, 0xaf),
        Rgb(0x0e, 0x74, 0x90),
        Rgb(0x5b, 0x62, 0x70),
        Rgb(0x6b, 0x72, 0x80),
        Rgb(0xdc, 0x26, 0x26),
        Rgb(0x16, 0xa3, 0x4a),
        Rgb(0xb4, 0x53, 0x09),
        Rgb(0x25, 0x63, 0xeb),
        Rgb(0xc0, 0x26, 0xd3),
        Rgb(0x08, 0x91, 0xb2),
        Rgb(0x37, 0x41, 0x51),
    ],
};

pub fn palette(dark: bool) -> &'static Palette {
    if dark { &DARK } else { &LIGHT }
}

impl Palette {
    pub fn color(&self, color: Color, bold: bool) -> Rgb {
        match color {
            Color::Rgb(r, g, b) => Rgb(r, g, b),
            Color::Indexed(i @ 0..=7) if bold => self.colors[usize::from(i) + 8],
            Color::Indexed(i @ 0..=15) => self.colors[usize::from(i)],
            Color::Indexed(i @ 16..=231) => {
                let i = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Rgb(level(i / 36), level(i / 6 % 6), level(i % 6))
            }
            Color::Indexed(i) => {
                let gray = 8 + (i - 232) * 10;
                Rgb(gray, gray, gray)
            }
        }
    }

    /// The foreground and background a style resolves to; `None` keeps the view's default.
    pub fn resolve(&self, style: &Style) -> (Option<Rgb>, Option<Rgb>) {
        let fg = style.fg.map(|c| self.color(c, style.bold));
        let bg = style.bg.map(|c| self.color(c, false));
        if style.inverse {
            (Some(bg.unwrap_or(self.bg)), Some(fg.unwrap_or(self.fg)))
        } else {
            (fg, bg)
        }
    }
}

/// A run of text drawn in one color, in character columns of the displayed row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub start: u32,
    pub len: u32,
    pub color: Rgb,
}

/// Escapes text for `StyledText::from_markdown`: ASCII punctuation is escaped, leading spaces
/// become no-break spaces (four would start a code block), trailing spaces are dropped (two
/// would be a hard break).
fn escape_into(text: &str, out: &mut String, at_line_start: &mut bool) {
    for c in text.chars() {
        if *at_line_start && c == ' ' {
            out.push('\u{a0}');
            continue;
        }
        *at_line_start = false;
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
}

fn char_range(text: &str, start: u32, end: u32) -> &str {
    if end <= start {
        return "";
    }
    let mut indices = text.char_indices().map(|(i, _)| i).chain([text.len()]);
    let from = indices.nth(start as usize).unwrap_or(text.len());
    let to = indices
        .nth((end - start - 1) as usize)
        .unwrap_or(text.len());
    &text[from..to.max(from)]
}

/// Builds styled text from foreground runs over `text`. Runs must be sorted and disjoint.
pub fn styled(text: &str, runs: &[Run]) -> StyledText {
    let trimmed = text.trim_end_matches(' ');
    if runs.is_empty() {
        return StyledText::from_plain_text(trimmed);
    }
    let mut markdown = String::with_capacity(trimmed.len() * 2 + runs.len() * 32);
    let mut at_line_start = true;
    let mut column = 0;
    for run in runs {
        escape_into(
            char_range(trimmed, column, run.start),
            &mut markdown,
            &mut at_line_start,
        );
        let part = char_range(trimmed, run.start, run.end());
        if !part.is_empty() {
            let Rgb(r, g, b) = run.color;
            let _ = write!(markdown, "<font color=\"#{r:02x}{g:02x}{b:02x}\">");
            escape_into(part, &mut markdown, &mut at_line_start);
            markdown.push_str("</font>");
        }
        column = run.end();
    }
    escape_into(
        char_range(trimmed, column, u32::MAX),
        &mut markdown,
        &mut at_line_start,
    );
    StyledText::from_markdown(&markdown).unwrap_or_else(|_| StyledText::from_plain_text(trimmed))
}

impl Run {
    pub fn end(&self) -> u32 {
        self.start + self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_ranges_follow_columns_not_bytes() {
        assert_eq!(char_range("aé€b", 1, 3), "é€");
        assert_eq!(char_range("abc", 2, 10), "c");
        assert_eq!(char_range("abc", 5, 10), "");
        assert_eq!(char_range("abc", 1, 1), "");
    }

    #[test]
    fn markdown_lookalikes_render_as_text() {
        for text in [
            "    * x",
            "# h",
            "1. x",
            "a <b> & c",
            "`c` _x_ **y**",
            "[l](x)",
            "> q",
            "---",
            "| a | b |",
            "trailing  ",
        ] {
            let runs = [Run {
                start: 0,
                len: 1,
                color: Rgb(1, 2, 3),
            }];
            let _ = styled(text, &runs);
            let _ = styled(text, &[]);
        }
    }

    #[test]
    fn resolves_bold_bright_cube_and_inverse() {
        let p = &DARK;
        assert_eq!(p.color(Color::Indexed(1), true), p.colors[9]);
        assert_eq!(p.color(Color::Indexed(16), false), Rgb(0, 0, 0));
        assert_eq!(p.color(Color::Indexed(231), false), Rgb(255, 255, 255));
        assert_eq!(p.color(Color::Indexed(255), false), Rgb(238, 238, 238));
        let inverse = Style {
            inverse: true,
            ..Style::default()
        };
        assert_eq!(p.resolve(&inverse), (Some(p.bg), Some(p.fg)));
    }
}
