/// wsl.exe prints UTF-16LE unless `WSL_UTF8=1` is honored, so accept both.
pub fn decode_output(bytes: &[u8]) -> String {
    let text = if looks_like_utf16le(bytes) {
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair));
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    text.trim_start_matches('\u{feff}').replace('\0', "")
}

fn looks_like_utf16le(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0xff, 0xfe]) {
        return true;
    }
    if bytes.len() < 2 || !bytes.len().is_multiple_of(2) {
        return false;
    }
    let sample = &bytes.as_chunks::<2>().0[..(bytes.len() / 2).min(64)];
    let ascii_like = sample
        .iter()
        .filter(|[low, high]| *low != 0 && *high == 0)
        .count();
    ascii_like * 2 > sample.len()
}

pub fn parse_distro_list(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim().trim_start_matches('*').trim())
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The `Wsl/...` error code, which unlike the message around it is not localized.
pub fn error_code(text: &str) -> Option<&str> {
    text.split_whitespace()
        .filter(|token| token.starts_with("Wsl/"))
        .map(|token| token.trim_end_matches(['.', ',', ';']))
        .next_back()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn utf16le(text: &str, bom: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        if bom {
            bytes.extend_from_slice(&[0xff, 0xfe]);
        }
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn decodes_captured_utf16le_list() {
        let raw = include_bytes!("fixtures/list-quiet.utf16");
        assert_eq!(
            parse_distro_list(&decode_output(raw)),
            ["docker-desktop-data", "docker-desktop"],
        );
    }

    #[test]
    fn decodes_utf16le_with_bom() {
        let raw = utf16le("Ubuntu\r\n", true);
        assert_eq!(decode_output(&raw), "Ubuntu\r\n");
    }

    #[test]
    fn decodes_utf8_output() {
        assert_eq!(
            parse_distro_list(&decode_output(b"Ubuntu\nwisp\n")),
            ["Ubuntu", "wisp"],
        );
    }

    #[test]
    fn decodes_utf8_with_odd_length() {
        assert_eq!(decode_output(b"abc"), "abc");
    }

    #[test]
    fn parses_verbose_default_marker() {
        assert_eq!(parse_distro_list("* Ubuntu\n  wisp\n"), ["Ubuntu", "wisp"]);
    }

    #[test]
    fn finds_error_code_in_captured_output() {
        let text = decode_output(include_bytes!("fixtures/distro-not-found.utf16"));
        assert_eq!(
            error_code(&text),
            Some("Wsl/Service/WSL_E_DISTRO_NOT_FOUND"),
        );
        assert_eq!(error_code("all good"), None);
    }
}
