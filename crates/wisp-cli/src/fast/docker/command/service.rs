use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::{label, mounts::container_path, port_number, positive_decimal};

#[derive(Default)]
pub(super) struct Options<'a> {
    env: Vec<&'a str>,
    env_keys: BTreeSet<&'a str>,
    labels: Map<String, Value>,
    workdir: Option<&'a str>,
    hostname: Option<&'a str>,
    memory: Option<u64>,
    ports: BTreeMap<u16, u16>,
    host_ports: BTreeSet<u16>,
}

fn hostname(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl<'a> Options<'a> {
    pub(super) fn parse(
        &mut self,
        word: &'a str,
        words: &mut impl Iterator<Item = &'a str>,
    ) -> Option<()> {
        let (flag, value) = match word.split_once('=') {
            Some(pair) => pair,
            None => (word, words.next()?),
        };
        match flag {
            "-e" | "--env" => {
                // A bare key inherits from the caller, which can differ from
                // the environment of the long-lived resident client.
                let (key, _) = value.split_once('=')?;
                if !matches!(key.as_bytes().first()?, b'a'..=b'z' | b'A'..=b'Z' | b'_')
                    || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    || value.chars().any(char::is_control)
                    || !self.env_keys.insert(key)
                {
                    return None;
                }
                self.env.push(value);
            }
            "-l" | "--label" if value.contains('=') => label(&mut self.labels, value)?,
            "-w" | "--workdir" if self.workdir.is_none() && container_path(value) => {
                self.workdir = Some(value);
            }
            "-h" | "--hostname" if self.hostname.is_none() && hostname(value) => {
                self.hostname = Some(value);
            }
            "-m" | "--memory" if self.memory.is_none() => {
                let mib = positive_decimal(value.strip_suffix(['m', 'M'])?)?;
                if mib < 6 {
                    return None;
                }
                self.memory = Some(u64::from(mib) * 1024 * 1024);
            }
            "-p" | "--publish" => {
                let mapping = value.strip_prefix("127.0.0.1:")?;
                let (host, container) = mapping
                    .strip_suffix("/tcp")
                    .unwrap_or(mapping)
                    .split_once(':')?;
                let host = port_number(host)?;
                let container = port_number(container)?;
                if !self.host_ports.insert(host) || self.ports.insert(container, host).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
        Some(())
    }

    pub(super) fn apply(self, body: &mut Value) -> Option<()> {
        let network = body["HostConfig"]["NetworkMode"]
            .as_str()
            .unwrap_or_default();
        let shared = network.starts_with("container:");
        if (shared && self.hostname.is_some())
            || (!self.ports.is_empty() && (shared || network.eq_ignore_ascii_case("none")))
        {
            return None;
        }
        if !self.env.is_empty() {
            body["Env"] = json!(self.env);
        }
        if !self.labels.is_empty() {
            body["Labels"] = Value::Object(self.labels);
        }
        if let Some(dir) = self.workdir {
            body["WorkingDir"] = json!(dir);
        }
        if let Some(name) = self.hostname {
            body["Hostname"] = json!(name);
        }
        if let Some(bytes) = self.memory {
            body["HostConfig"]["Memory"] = json!(bytes);
        }
        for (container, host) in self.ports {
            let port = format!("{container}/tcp");
            body["ExposedPorts"][&port] = json!({});
            body["HostConfig"]["PortBindings"][&port] =
                json!([{"HostIp": "127.0.0.1", "HostPort": host.to_string()}]);
        }
        Some(())
    }
}
