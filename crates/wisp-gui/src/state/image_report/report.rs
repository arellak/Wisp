use serde_json::Value;
use std::{fs, io::Read, path::Path};

const LIMIT: u64 = 8 * 1024 * 1024;
const INVALID: &str = "Expected a Trivy JSON image report using schema version 2.";

pub(super) fn read(path: &Path, id: &str) -> Result<String, &'static str> {
    if !path.is_absolute() {
        return Err("Enter the full path to a local JSON file.");
    }
    #[cfg(windows)]
    if !matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)),
    ) {
        return Err("Choose a JSON file on a local drive.");
    }
    let error = "Cannot read this file. Check its location and permissions.";
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(error);
    }
    let file = fs::File::open(path).map_err(|_| error)?;
    let mut bytes = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| error)?;
    if bytes.len() as u64 > LIMIT {
        return Err("Choose a report no larger than 8 MiB.");
    }
    summarize(&bytes, id)
}

fn summarize(bytes: &[u8], id: &str) -> Result<String, &'static str> {
    let report: Value =
        serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .map_err(|_| INVALID)?;
    if report["SchemaVersion"] != 2 || report["ArtifactType"] != "container_image" {
        return Err(INVALID);
    }
    if !id
        .strip_prefix("sha256:")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        || report["Metadata"]["ImageID"] != id
    {
        return Err("This report does not match the selected image ID.");
    }
    let mut counts = [0usize; 5];
    let mut fixed = 0;
    let mut total = 0;
    for result in report["Results"].as_array().ok_or(INVALID)? {
        let section = result.as_object().ok_or(INVALID)?;
        let Some(entries) = section.get("Vulnerabilities") else {
            continue;
        };
        for finding in entries.as_array().ok_or(INVALID)? {
            if !finding["VulnerabilityID"]
                .as_str()
                .is_some_and(|v| !v.trim().is_empty())
            {
                return Err(INVALID);
            }
            let index = match finding["Severity"].as_str() {
                Some("CRITICAL") => 0,
                Some("HIGH") => 1,
                Some("MEDIUM") => 2,
                Some("LOW") => 3,
                _ => 4,
            };
            counts[index] += 1;
            total += 1;
            if finding["FixedVersion"]
                .as_str()
                .is_some_and(|v| !v.trim().is_empty())
            {
                fixed += 1;
            }
        }
    }
    if total == 0 {
        return Ok(
            "No vulnerability entries in this report. Scan coverage and freshness are unknown."
                .into(),
        );
    }
    let [critical, high, medium, low, unknown] = counts;
    Ok(format!(
        "{total} reported findings  ·  {fixed} with a listed fix\nCritical {critical}   High {high}   Medium {medium}   Low {low}   Unknown {unknown}",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id() -> String {
        format!("sha256:{}", "a".repeat(64))
    }

    fn sample() -> Value {
        json!({
            "SchemaVersion": 2, "ArtifactType": "container_image",
            "Metadata": {"ImageID": id()},
            "Results": [
                {"Target": "private", "Vulnerabilities": [
                    {"VulnerabilityID": "first", "Severity": "HIGH", "FixedVersion": "1.2"},
                    {"VulnerabilityID": "second", "Severity": "CRITICAL"},
                ]},
                {"Vulnerabilities": [{"VulnerabilityID": "third", "Severity": "OTHER"}]},
                {"Secrets": [{"Match": "private"}]},
            ],
        })
    }

    #[test]
    fn aggregates_only_counts_and_accepts_a_utf8_bom() {
        let report = format!("\u{feff}{}", sample());
        let summary = summarize(report.as_bytes(), &id()).unwrap();
        assert!(summary.contains("3 reported findings"));
        assert!(summary.contains("1 with a listed fix"));
        assert!(summary.contains("Critical 1   High 1"));
        assert!(summary.contains("Unknown 1"));
        assert!(!summary.contains("private"));
    }

    #[test]
    fn requires_a_matching_complete_id_and_image_report() {
        let mut report = sample();
        assert!(
            summarize(
                report.to_string().as_bytes(),
                &format!("sha256:{}", "b".repeat(64))
            )
            .is_err(),
        );
        for bad in ["", "sha256:abc", "app:latest"] {
            report["Metadata"]["ImageID"] = bad.into();
            assert!(summarize(report.to_string().as_bytes(), bad).is_err());
        }
        let mut report = sample();
        report["ArtifactType"] = "filesystem".into();
        assert_eq!(
            summarize(report.to_string().as_bytes(), &id()),
            Err(INVALID),
        );
        assert_eq!(summarize(b"{", &id()), Err(INVALID));
    }

    #[test]
    fn malformed_findings_are_not_treated_as_an_empty_report() {
        let mut report = sample();
        report["Results"] = json!([{"Vulnerabilities":[{}]}]);
        assert_eq!(
            summarize(report.to_string().as_bytes(), &id()),
            Err(INVALID),
        );
        report["Results"] = json!([]);
        assert!(
            summarize(report.to_string().as_bytes(), &id())
                .unwrap()
                .contains("coverage"),
        );
    }

    #[test]
    fn refuses_relative_paths_directories_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(Path::new("local.json"), &id()).is_err());
        assert!(read(dir.path(), &id()).is_err());
        let path = dir.path().join("report.json");
        fs::write(&path, sample().to_string()).unwrap();
        assert!(read(&path, &id()).is_ok());
        fs::File::create(&path).unwrap().set_len(LIMIT + 1).unwrap();
        assert!(read(&path, &id()).unwrap_err().contains("8 MiB"));
    }
}
