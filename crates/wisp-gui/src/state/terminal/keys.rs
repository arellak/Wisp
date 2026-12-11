use slint::platform::Key;

pub(super) fn key(text: &str, ctrl: bool, alt: bool, application: bool) -> Vec<u8> {
    let Some(c) = text.chars().next() else {
        return Vec::new();
    };
    for (key, suffix) in [
        (Key::UpArrow, 'A'),
        (Key::DownArrow, 'B'),
        (Key::RightArrow, 'C'),
        (Key::LeftArrow, 'D'),
        (Key::Home, 'H'),
        (Key::End, 'F'),
    ] {
        if c == char::from(key) {
            return format!("\x1b{}{suffix}", if application { 'O' } else { '[' }).into_bytes();
        }
    }
    for (key, seq) in [
        (Key::Return, "\r"),
        (Key::Tab, "\t"),
        (Key::Backtab, "\x1b[Z"),
        (Key::Escape, "\x1b"),
        (Key::Backspace, "\x7f"),
        (Key::Delete, "\x1b[3~"),
        (Key::Insert, "\x1b[2~"),
        (Key::PageUp, "\x1b[5~"),
        (Key::PageDown, "\x1b[6~"),
        (Key::F1, "\x1bOP"),
        (Key::F2, "\x1bOQ"),
        (Key::F3, "\x1bOR"),
        (Key::F4, "\x1bOS"),
        (Key::F5, "\x1b[15~"),
        (Key::F6, "\x1b[17~"),
        (Key::F7, "\x1b[18~"),
        (Key::F8, "\x1b[19~"),
        (Key::F9, "\x1b[20~"),
        (Key::F10, "\x1b[21~"),
        (Key::F11, "\x1b[23~"),
        (Key::F12, "\x1b[24~"),
    ] {
        if c == char::from(key) {
            return seq.as_bytes().to_vec();
        }
    }
    if c.is_control() || matches!(c, '\u{f700}'..='\u{f8ff}') {
        return Vec::new();
    }
    if ctrl && !alt {
        return match c.to_ascii_uppercase() {
            ' ' => vec![0],
            '@'..='_' => vec![c as u8 & 0x1f],
            _ => Vec::new(),
        };
    }
    let mut bytes = Vec::new();
    if alt && !ctrl {
        bytes.push(0x1b);
    }
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

pub(super) fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\n").replace(['\x1b', '\0'], "");
    if bracketed {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.replace('\n', "\r").into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_keys_control_and_bracketed_paste() {
        let arrow = char::from(Key::UpArrow).to_string();
        assert_eq!(key(&arrow, false, false, true), b"\x1bOA");
        assert_eq!(key(&arrow, false, false, false), b"\x1b[A");
        assert_eq!(key("c", true, false, false), [3]);
        assert_eq!(key("界", false, false, false), "界".as_bytes());
        assert_eq!(paste("a\r\nb", true), b"\x1b[200~a\nb\x1b[201~");
    }
}
