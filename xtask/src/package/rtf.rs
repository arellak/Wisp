/// Plain text as RTF for the setup's license page, which only shows RTF. Each line becomes a
/// paragraph; characters outside ASCII use `\uN?` escapes.
pub fn from_text(text: &str) -> String {
    let mut out = String::from(
        "{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1{\\fonttbl{\\f0\\fmodern\\fcharset0 Consolas;}}\n\\pard\\f0\\fs16 ",
    );
    for (index, line) in text.replace("\r\n", "\n").split('\n').enumerate() {
        if index > 0 {
            out.push_str("\\par\n");
        }
        for c in line.chars() {
            match c {
                '\\' | '{' | '}' => {
                    out.push('\\');
                    out.push(c);
                }
                '\t' => out.push_str("\\tab "),
                c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
                c if c.is_ascii_control() => {}
                c => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        out.push_str(&format!("\\u{}?", *unit as i16));
                    }
                }
            }
        }
    }
    out.push_str("\\par\n}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_rtf_syntax_and_keeps_lines() {
        let rtf = from_text("a {b} \\c\r\nsecond\tline");
        assert!(rtf.starts_with("{\\rtf1"));
        assert!(rtf.contains("a \\{b\\} \\\\c\\par\nsecond\\tab line\\par\n}"));
    }

    #[test]
    fn encodes_non_ascii_as_signed_utf16() {
        assert!(from_text("©").contains("\\u169?"));
        assert!(from_text("\u{1F600}").contains("\\u-10179?\\u-8704?"));
    }

    #[test]
    fn braces_balance() {
        let rtf = from_text("}}} {{{ plain");
        let depth = rtf
            .chars()
            .fold((0i32, false), |(depth, escaped), c| match (escaped, c) {
                (true, _) => (depth, false),
                (false, '\\') => (depth, true),
                (false, '{') => (depth + 1, false),
                (false, '}') => (depth - 1, false),
                _ => (depth, false),
            });
        assert_eq!(depth.0, 0);
    }
}
