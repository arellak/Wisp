use std::{collections::BTreeMap, fmt};

const VERSION_KEY: &str = "WISP_DISTRO_VERSION";
const COMMIT_KEY: &str = "BUILD_COMMIT";

/// The contents of `/etc/wisp-release`. Two images are the same build only if every field matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release(BTreeMap<String, String>);

impl Release {
    pub fn parse(text: &str) -> Option<Self> {
        let fields: BTreeMap<String, String> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
            .collect();
        fields.contains_key(VERSION_KEY).then_some(Self(fields))
    }

    pub fn version(&self) -> &str {
        self.0.get(VERSION_KEY).map_or("", String::as_str)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }
}

impl fmt::Display for Release {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.version())?;
        if let Some(commit) = self.get(COMMIT_KEY) {
            write!(f, " ({commit})")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILT: &str = "WISP_DISTRO_VERSION=0.1.0\nALPINE_VERSION=3.25.0\nMOBY_VERSION=29.10.2\nWISP_AGENT_VERSION=0.1.0\nBUILD_COMMIT=a309ce09fc56\nBUILD_DATE=2026-12-11T10:35:19+01:00\n";

    #[test]
    fn parses_the_rendered_release_file() {
        let release = Release::parse(BUILT).unwrap();
        assert_eq!(release.version(), "0.1.0");
        assert_eq!(release.get("MOBY_VERSION"), Some("29.10.2"));
        assert_eq!(release.to_string(), "0.1.0 (a309ce09fc56)");
    }

    #[test]
    fn any_changed_field_is_a_different_build() {
        let a = Release::parse(BUILT).unwrap();
        let b = Release::parse(&BUILT.replace("a309ce09fc56", "a309ce09fc56-dirty")).unwrap();
        assert_ne!(a, b);
        assert_eq!(a, Release::parse(&BUILT.replace('\n', "\r\n")).unwrap());
    }

    #[test]
    fn a_file_without_version_is_unknown() {
        assert_eq!(Release::parse(""), None);
        assert_eq!(Release::parse("BUILD_COMMIT=abc\n"), None);
    }
}
