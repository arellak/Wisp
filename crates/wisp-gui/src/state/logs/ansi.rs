const ESC: char = '\u{1b}';
const BEL: char = '\u{7}';
const TAB_WIDTH: u32 = 8;
const ELLIPSIS: char = '\u{2026}';
/// Styled runs kept per line. Later runs merge into the last one, so a line that changes its
/// color at every character costs 5 KiB of spans, not 40 KiB.
pub const MAX_SPANS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// The 256-color palette: 0–15 follow the theme, 16–255 are the xterm cube and grays.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub inverse: bool,
}

impl Style {
    pub fn is_plain(&self) -> bool {
        *self == Self::default()
    }
}

/// A run of characters with one style, in character columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub len: u32,
    pub style: Style,
}

impl Span {
    pub fn end(&self) -> u32 {
        self.start + self.len
    }
}

/// One log line without escape sequences, and the styled runs the sequences described.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedLine {
    pub text: Box<str>,
    pub spans: Box<[Span]>,
}

impl ParsedLine {
    pub fn plain(text: &str) -> Self {
        AnsiParser::default().parse(text, usize::MAX)
    }
}

/// Turns raw output into [`ParsedLine`]s. SGR colors carry over to the next line like in a
/// terminal; cursor movement and other sequences are dropped, tabs are expanded.
#[derive(Debug, Clone, Default)]
pub struct AnsiParser {
    style: Style,
}

struct Builder {
    text: String,
    spans: Vec<Span>,
    columns: u32,
    run_start: u32,
    run_style: Style,
}

impl Builder {
    fn push(&mut self, c: char, style: Style) {
        if style != self.run_style {
            self.close_run();
            self.run_start = self.columns;
            self.run_style = style;
        }
        self.text.push(c);
        self.columns += 1;
    }

    fn close_run(&mut self) {
        if self.columns <= self.run_start || self.run_style.is_plain() {
            return;
        }
        if self.spans.len() >= MAX_SPANS
            && let Some(last) = self.spans.last_mut()
        {
            last.len = self.columns - last.start;
            return;
        }
        self.spans.push(Span {
            start: self.run_start,
            len: self.columns - self.run_start,
            style: self.run_style,
        });
    }

    fn finish(mut self) -> ParsedLine {
        self.close_run();
        ParsedLine {
            text: self.text.into_boxed_str(),
            spans: self.spans.into_boxed_slice(),
        }
    }
}

