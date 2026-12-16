use std::{collections::BTreeMap, fmt::Write};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedText {
    pub name: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Program {
    pub name: String,
    pub version: String,
    pub license: String,
    pub source: String,
    pub texts: Vec<NamedText>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkPackage {
    pub name: String,
    pub version: String,
    pub license: String,
    pub origin: String,
}

#[derive(Debug, Clone)]
pub struct Crate {
    pub name: String,
    pub version: String,
    pub license: String,
    pub texts: Vec<NamedText>,
}

#[derive(Debug, Clone)]
pub struct Notices {
    pub wisp_version: String,
    pub programs: Vec<Program>,
    pub alpine_version: String,
    pub apk_packages: Vec<ApkPackage>,
    pub licenses: Vec<NamedText>,
    pub crates: Vec<Crate>,
}

/// THIRD_PARTY_NOTICES.md: every bundled component with its license, and each distinct
/// license text once.
pub fn render(notices: &Notices, with_fast: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Third-party notices for Wisp {}",
        notices.wisp_version,
    );
    out.push_str(
        "\nWisp is licensed under GPL-3.0-or-later with an attribution term, see LICENSE and \
         NOTICE. It bundles the following third-party software, which stays under its own \
         license.\n",
    );

    if with_fast {
        out.push_str(
            "\nThe standard distro and the offline Wisp Fast archive and disk template share \
             the same third-party programs and Alpine packages. The notices below cover both \
             builds. Wisp.Fast.psm1 is part of Wisp.\n",
        );
    }

    out.push_str(
        "\n## Programs\n\n| Component | Version | License | Source |\n|---|---|---|---|\n",
    );
    for program in &notices.programs {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            cell(&program.name),
            cell(&program.version),
            cell(&program.license),
            program.source,
        );
    }
    for program in &notices.programs {
        for text in &program.texts {
            let _ = writeln!(out, "\n### {}: {}\n", program.name, text.name);
            fenced(&mut out, &text.text);
        }
    }

    let _ = writeln!(
        out,
        "\n## Alpine Linux {} packages in the `wisp` distro\n",
        notices.alpine_version,
    );
    let _ = writeln!(
        out,
        "The sources, including each package's copyright notices, are at \
         <https://gitlab.alpinelinux.org/alpine/aports/-/tree/v{}> and \
         <https://distfiles.alpinelinux.org/distfiles/>. The full texts of the copyleft \
         licenses follow the table.\n",
        notices.alpine_version,
    );
    out.push_str("| Package | Version | License | Source package |\n|---|---|---|---|\n");
    for package in &notices.apk_packages {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            cell(&package.name),
            cell(&package.version),
            cell(&package.license),
            cell(&package.origin),
        );
    }
    for license in &notices.licenses {
        let _ = writeln!(out, "\n### {}\n", license.name);
        fenced(&mut out, &license.text);
    }

    out.push_str("\n## Rust crates\n\n| Crate | Version | License |\n|---|---|---|\n");
    for krate in &notices.crates {
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            cell(&krate.name),
            cell(&krate.version),
            cell(&krate.license),
        );
    }
    let without: Vec<String> = notices
        .crates
        .iter()
        .filter(|krate| krate.texts.is_empty())
        .map(|krate| format!("{} {}", krate.name, krate.version))
        .collect();
    if !without.is_empty() {
        let _ = writeln!(
            out,
            "\nThese crates ship no license file; their license is the SPDX expression above: {}.",
            without.join(", "),
        );
    }

    out.push_str("\n### Crate license texts\n");
    for (text, users) in distinct_texts(&notices.crates) {
        let _ = writeln!(out, "\nUsed by {}:\n", users.join(", "));
        fenced(&mut out, &text);
    }
    out
}

/// Each distinct license text with the crates (and file names) that ship it, in crate order.
fn distinct_texts(crates: &[Crate]) -> Vec<(String, Vec<String>)> {
    let mut order: Vec<String> = Vec::new();
    let mut users: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for krate in crates {
        for text in &krate.texts {
            let normalized = normalize(&text.text);
            let entry = users.entry(normalized.clone()).or_insert_with(|| {
                order.push(normalized);
                Vec::new()
            });
            entry.push(format!("{} {} ({})", krate.name, krate.version, text.name));
        }
    }
    order
        .into_iter()
        .filter_map(|text| users.remove(&text).map(|users| (text, users)))
        .collect()
}

fn normalize(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    lines.join("\n").trim().to_owned()
}

fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// A code fence longer than any backtick run in `text`.
fn fenced(out: &mut String, text: &str) {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    let _ = writeln!(out, "{fence}text\n{}\n{fence}", normalize(text));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(name: &str, text: &str) -> NamedText {
        NamedText {
            name: name.to_owned(),
            text: text.to_owned(),
        }
    }

    fn krate(name: &str, texts: Vec<NamedText>) -> Crate {
        Crate {
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
            license: "MIT OR Apache-2.0".to_owned(),
            texts,
        }
    }

    fn notices() -> Notices {
        Notices {
            wisp_version: "0.1.0".to_owned(),
            programs: vec![Program {
                name: "Docker CLI".to_owned(),
                version: "29.10.2".to_owned(),
                license: "Apache-2.0".to_owned(),
                source: "https://github.com/docker/cli".to_owned(),
                texts: vec![text("LICENSE", "Apache License\r\nVersion 2.0   \r\n")],
            }],
            alpine_version: "3.25.0".to_owned(),
            apk_packages: vec![ApkPackage {
                name: "busybox".to_owned(),
                version: "1.37.0-r30".to_owned(),
                license: "GPL-2.0-only".to_owned(),
                origin: "busybox".to_owned(),
            }],
            licenses: vec![text("GPL-2.0-only", "GNU GENERAL PUBLIC LICENSE")],
            crates: vec![
                krate("a", vec![text("LICENSE-MIT", "MIT text\n")]),
                krate("b", vec![text("LICENSE", "MIT text")]),
                krate("c", vec![text("LICENSE", "has ``` inside")]),
                krate("d", Vec::new()),
            ],
        }
    }

    #[test]
    fn sbom_covers_notices_and_hashes_the_staged_bytes() {
        use super::super::{sbom, stage};
        use crate::arch::Arch;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("bin");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("wisp.exe");
        std::fs::write(&path, "abc").unwrap();
        let files = stage::scan(temp.path()).unwrap();
        let mut input = notices();
        input.crates[0].version = "1.0.0+build".to_owned();
        let digest = "f".repeat(64);
        let bom = sbom::render(&input, Arch::Arm64, &digest, &files).unwrap();
        let app = &bom["metadata"]["component"];
        assert_eq!(app["hashes"][0]["content"], digest);
        assert_eq!(app["properties"][0]["value"], Arch::Arm64.windows());
        let items = bom["components"].as_array().unwrap();
        assert_eq!(items.len(), 7);
        assert_eq!(items[0]["name"], "Docker CLI");
        assert_eq!(items[1]["name"], "busybox");
        assert_eq!(items[2]["purl"], "pkg:cargo/a@1.0.0%2Bbuild");
        assert_eq!(items[6]["name"], "bin/wisp.exe");
        assert_eq!(
            items[6]["hashes"][0]["content"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
        assert!(!bom.to_string().contains("MIT text"));
        std::fs::remove_file(path).unwrap();
        assert!(sbom::render(&input, Arch::X64, &digest, &files).is_err());
    }

    #[test]
    fn lists_every_component_and_section() {
        let out = render(&notices(), false);
        assert!(out.starts_with("# Third-party notices for Wisp 0.1.0\n"));
        assert!(
            out.contains("| Docker CLI | 29.10.2 | Apache-2.0 | https://github.com/docker/cli |"),
        );
        assert!(
            out.contains("### Docker CLI: LICENSE\n\n```text\nApache License\nVersion 2.0\n```"),
        );
        assert!(out.contains("| busybox | 1.37.0-r30 | GPL-2.0-only | busybox |"));
        assert!(out.contains("aports/-/tree/v3.25.0"));
        assert!(out.contains("### GPL-2.0-only"));
        assert!(out.contains("| a | 1.0.0 | MIT OR Apache-2.0 |"));
        assert!(out.contains(
            "ship no license file; their license is the SPDX expression above: d 1.0.0."
        ));
    }

    #[test]
    fn shared_notices_name_both_distro_builds_only_when_shipped() {
        assert!(!render(&notices(), false).contains("Wisp Fast"));
        let out = render(&notices(), true);
        assert!(out.contains("offline Wisp Fast archive and disk template"));
        assert!(out.contains("Wisp.Fast.psm1"));
        assert_eq!(out.matches("| busybox | 1.37.0-r30 |").count(), 1);
    }

    #[test]
    fn prints_a_shared_text_once() {
        let out = render(&notices(), false);
        assert_eq!(out.matches("MIT text").count(), 1);
        assert!(out.contains("Used by a 1.0.0 (LICENSE-MIT), b 1.0.0 (LICENSE):"));
    }

    #[test]
    fn fences_outlast_backticks_in_the_text() {
        let out = render(&notices(), false);
        assert!(out.contains("````text\nhas ``` inside\n````"));
    }

    #[test]
    fn escapes_pipes_in_table_cells() {
        let mut input = notices();
        input.apk_packages[0].license = "MIT|BSD".to_owned();
        assert!(render(&input, false).contains("| MIT\\|BSD |"));
    }
}
