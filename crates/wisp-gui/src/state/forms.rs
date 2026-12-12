use std::{
    net::IpAddr,
    path::{Path, PathBuf},
};

use crate::services::docker::{NetworkSpec, VolumeSpec};

pub const DEFAULT_VOLUME_DRIVER: &str = "local";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FormError {
    #[error("Enter a name.")]
    NameMissing,
    #[error("Use at least two letters, digits, '_', '.' or '-', starting with a letter or digit.")]
    VolumeName,
    #[error("A network name cannot contain spaces.")]
    NetworkName,
    #[error("{0} is one of the networks every engine has.")]
    PredefinedNetwork(String),
    #[error("Line {0}: write labels as key=value, one per line.")]
    Label(usize),
    #[error("Write the subnet in CIDR form, such as 172.30.0.0/16.")]
    Subnet,
    #[error("The gateway must be an address inside the subnet.")]
    Gateway,
    #[error("A gateway needs a subnet.")]
    GatewayWithoutSubnet,
    #[error("Enter the path of a .tar file.")]
    PathMissing,
    #[error("Use a full path, such as C:\\Users\\me\\backup.tar.")]
    PathRelative,
    #[error("There is no file at this path.")]
    NoFile,
    #[error("The folder does not exist.")]
    NoFolder,
    #[error("A file with this name exists. Tick Replace to overwrite it, or pick another name.")]
    FileExists,
    #[error("This is a folder. Enter the path of a .tar file.")]
    IsFolder,
}

/// `docker volume create` with the local driver accepts `[a-zA-Z0-9][a-zA-Z0-9_.-]+`.
pub fn volume_name(name: &str) -> Result<&str, FormError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(FormError::NameMissing);
    }
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if first_ok && rest_ok && name.len() >= 2 {
        Ok(name)
    } else {
        Err(FormError::VolumeName)
    }
}

pub fn labels(text: &str) -> Result<Vec<(String, String)>, FormError> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(at, line)| match line.trim().split_once('=') {
            Some((key, value)) if !key.trim().is_empty() => {
                Ok((key.trim().to_owned(), value.trim().to_owned()))
            }
            _ => Err(FormError::Label(at + 1)),
        })
        .collect()
}

