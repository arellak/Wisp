use crate::services::docker::control::{NvidiaGpu, PortProtocol, PortSpec, RestartPolicy, RunSpec};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunForm {
    pub gpu: String,
    pub image: String,
    pub name: String,
    /// One `-p` value per line or comma.
    pub ports: String,
    /// One `KEY=VALUE` per line.
    pub env: String,
    /// One `-v` value per line.
    pub volumes: String,
    pub restart: RestartPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunFormError {
    #[error("Enter all or one NVIDIA GPU index, such as 0. Leave blank for CPU only.")]
    Gpu,
    #[error("Choose an image to run")]
    NoImage,
    #[error("Invalid name {0:?}: use letters, digits, _ . and -, at least two characters")]
    Name(String),
    #[error("Invalid port {0:?}: use host:container, for example 8080:80")]
    Port(String),
    #[error("Port ranges such as {0:?} are not supported here; use the docker CLI")]
    PortRange(String),
    #[error("Invalid environment variable {0:?}: use KEY=VALUE")]
    Env(String),
    #[error("Invalid volume {0:?}: use source:/path, or /path for an anonymous volume")]
    Volume(String),
}

pub fn parse(form: &RunForm) -> Result<RunSpec, RunFormError> {
    let image = form.image.trim();
    if image.is_empty() {
        return Err(RunFormError::NoImage);
    }
    let name = form.name.trim();
    let name = if name.is_empty() {
        None
    } else if valid_name(name) {
        Some(name.to_owned())
    } else {
        return Err(RunFormError::Name(name.to_owned()));
    };
    let ports = items(&form.ports, true)
        .map(parse_port)
        .collect::<Result<_, _>>()?;
    let env = items(&form.env, false)
        .map(|line| match line.split_once('=') {
            Some((key, _)) if !key.is_empty() && !key.contains(char::is_whitespace) => {
                Ok(line.to_owned())
            }
            _ => Err(RunFormError::Env(line.to_owned())),
        })
        .collect::<Result<_, _>>()?;
    let mut binds = Vec::new();
    let mut volumes = Vec::new();
    for line in items(&form.volumes, false) {
        match parse_volume(line)? {
            Volume::Bind => binds.push(line.to_owned()),
            Volume::Anonymous => volumes.push(line.to_owned()),
        }
    }
    Ok(RunSpec {
        gpu: match form.gpu.trim() {
            "" => None,
            "all" => Some(NvidiaGpu::All),
            s if s.bytes().all(|c| c.is_ascii_digit()) => {
                Some(NvidiaGpu::Index(s.parse().map_err(|_| RunFormError::Gpu)?))
            }
            _ => return Err(RunFormError::Gpu),
        },
        image: image.to_owned(),
        name,
        ports,
        env,
        binds,
        volumes,
        restart: form.restart,
    })
}

fn items(text: &str, commas: bool) -> impl Iterator<Item = &str> {
    text.split(move |c| c == '\n' || (commas && c == ','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
}

/// The CLI's container name pattern: `[a-zA-Z0-9][a-zA-Z0-9_.-]+`.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.len() >= 2
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn parse_port(text: &str) -> Result<PortSpec, RunFormError> {
    let error = || RunFormError::Port(text.to_owned());
    let (body, protocol) = match text.rsplit_once('/') {
        Some((body, "tcp")) => (body, PortProtocol::Tcp),
        Some((body, "udp")) => (body, PortProtocol::Udp),
        Some((body, "sctp")) => (body, PortProtocol::Sctp),
        Some(_) => return Err(error()),
        None => (text, PortProtocol::Tcp),
    };
    if body.contains('-') {
        return Err(RunFormError::PortRange(text.to_owned()));
    }
    let (host_ip, rest) = match body.strip_prefix('[') {
        Some(bracketed) => {
            let (ip, rest) = bracketed.split_once("]:").ok_or_else(error)?;
            (Some(ip.to_owned()), rest)
        }
        None => match body.splitn(3, ':').collect::<Vec<_>>()[..] {
            [ip, _, _] => (Some(ip.to_owned()), &body[ip.len() + 1..]),
            _ => (None, body),
        },
    };
    let (host_port, container_port) = match rest.split_once(':') {
        Some((host, container)) => (host, container),
        None if host_ip.is_none() => ("", rest),
        None => return Err(error()),
    };
    let container_port = container_port
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(error)?;
    let host_port = match host_port {
        "" => None,
        port => Some(port.parse::<u16>().map_err(|_| error())?),
    };
    if host_ip
        .as_deref()
        .is_some_and(|ip| ip.parse::<std::net::IpAddr>().is_err())
    {
        return Err(error());
    }
    Ok(PortSpec {
        host_ip,
        host_port,
        container_port,
        protocol,
    })
}

enum Volume {
    Bind,
    Anonymous,
}

fn parse_volume(line: &str) -> Result<Volume, RunFormError> {
    let error = || RunFormError::Volume(line.to_owned());
    let drive = line.len() > 2
        && line.as_bytes()[0].is_ascii_alphabetic()
        && line[1..].starts_with([':'])
        && line[2..].starts_with(['\\', '/']);
    let source_end = if drive { 2 } else { 0 };
    match line[source_end..].find(':') {
        None if line.starts_with('/') => Ok(Volume::Anonymous),
        None => Err(error()),
        Some(at) => {
            let (source, target) = line.split_at(source_end + at);
            let target = target[1..].split(':').next().unwrap_or_default();
            if source.is_empty() || !target.starts_with('/') {
                return Err(error());
            }
            Ok(Volume::Bind)
        }
    }
}

fn port_flag(port: &PortSpec) -> String {
    let mut flag = String::new();
    if let Some(ip) = &port.host_ip {
        if ip.contains(':') {
            flag.push_str(&format!("[{ip}]:"));
        } else {
            flag.push_str(&format!("{ip}:"));
        }
    }
    if let Some(host) = port.host_port {
        flag.push_str(&format!("{host}:"));
    } else if port.host_ip.is_some() {
        flag.push(':');
    }
    flag.push_str(&port.container_port.to_string());
    if port.protocol != PortProtocol::Tcp {
        flag.push('/');
        flag.push_str(port.protocol.as_str());
    }
    flag
}

/// Characters PowerShell reads as a single quote: `'` and the typographic `‘ ’ ‚ ‛`.
const SINGLE_QUOTES: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'];

/// For PowerShell: single quotes keep `$`, `"`, backticks and backslashes literal, and each
/// single quote inside is doubled.
fn quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '=' | '-'));
    if plain {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for c in arg.chars() {
        if SINGLE_QUOTES.contains(&c) {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// Target the same relay as the GUI even when Docker Desktop is the active context.
pub fn command(spec: &RunSpec, docker_pipe: &str) -> String {
    let mut args = vec![
        "docker".to_owned(),
        "--host".to_owned(),
        quote(&format!("npipe:////./pipe/{docker_pipe}")),
        "run".to_owned(),
        "-d".to_owned(),
    ];
    if let Some(name) = &spec.name {
        args.extend(["--name".to_owned(), quote(name)]);
    }
    for port in &spec.ports {
        args.extend(["-p".to_owned(), quote(&port_flag(port))]);
    }
    for env in &spec.env {
        args.extend(["-e".to_owned(), quote(env)]);
    }
    for volume in spec.binds.iter().chain(&spec.volumes) {
        args.extend(["-v".to_owned(), quote(volume)]);
    }
    if spec.restart != RestartPolicy::No {
        args.extend(["--restart".to_owned(), spec.restart.as_str().to_owned()]);
    }
    if let Some(gpu) = spec.gpu {
        let devices = match gpu {
            NvidiaGpu::All => "all".into(),
            NvidiaGpu::Index(i) => format!("device={i}"),
        };
        args.extend([
            "--runtime".into(),
            "nvidia".into(),
            "--gpus".into(),
            devices,
        ]);
    }
    args.push(quote(&spec.image));
    args.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> RunForm {
        RunForm {
            image: "nginx:1.27".to_owned(),
            ..RunForm::default()
        }
    }

    #[test]
    fn gpu_selection_is_opt_in_and_visible_in_the_preview() {
        let selected = |s: &str| {
            parse(&RunForm {
                gpu: s.into(),
                ..form()
            })
        };
        assert_eq!(selected("").unwrap().gpu, None);
        assert_eq!(
            command(&selected("all").unwrap(), "wisp_engine"),
            "docker --host npipe:////./pipe/wisp_engine run -d --runtime nvidia --gpus all nginx:1.27",
        );
        assert_eq!(
            command(&selected(" 0 ").unwrap(), "wisp-test-gpu"),
            "docker --host npipe:////./pipe/wisp-test-gpu run -d --runtime nvidia --gpus device=0 nginx:1.27",
        );
        for bad in ["-1", "0,1", "4294967296", "--privileged", "a"] {
            assert_eq!(selected(bad), Err(RunFormError::Gpu));
        }
    }

    #[test]
    fn builds_the_spec_and_the_equivalent_command() {
        let spec = parse(&RunForm {
            name: "web".to_owned(),
            ports: "8080:80, 127.0.0.1:8443:443\n53/udp\n[::1]::9000".to_owned(),
            env: "MODE=prod\nGREETING=hello world\n".to_owned(),
            volumes: "web-data:/data\nC:\\Users\\me\\site:/usr/share/nginx/html:ro\n/cache"
                .to_owned(),
            restart: RestartPolicy::UnlessStopped,
            ..form()
        })
        .unwrap();
        assert_eq!(spec.name.as_deref(), Some("web"));
        assert_eq!(
            spec.ports[1],
            PortSpec {
                host_ip: Some("127.0.0.1".to_owned()),
                host_port: Some(8443),
                container_port: 443,
                protocol: PortProtocol::Tcp,
            },
        );
        assert_eq!(spec.ports[2].key(), "53/udp");
        assert_eq!(spec.ports[2].host_port, None);
        assert_eq!(spec.ports[3].host_ip.as_deref(), Some("::1"));
        assert_eq!(
            spec.binds,
            [
                "web-data:/data",
                "C:\\Users\\me\\site:/usr/share/nginx/html:ro",
            ],
        );
        assert_eq!(spec.volumes, ["/cache"]);
        assert_eq!(
            command(&spec, "wisp_engine"),
            "docker --host npipe:////./pipe/wisp_engine run -d --name web -p 8080:80 -p 127.0.0.1:8443:443 -p 53/udp \
             -p '[::1]::9000' -e MODE=prod -e 'GREETING=hello world' -v web-data:/data \
             -v 'C:\\Users\\me\\site:/usr/share/nginx/html:ro' -v /cache \
             --restart unless-stopped nginx:1.27",
        );
    }

    /// The arguments PowerShell's parser reads from `command`, or `None` without `pwsh`. Nothing
    /// is executed: the script only parses the command and lists its elements.
    fn powershell_arguments(command: &str) -> Option<Vec<String>> {
        const SCRIPT: &str = "$tokens = $null; $errors = $null; \
            $ast = [System.Management.Automation.Language.Parser]::ParseInput(\
            $env:WISP_TEST_COMMAND, [ref]$tokens, [ref]$errors); \
            $statements = $ast.EndBlock.Statements; \
            $elements = @($statements[0].PipelineElements[0].CommandElements | \
            ForEach-Object { if ($_.ParameterName) { '-' + $_.ParameterName } else { $_.Value } }); \
            @{ errors = $errors.Count; statements = $statements.Count; \
            elements = $elements } | ConvertTo-Json -Compress -EscapeHandling EscapeNonAscii";
        let output = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("WISP_TEST_COMMAND", command)
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => panic!("pwsh: {error}"),
        };
        assert!(output.status.success(), "{output:?}");
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(parsed["errors"], 0, "{command}");
        assert_eq!(parsed["statements"], 1, "{command}");
        Some(
            parsed["elements"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect(),
        )
    }

    /// GH-97 TC-2.
    #[test]
    fn special_characters_survive_powershell() {
        let spec = parse(&RunForm {
            env: "PW=pa$word\nMSG=say \"hi\"\nTICK=a`b\nQUOTE=it's\n".to_owned(),
            volumes: "C:\\dir:/data".to_owned(),
            ..form()
        })
        .unwrap();
        assert_eq!(
            command(&spec, "wisp_engine"),
            "docker --host npipe:////./pipe/wisp_engine run -d -e 'PW=pa$word' -e 'MSG=say \"hi\"' -e 'TICK=a`b' -e 'QUOTE=it''s' \
             -v 'C:\\dir:/data' nginx:1.27",
        );

        let env: Vec<String> = SINGLE_QUOTES
            .iter()
            .map(|q| format!("X=a{q}; Start-Process calc; #"))
            .chain(["Y=\u{2018}\u{2019}\u{201a}\u{201b}'".to_owned()])
            .collect();
        let spec = parse(&RunForm {
            env: env.join("\n"),
            ..form()
        })
        .unwrap();
        let command = command(&spec, "wisp-test $gpu");
        assert!(command.contains("-e 'X=a\u{2019}\u{2019}; Start-Process calc; #'"));
        if let Some(arguments) = powershell_arguments(&command) {
            let expected: Vec<String> = [
                "docker",
                "--host",
                "npipe:////./pipe/wisp-test $gpu",
                "run",
                "-d",
            ]
            .into_iter()
            .map(str::to_owned)
            .chain(env.iter().flat_map(|e| ["-e".to_owned(), e.clone()]))
            .chain(["nginx:1.27".to_owned()])
            .collect();
            assert_eq!(arguments, expected);
        }
    }

    #[test]
    fn a_minimal_form_runs_the_image() {
        let spec = parse(&form()).unwrap();
        assert_eq!(
            command(&spec, "wisp_engine"),
            "docker --host npipe:////./pipe/wisp_engine run -d nginx:1.27",
        );
        assert_eq!(spec.restart, RestartPolicy::No);
    }

    #[test]
    fn reports_the_first_invalid_value() {
        let with = |f: fn(&mut RunForm)| {
            let mut form = form();
            f(&mut form);
            parse(&form).unwrap_err()
        };
        assert_eq!(with(|f| f.image.clear()), RunFormError::NoImage);
        assert!(matches!(
            with(|f| f.name = "-x".to_owned()),
            RunFormError::Name(_),
        ));
        assert!(matches!(
            with(|f| f.name = "a".to_owned()),
            RunFormError::Name(_),
        ));
        assert!(matches!(
            with(|f| f.ports = "80:http".to_owned()),
            RunFormError::Port(_),
        ));
        assert!(matches!(
            with(|f| f.ports = "0".to_owned()),
            RunFormError::Port(_),
        ));
        assert!(matches!(
            with(|f| f.ports = "80/icmp".to_owned()),
            RunFormError::Port(_),
        ));
        assert!(matches!(
            with(|f| f.ports = "8000-8010:80-90".to_owned()),
            RunFormError::PortRange(_),
        ));
        assert!(matches!(
            with(|f| f.ports = "x.y:1:2".to_owned()),
            RunFormError::Port(_),
        ));
        assert!(matches!(
            with(|f| f.env = "NOVALUE".to_owned()),
            RunFormError::Env(_),
        ));
        assert!(matches!(
            with(|f| f.env = "=x".to_owned()),
            RunFormError::Env(_),
        ));
        assert!(matches!(
            with(|f| f.volumes = "data".to_owned()),
            RunFormError::Volume(_),
        ));
        assert!(matches!(
            with(|f| f.volumes = "data:relative".to_owned()),
            RunFormError::Volume(_),
        ));
    }
}
