//! Shared by the two Windows acceptance tests selected by xtask.
pub fn suffix() -> Option<String> {
    let value = std::env::var("WISP_INTEGRATION_SUFFIX").ok()?;
    assert!(valid(&value), "invalid integration run ID");
    Some(value)
}

fn valid(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn complete() {
    if suffix().is_some() {
        std::fs::File::create_new(std::env::temp_dir().join("wisp-integration-done")).unwrap();
    }
}

#[test]
fn accepts_only_generated_suffixes() {
    assert!(valid("0123456789abcdef"));
    for value in ["", "wisp", "0123456789abcde/", "0123456789abcdef0"] {
        assert!(!valid(value));
    }
}