impl AnsiParser {
    /// Parses one line (without its line break), keeping at most `max_columns` characters.
    pub fn parse(&mut self, raw: &str, max_columns: usize) -> ParsedLine {
        let max_columns = u32::try_from(max_columns).unwrap_or(u32::MAX);
        let mut out = Builder {
            text: String::with_capacity(raw.len().min(256)),
            spans: Vec::new(),
            columns: 0,
            run_start: 0,
            run_style: Style::default(),
        };
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                ESC => match chars.next() {
                    Some('[') => {
                        let mut params = String::new();
                        for c in chars.by_ref() {
                            if ('\u{40}'..='\u{7e}').contains(&c) {
                                if c == 'm' {
                                    self.apply_sgr(&params);
                                }
                                break;
                            }
                            params.push(c);
                        }
                    }
                    Some(']') => {
                        while let Some(c) = chars.next() {
                            if c == BEL || (c == ESC && chars.next_if_eq(&'\\').is_some()) {
                                break;
                            }
                        }
                    }
                    Some('(' | ')' | '*' | '+' | '#' | '%') => {
                        chars.next();
                    }
                    _ => {}
                },
                '\t' => {
                    let spaces = TAB_WIDTH - out.columns % TAB_WIDTH;
                    for _ in 0..spaces {
                        if out.columns >= max_columns {
                            break;
                        }
                        out.push(' ', self.style);
                    }
                }
                c if c.is_control() => {}
                c => {
                    if out.columns >= max_columns {
                        out.push(ELLIPSIS, Style::default());
                        break;
                    }
                    out.push(c, self.style);
                }
            }
        }
        out.finish()
    }

    fn apply_sgr(&mut self, params: &str) {
        let mut codes = params.split(';').peekable();
        if params.is_empty() {
            self.style = Style::default();
            return;
        }
        while let Some(code) = codes.next() {
            if let Some((base, rest)) = code.split_once(':') {
                let color = extended(rest.split(':').map(Some));
                match base {
                    "38" => self.style.fg = color.or(self.style.fg),
                    "48" => self.style.bg = color.or(self.style.bg),
                    _ => {}
                }
                continue;
            }
            let Ok(code) = (if code.is_empty() {
                Ok(0)
            } else {
                code.parse::<u16>()
            }) else {
                continue;
            };
            let style = &mut self.style;
            match code {
                0 => *style = Style::default(),
                1 => style.bold = true,
                22 => style.bold = false,
                7 => style.inverse = true,
                27 => style.inverse = false,
                30..=37 => style.fg = Some(Color::Indexed(index(code - 30))),
                90..=97 => style.fg = Some(Color::Indexed(index(code - 90 + 8))),
                39 => style.fg = None,
                40..=47 => style.bg = Some(Color::Indexed(index(code - 40))),
                100..=107 => style.bg = Some(Color::Indexed(index(code - 100 + 8))),
                49 => style.bg = None,
                38 | 48 => {
                    let color = extended(std::iter::from_fn(|| codes.next().map(Some)));
                    if let Some(color) = color {
                        if code == 38 {
                            style.fg = Some(color);
                        } else {
                            style.bg = Some(color);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn index(code: u16) -> u8 {
    u8::try_from(code).unwrap_or_default()
}

/// The parameters after 38 or 48: `5;n` or `2;r;g;b` (also `2::r:g:b` with colon separators).
fn extended<'a>(mut params: impl Iterator<Item = Option<&'a str>>) -> Option<Color> {
    let mut next = || -> Option<u8> { params.next().flatten()?.parse().ok() };
    match next()? {
        5 => Some(Color::Indexed(next()?)),
        2 => {
            let mut first = next();
            if first.is_none() {
                first = next();
            }
            Some(Color::Rgb(first?, next()?, next()?))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> ParsedLine {
        AnsiParser::default().parse(raw, 200)
    }

    fn fg(start: u32, len: u32, color: Color) -> Span {
        Span {
            start,
            len,
            style: Style {
                fg: Some(color),
                ..Style::default()
            },
        }
    }

    #[test]
    fn strips_sgr_and_records_colored_runs() {
        let line = parse(
            "\u{1b}[90m10:00\u{1b}[0m \u{1b}[36mDEBUG\u{1b}[0m ok status=\u{1b}[32m200\u{1b}[m",
        );
        assert_eq!(&*line.text, "10:00 DEBUG ok status=200");
        assert_eq!(
            &*line.spans,
            [
                fg(0, 5, Color::Indexed(8)),
                fg(6, 5, Color::Indexed(6)),
                fg(22, 3, Color::Indexed(2)),
            ],
        );
    }

    #[test]
    fn reads_256_and_true_colors_and_backgrounds() {
        let line = parse("\u{1b}[38;5;196;48;2;1;2;3mX\u{1b}[38:2::10:20:30mY\u{1b}[49;39mZ");
        assert_eq!(&*line.text, "XYZ");
        assert_eq!(
            &*line.spans,
            [
                Span {
                    start: 0,
                    len: 1,
                    style: Style {
                        fg: Some(Color::Indexed(196)),
                        bg: Some(Color::Rgb(1, 2, 3)),
                        ..Style::default()
                    },
                },
                Span {
                    start: 1,
                    len: 1,
                    style: Style {
                        fg: Some(Color::Rgb(10, 20, 30)),
                        bg: Some(Color::Rgb(1, 2, 3)),
                        ..Style::default()
                    },
                },
            ],
        );
    }

    #[test]
    fn drops_other_sequences_and_control_characters() {
        let line =
            parse("\u{1b}]0;title\u{7}a\u{1b}[2Kb\rc\u{1b}(Bd\u{1b}]8;;http://x\u{1b}\\e\u{8}");
        assert_eq!(&*line.text, "abcde");
        assert!(line.spans.is_empty());
    }

    #[test]
    fn expands_tabs_to_eight_columns() {
        assert_eq!(&*parse("a\tb\t\tc").text, "a       b               c");
    }

    #[test]
    fn styles_carry_over_to_the_next_line() {
        let mut parser = AnsiParser::default();
        parser.parse("\u{1b}[31mred starts", 100);
        let next = parser.parse("still red\u{1b}[0m", 100);
        assert_eq!(&*next.spans, [fg(0, 9, Color::Indexed(1))]);
    }

    #[test]
    fn long_lines_are_cut_with_an_ellipsis() {
        let line = AnsiParser::default().parse(&"x".repeat(50), 10);
        assert_eq!(&*line.text, "xxxxxxxxxx\u{2026}");
    }

    #[test]
    fn spans_beyond_the_cap_merge_into_the_last() {
        let raw = "\u{1b}[31ma\u{1b}[32mb".repeat(MAX_SPANS);
        let line = AnsiParser::default().parse(&raw, usize::MAX);
        assert_eq!(line.text.len(), 2 * MAX_SPANS);
        assert_eq!(line.spans.len(), MAX_SPANS);
        let last = line.spans[MAX_SPANS - 1];
        assert_eq!(last.start, u32::try_from(MAX_SPANS - 1).unwrap());
        assert_eq!(last.end(), u32::try_from(2 * MAX_SPANS).unwrap());
        assert!(line.spans.windows(2).all(|w| w[0].end() <= w[1].start));
    }

    #[test]
    fn malformed_sequences_do_not_panic() {
        for raw in [
            "\u{1b}",
            "\u{1b}[",
            "\u{1b}[38;5m",
            "\u{1b}[38;2;1m",
            "\u{1b}[999999m",
            "\u{1b}[38:5:m",
            "\u{1b}]never ends",
        ] {
            let line = parse(raw);
            assert!(line.spans.is_empty(), "{raw:?}");
        }
    }
}