pub fn volume_spec(name: &str, driver: &str, label_text: &str) -> Result<VolumeSpec, FormError> {
    let driver = driver.trim();
    Ok(VolumeSpec {
        name: volume_name(name)?.to_owned(),
        driver: if driver.is_empty() {
            DEFAULT_VOLUME_DRIVER.to_owned()
        } else {
            driver.to_owned()
        },
        labels: labels(label_text)?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    pub address: IpAddr,
    pub prefix: u8,
}

impl Cidr {
    pub fn parse(text: &str) -> Option<Self> {
        let (address, prefix) = text.trim().split_once('/')?;
        let address: IpAddr = address.parse().ok()?;
        let prefix: u8 = prefix.parse().ok()?;
        let max = if address.is_ipv4() { 32 } else { 128 };
        (prefix <= max).then_some(Self { address, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.address, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

pub fn network_spec(
    name: &str,
    subnet: &str,
    gateway: &str,
    internal: bool,
    label_text: &str,
) -> Result<NetworkSpec, FormError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(FormError::NameMissing);
    }
    if name.chars().any(char::is_whitespace) {
        return Err(FormError::NetworkName);
    }
    if crate::state::resources::types::PREDEFINED_NETWORKS.contains(&name) {
        return Err(FormError::PredefinedNetwork(name.to_owned()));
    }
    let (subnet, gateway) = (subnet.trim(), gateway.trim());
    let cidr = if subnet.is_empty() {
        None
    } else {
        Some(Cidr::parse(subnet).ok_or(FormError::Subnet)?)
    };
    let gateway = match (gateway.is_empty(), cidr) {
        (true, _) => None,
        (false, None) => return Err(FormError::GatewayWithoutSubnet),
        (false, Some(cidr)) => match gateway.parse::<IpAddr>() {
            Ok(ip) if cidr.contains(ip) => Some(gateway.to_owned()),
            _ => return Err(FormError::Gateway),
        },
    };
    Ok(NetworkSpec {
        name: name.to_owned(),
        subnet: cidr.map(|_| subnet.to_owned()),
        gateway,
        internal,
        labels: labels(label_text)?,
    })
}

fn absolute(text: &str) -> Result<PathBuf, FormError> {
    let text = text.trim().trim_matches('"');
    if text.is_empty() {
        return Err(FormError::PathMissing);
    }
    let path = PathBuf::from(text);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(FormError::PathRelative)
    }
}

/// Where an export goes: a full path whose folder exists, and no file there unless `replace`.
pub fn export_path(text: &str, replace: bool) -> Result<PathBuf, FormError> {
    let path = absolute(text)?;
    match path.parent() {
        Some(folder) if folder.is_dir() => {}
        _ => return Err(FormError::NoFolder),
    }
    if path.is_dir() {
        Err(FormError::IsFolder)
    } else if path.exists() && !replace {
        Err(FormError::FileExists)
    } else {
        Ok(path)
    }
}

/// What an import reads: an existing file.
pub fn import_path(text: &str) -> Result<PathBuf, FormError> {
    let path = absolute(text)?;
    if path.is_file() {
        Ok(path)
    } else {
        Err(FormError::NoFile)
    }
}

/// `<folder>\<volume>.tar`, the path an export suggests.
pub fn default_export_path(folder: &Path, volume: &str) -> PathBuf {
    folder.join(format!("{volume}.tar"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_names_follow_the_local_driver() {
        assert_eq!(volume_name(" data_1.v-2 "), Ok("data_1.v-2"));
        assert_eq!(volume_name(""), Err(FormError::NameMissing));
        for bad in ["a", "-data", "my data", "dätä", "a/b"] {
            assert_eq!(volume_name(bad), Err(FormError::VolumeName), "{bad}");
        }
    }

    #[test]
    fn labels_are_key_value_lines() {
        assert_eq!(
            labels("team=web\n\n  tier = db=main \n"),
            Ok(vec![
                ("team".to_owned(), "web".to_owned()),
                ("tier".to_owned(), "db=main".to_owned()),
            ]),
        );
        assert_eq!(labels("ok=1\nbroken"), Err(FormError::Label(2)));
        assert_eq!(labels("=x"), Err(FormError::Label(1)));
    }

    #[test]
    fn volume_specs_default_to_the_local_driver() {
        let spec = volume_spec("cache", " ", "").unwrap();
        assert_eq!(spec.driver, "local");
        assert!(spec.labels.is_empty());
    }

    #[test]
    fn network_subnets_and_gateways_are_checked() {
        let spec = network_spec("backend", "172.30.0.0/16", "172.30.0.1", true, "a=b").unwrap();
        assert_eq!(spec.subnet.as_deref(), Some("172.30.0.0/16"));
        assert_eq!(spec.gateway.as_deref(), Some("172.30.0.1"));
        assert!(spec.internal);
        assert_eq!(spec.labels, [("a".to_owned(), "b".to_owned())]);

        let v6 = network_spec("v6", "fd00:1::/64", "fd00:1::1", false, "").unwrap();
        assert_eq!(v6.gateway.as_deref(), Some("fd00:1::1"));

        let plain = network_spec("plain", "", "", false, "").unwrap();
        assert_eq!((plain.subnet, plain.gateway), (None, None));

        let error = |subnet, gateway| network_spec("n", subnet, gateway, false, "").unwrap_err();
        assert_eq!(error("172.30.0.0", ""), FormError::Subnet);
        assert_eq!(error("172.30.0.0/33", ""), FormError::Subnet);
        assert_eq!(error("172.30.0.0/16", "172.31.0.1"), FormError::Gateway);
        assert_eq!(error("172.30.0.0/16", "fd00::1"), FormError::Gateway);
        assert_eq!(error("", "172.30.0.1"), FormError::GatewayWithoutSubnet);
        assert_eq!(
            network_spec("my net", "", "", false, "").unwrap_err(),
            FormError::NetworkName,
        );
        assert_eq!(
            network_spec("bridge", "", "", false, "").unwrap_err(),
            FormError::PredefinedNetwork("bridge".to_owned()),
        );
    }

    #[test]
    fn a_zero_prefix_contains_everything() {
        let any = Cidr::parse("0.0.0.0/0").unwrap();
        assert!(any.contains("10.1.2.3".parse().unwrap()));
    }

    #[test]
    fn paths_must_be_absolute_and_exist() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("vol.tar");
        std::fs::write(&file, b"x").unwrap();
        let text = file.display().to_string();
        assert_eq!(import_path(&format!("\"{text}\"")), Ok(file.clone()));
        assert_eq!(export_path(&text, false), Err(FormError::FileExists));
        assert_eq!(export_path(&text, true), Ok(file));
        assert_eq!(
            export_path(&dir.path().display().to_string(), true),
            Err(FormError::IsFolder),
        );
        assert_eq!(import_path("vol.tar"), Err(FormError::PathRelative));
        assert_eq!(import_path(""), Err(FormError::PathMissing));
        let missing = dir.path().join("missing.tar").display().to_string();
        assert_eq!(import_path(&missing), Err(FormError::NoFile));
        let nowhere = dir.path().join("no").join("x.tar").display().to_string();
        assert_eq!(export_path(&nowhere, false), Err(FormError::NoFolder));
        assert_eq!(
            default_export_path(dir.path(), "data"),
            dir.path().join("data.tar"),
        );
    }
}
