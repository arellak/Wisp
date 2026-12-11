use std::borrow::Cow;

use serde_json::Value;
use wisp_platform::host_path::is_msys_path_list;
use wisp_platform::{HostPaths, PathError};

use super::{ApiRoute, Outcome, RequestRewriter, RewriteError};

#[derive(Debug, Clone)]
pub struct PathRewriter<P> {
    paths: P,
}

impl<P: HostPaths> PathRewriter<P> {
    pub fn new(paths: P) -> Self {
        Self { paths }
    }

    pub fn paths(&self) -> &P {
        &self.paths
    }
}

impl<P: HostPaths> RequestRewriter for PathRewriter<P> {
    fn handles(&self, route: ApiRoute) -> bool {
        matches!(
            route,
            ApiRoute::ContainerCreate
                | ApiRoute::VolumeCreate
                | ApiRoute::ServiceCreate
                | ApiRoute::ServiceUpdate,
        )
    }

    fn rewrite(&self, route: ApiRoute, body: &mut Value) -> Result<Outcome, RewriteError> {
        match route {
            ApiRoute::ContainerCreate => rewrite_container_create(&self.paths, body),
            ApiRoute::VolumeCreate => rewrite_volume_create(&self.paths, body),
            ApiRoute::ServiceCreate | ApiRoute::ServiceUpdate => {
                rewrite_service_spec(&self.paths, body)
            }
        }
    }
}

pub fn translate_bind<'a>(paths: &dyn HostPaths, spec: &'a str) -> Result<Cow<'a, str>, PathError> {
    if is_msys_path_list(spec) {
        return Err(PathError::MsysMangled {
            spec: spec.to_owned(),
        });
    }
    let Some(end) = bind_source_end(spec) else {
        return Ok(Cow::Borrowed(spec));
    };
    let (source, rest) = spec.split_at(end);
    if is_volume_name(source) {
        return Ok(Cow::Borrowed(spec));
    }
    let translated = paths.translate_host_path(source)?;
    if translated == source {
        return Ok(Cow::Borrowed(spec));
    }
    Ok(Cow::Owned(translated + rest))
}

pub fn rewrite_container_create(
    paths: &dyn HostPaths,
    body: &mut Value,
) -> Result<Outcome, RewriteError> {
    let Some(host_config) = body.get_mut("HostConfig").and_then(Value::as_object_mut) else {
        return Ok(Outcome::Unchanged);
    };
    let mut changed = false;
    if let Some(binds) = host_config.get_mut("Binds").and_then(Value::as_array_mut) {
        for bind in binds {
            let Some(spec) = bind.as_str() else {
                continue;
            };
            let translated = match translate_bind(paths, spec) {
                Ok(Cow::Borrowed(_)) => continue,
                Ok(Cow::Owned(translated)) => translated,
                Err(reason) => {
                    return Err(RewriteError::Bind {
                        spec: spec.to_owned(),
                        reason,
                    });
                }
            };
            *bind = Value::String(translated);
            changed = true;
        }
    }
    if let Some(mounts) = host_config.get_mut("Mounts") {
        changed |= rewrite_mount_list(paths, mounts)?;
    }
    Ok(Outcome::from_changed(changed))
}

pub fn rewrite_mount(paths: &dyn HostPaths, mount: &mut Value) -> Result<Outcome, RewriteError> {
    let Some(mount) = mount.as_object_mut() else {
        return Ok(Outcome::Unchanged);
    };
    let mount_type = mount
        .get("Type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let changed = match mount_type {
        "bind" => {
            let Some(slot) = mount.get_mut("Source") else {
                return Ok(Outcome::Unchanged);
            };
            let Some(source) = slot.as_str().filter(|s| !s.is_empty()) else {
                return Ok(Outcome::Unchanged);
            };
            let translated =
                paths
                    .translate_host_path(source)
                    .map_err(|reason| RewriteError::Mount {
                        mount_type: "bind".to_owned(),
                        reason,
                    })?;
            replace_string(slot, translated)
        }
        "volume" => {
            let Some(driver_config) = mount
                .get_mut("VolumeOptions")
                .and_then(|options| options.get_mut("DriverConfig"))
                .and_then(Value::as_object_mut)
            else {
                return Ok(Outcome::Unchanged);
            };
            let local = is_local_driver(driver_config.get("Name"));
            rewrite_bind_device(paths, local, driver_config.get_mut("Options"))?
        }
        "npipe" => {
            return Err(RewriteError::Mount {
                mount_type: "npipe".to_owned(),
                reason: PathError::NamedPipe,
            });
        }
        _ => false,
    };
    Ok(Outcome::from_changed(changed))
}

pub fn rewrite_volume_create(
    paths: &dyn HostPaths,
    body: &mut Value,
) -> Result<Outcome, RewriteError> {
    let Some(body) = body.as_object_mut() else {
        return Ok(Outcome::Unchanged);
    };
    let local = is_local_driver(body.get("Driver"));
    let changed = rewrite_bind_device(paths, local, body.get_mut("DriverOpts"))?;
    Ok(Outcome::from_changed(changed))
}

pub fn rewrite_service_spec(
    paths: &dyn HostPaths,
    body: &mut Value,
) -> Result<Outcome, RewriteError> {
    let Some(mounts) = body
        .get_mut("TaskTemplate")
        .and_then(|task| task.get_mut("ContainerSpec"))
        .and_then(|spec| spec.get_mut("Mounts"))
    else {
        return Ok(Outcome::Unchanged);
    };
    Ok(Outcome::from_changed(rewrite_mount_list(paths, mounts)?))
}

fn rewrite_mount_list(paths: &dyn HostPaths, mounts: &mut Value) -> Result<bool, RewriteError> {
    let Some(mounts) = mounts.as_array_mut() else {
        return Ok(false);
    };
    let mut changed = false;
    for mount in mounts {
        changed |= rewrite_mount(paths, mount)? == Outcome::Changed;
    }
    Ok(changed)
}

fn rewrite_bind_device(
    paths: &dyn HostPaths,
    local_driver: bool,
    options: Option<&mut Value>,
) -> Result<bool, RewriteError> {
    if !local_driver {
        return Ok(false);
    }
    let Some(options) = options.and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let binds = options
        .get("o")
        .and_then(Value::as_str)
        .is_some_and(has_bind_option);
    if !binds {
        return Ok(false);
    }
    let Some(slot) = options.get_mut("device") else {
        return Ok(false);
    };
    let Some(device) = slot.as_str() else {
        return Ok(false);
    };
    let translated =
        paths
            .translate_host_path(device)
            .map_err(|reason| RewriteError::VolumeDevice {
                device: device.to_owned(),
                reason,
            })?;
    Ok(replace_string(slot, translated))
}

fn replace_string(slot: &mut Value, value: String) -> bool {
    if slot.as_str() == Some(value.as_str()) {
        return false;
    }
    *slot = Value::String(value);
    true
}

fn is_local_driver(driver: Option<&Value>) -> bool {
    match driver {
        None | Some(Value::Null) => true,
        Some(Value::String(name)) => name.is_empty() || name == "local",
        Some(_) => false,
    }
}

fn has_bind_option(options: &str) -> bool {
    options
        .split(',')
        .any(|option| matches!(option.trim(), "bind" | "rbind"))
}

fn is_sep(b: u8) -> bool {
    b == b'\\' || b == b'/'
}

fn bind_source_end(spec: &str) -> Option<usize> {
    let skip = match spec.as_bytes() {
        [s1, s2, b'?' | b'.', s3, letter, b':', ..]
            if is_sep(*s1) && is_sep(*s2) && is_sep(*s3) && letter.is_ascii_alphabetic() =>
        {
            6
        }
        [letter, b':', ..] if letter.is_ascii_alphabetic() => 2,
        _ => 0,
    };
    spec[skip..].find(':').map(|i| i + skip)
}

fn is_volume_name(source: &str) -> bool {
    match source.as_bytes() {
        [b'\\' | b'/' | b'.' | b'~', ..] => false,
        [letter, b':', ..] if letter.is_ascii_alphabetic() => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use wisp_platform::wsl::WslHostPaths;

    use super::super::{BodyRewrite, rewrite_body};
    use super::*;

    #[derive(Debug)]
    enum Kind {
        Empty,
        Relative,
        Tilde,
        DriveRelative,
        MsysMangled,
        MsysRootPath,
        UncShare,
        NamedPipe,
        CrossDistro(&'static str, &'static str),
    }

    #[derive(Debug)]
    enum Expect {
        Out(&'static str),
        Err(Kind),
    }

    fn is_kind(err: &PathError, kind: &Kind) -> bool {
        match (err, kind) {
            (PathError::Empty, Kind::Empty)
            | (PathError::Relative { .. }, Kind::Relative)
            | (PathError::Tilde { .. }, Kind::Tilde)
            | (PathError::DriveRelative { .. }, Kind::DriveRelative)
            | (PathError::MsysMangled { .. }, Kind::MsysMangled)
            | (PathError::MsysRootPath { .. }, Kind::MsysRootPath)
            | (PathError::UncShare { .. }, Kind::UncShare)
            | (PathError::NamedPipe, Kind::NamedPipe) => true,
            (PathError::CrossDistro { distro, path, .. }, Kind::CrossDistro(d, p)) => {
                distro == d && path == p
            }
            _ => false,
        }
    }

    #[test]
    fn translate_bind_matrix() {
        use Expect::{Err, Out};
        use Kind::*;
        let rows: &[(&str, &str, Expect)] = &[
            ("B01", r"C:\src:/app", Out("/mnt/c/src:/app")),
            ("B02", r"c:/src:/app", Out("/mnt/c/src:/app")),
            ("B03", r"C:\src:/app:ro", Out("/mnt/c/src:/app:ro")),
            ("B04", r"C:\src:/app:ro,Z", Out("/mnt/c/src:/app:ro,Z")),
            (
                "B05",
                r"C:\src:/app:rshared",
                Out("/mnt/c/src:/app:rshared"),
            ),
            ("B06", r"C:\src:/app:cached", Out("/mnt/c/src:/app:cached")),
            ("B07", r"C:\src:/app:bogus", Out("/mnt/c/src:/app:bogus")),
            ("B08", r"C:\:/c", Out("/mnt/c:/c")),
            ("B09", r"C:/:/c", Out("/mnt/c:/c")),
            ("B10", r"C::/c", Err(DriveRelative)),
            ("B11", r"C:src:/app", Err(DriveRelative)),
            (
                "B12",
                r"G:\w\Proj Ü space\src:/app:rw",
                Out("/mnt/g/w/Proj Ü space/src:/app:rw"),
            ),
            ("B13", r"C:\src\:/app", Out("/mnt/c/src:/app")),
            (
                "B14",
                r"/var/run/docker.sock:/var/run/docker.sock",
                Out("/var/run/docker.sock:/var/run/docker.sock"),
            ),
            (
                "B15",
                r"/var/run/docker.sock:/var/run/docker.sock:rw",
                Out("/var/run/docker.sock:/var/run/docker.sock:rw"),
            ),
            (
                "B16",
                r"//var/run/docker.sock:/var/run/docker.sock",
                Out("/var/run/docker.sock:/var/run/docker.sock"),
            ),
            (
                "B17",
                r"//var/run/docker.sock://var/run/docker.sock",
                Out("/var/run/docker.sock://var/run/docker.sock"),
            ),
            ("B18", r"mydata:/data", Out("mydata:/data")),
            (
                "B19",
                r"mydata:/data:ro,nocopy",
                Out("mydata:/data:ro,nocopy"),
            ),
            ("B20", r"src:/app", Out("src:/app")),
            (
                "B21",
                r"volopts_relbind:/rel:rw",
                Out("volopts_relbind:/rel:rw"),
            ),
            ("B22", r"./src:/app", Err(Relative)),
            ("B23", r".:/extra:rw", Err(Relative)),
            ("B24", r"../proj:/app", Err(Relative)),
            ("B25", r"..\proj:/app", Err(Relative)),
            ("B26", r"~/src:/app", Err(Tilde)),
            (
                "B27",
                r"\\wsl.localhost\Ubuntu\home\x:/app",
                Err(CrossDistro("Ubuntu", "/home/x")),
            ),
            (
                "B28",
                r"\\wsl.localhost\wisp\home\x:/app",
                Out("/home/x:/app"),
            ),
            ("B29", r"\\server\share\dir:/app", Err(UncShare)),
            ("B30", r"//server/share/dir:/app", Err(UncShare)),
            ("B31", r"\\?\C:\src:/app", Out("/mnt/c/src:/app")),
            ("B32", r"\\.\C:\src:/app", Out("/mnt/c/src:/app")),
            (
                "B33",
                r"\\.\pipe\docker_engine:\\.\pipe\docker_engine",
                Err(NamedPipe),
            ),
            (
                "B34",
                r"//./pipe/docker_engine://./pipe/docker_engine",
                Err(NamedPipe),
            ),
            (
                "B35",
                r"G:\w\proj;C:\Program Files\Git\app",
                Err(MsysMangled),
            ),
            ("B36", r".;C:\Program Files\Git\app", Err(MsysMangled)),
            (
                "B37",
                r"C:\Program Files\Git\var\run\docker.sock;C:\Program Files\Git\var\run\docker.sock",
                Err(MsysMangled),
            ),
            (
                "B38",
                r"G:\w\proj;C:\Program Files\Git\app;ro",
                Err(MsysMangled),
            ),
            (
                "B39",
                r"\\wsl.localhost\Ubuntu\home\x;C:\Program Files\Git\app",
                Err(MsysMangled),
            ),
            ("B40", r"/c/src:/app", Out("/mnt/c/src:/app")),
            ("B41", r"//c/src:/app", Out("/mnt/c/src:/app")),
            ("B42", r"/g/w/proj:/pwd:rw", Out("/mnt/g/w/proj:/pwd:rw")),
            ("B43", r"G:/w/proj:/app", Out("/mnt/g/w/proj:/app")),
            ("B44", r"C:\src:C:\app", Out(r"/mnt/c/src:C:\app")),
            ("B45", r"C:\src:app", Out("/mnt/c/src:app")),
            ("B46", r"/home/user/src:/app", Out("/home/user/src:/app")),
            ("B47", r"/mnt/c/src:/app", Out("/mnt/c/src:/app")),
            (
                "B48",
                r"/run/desktop/mnt/host/c/src:/app",
                Out("/mnt/c/src:/app"),
            ),
            (
                "B49",
                r"C:\Users\me\cfg:/home-cfg:rw",
                Out("/mnt/c/Users/me/cfg:/home-cfg:rw"),
            ),
            (
                "B50",
                r"C:\Users\me/src:/app",
                Out("/mnt/c/Users/me/src:/app"),
            ),
        ];
        assert_eq!(rows.len(), 50);
        let paths = WslHostPaths::default();
        for (id, input, expected) in rows {
            let actual = translate_bind(&paths, input);
            let ok = match (&actual, expected) {
                (Ok(out), Out(want)) => out == want,
                (Result::Err(err), Err(kind)) => is_kind(err, kind),
                _ => false,
            };
            assert!(ok, "{id}: expected {expected:?}, got {actual:?}");
        }
    }

    #[test]
    fn translate_bind_borrows_unchanged_specs() {
        let paths = WslHostPaths::default();
        for spec in [
            "mydata:/data",
            "/var/run/docker.sock:/x",
            "/mnt/c/src:/app",
            "C",
        ] {
            assert!(matches!(translate_bind(&paths, spec), Ok(Cow::Borrowed(_))));
        }
    }

    #[test]
    fn mounts_matrix() {
        use Expect::{Err, Out};
        use Kind::*;
        let rows: &[(&str, &str, Expect)] = &[
            (
                "M01",
                r#"{"Type":"bind","Source":"C:\\src","Target":"/app"}"#,
                Out(r#"{"Type":"bind","Source":"/mnt/c/src","Target":"/app"}"#),
            ),
            (
                "M02",
                r#"{"Type":"bind","Source":"c:/src","Target":"/app","ReadOnly":true}"#,
                Out(r#"{"Type":"bind","Source":"/mnt/c/src","Target":"/app","ReadOnly":true}"#),
            ),
            (
                "M03",
                r#"{"Type":"bind","Source":"C:\\src","Target":"/app","Consistency":"cached","BindOptions":{"Propagation":"rslave"}}"#,
                Out(
                    r#"{"Type":"bind","Source":"/mnt/c/src","Target":"/app","Consistency":"cached","BindOptions":{"Propagation":"rslave"}}"#,
                ),
            ),
            (
                "M04",
                r#"{"Type":"bind","Source":"./src","Target":"/app"}"#,
                Err(Relative),
            ),
            (
                "M05",
                r#"{"Type":"bind","Source":"src","Target":"/app"}"#,
                Err(Relative),
            ),
            (
                "M06",
                r#"{"Type":"bind","Source":"/var/run/docker.sock","Target":"/var/run/docker.sock"}"#,
                Out(
                    r#"{"Type":"bind","Source":"/var/run/docker.sock","Target":"/var/run/docker.sock"}"#,
                ),
            ),
            (
                "M07",
                r#"{"Type":"bind","Source":"C:/Program Files/Git/var/run/docker.sock","Target":"/var/run/docker.sock"}"#,
                Err(MsysRootPath),
            ),
            (
                "M08",
                r#"{"Type":"bind","Source":"\\\\wsl.localhost\\Ubuntu\\home\\x","Target":"/app"}"#,
                Err(CrossDistro("Ubuntu", "/home/x")),
            ),
            (
                "M09",
                r#"{"Type":"bind","Source":"G:/w/proj","Target":"/app"}"#,
                Out(r#"{"Type":"bind","Source":"/mnt/g/w/proj","Target":"/app"}"#),
            ),
            (
                "M10",
                r#"{"Type":"bind","Source":"/g/w/proj","Target":"/app"}"#,
                Out(r#"{"Type":"bind","Source":"/mnt/g/w/proj","Target":"/app"}"#),
            ),
            (
                "M11",
                r#"{"Type":"bind","Source":"G:\\w\\proj\\secret.txt","Target":"/run/secrets/s1","ReadOnly":true}"#,
                Out(
                    r#"{"Type":"bind","Source":"/mnt/g/w/proj/secret.txt","Target":"/run/secrets/s1","ReadOnly":true}"#,
                ),
            ),
            (
                "M12",
                r#"{"Type":"bind","Target":"/app"}"#,
                Out(r#"{"Type":"bind","Target":"/app"}"#),
            ),
            (
                "M13",
                r#"{"Type":"volume","Source":"vol1","Target":"/data"}"#,
                Out(r#"{"Type":"volume","Source":"vol1","Target":"/data"}"#),
            ),
            (
                "M14",
                r#"{"Type":"volume","Source":"vol1","Target":"/data","VolumeOptions":{"DriverConfig":{"Name":"local","Options":{"device":"C:\\data","o":"bind","type":"none"}}}}"#,
                Out(
                    r#"{"Type":"volume","Source":"vol1","Target":"/data","VolumeOptions":{"DriverConfig":{"Name":"local","Options":{"device":"/mnt/c/data","o":"bind","type":"none"}}}}"#,
                ),
            ),
            (
                "M15",
                r#"{"Type":"volume","Source":"vol1","Target":"/data","VolumeOptions":{"DriverConfig":{"Name":"","Options":{"device":"C:\\data","o":"bind","type":"none"}}}}"#,
                Out(
                    r#"{"Type":"volume","Source":"vol1","Target":"/data","VolumeOptions":{"DriverConfig":{"Name":"","Options":{"device":"/mnt/c/data","o":"bind","type":"none"}}}}"#,
                ),
            ),
            (
                "M16",
                r#"{"Type":"volume","Source":"vol1","Target":"/data","VolumeOptions":{"DriverConfig":{"Name":"local","Options":{"device":"//x/share","o":"addr=x","type":"cifs"}}}}"#,
                Out(
                    r#"{"Type":"volume","Source":"vol1","Target":"/data","VolumeOptions":{"DriverConfig":{"Name":"local","Options":{"device":"//x/share","o":"addr=x","type":"cifs"}}}}"#,
                ),
            ),
            (
                "M17",
                r#"{"Type":"npipe","Source":"\\\\.\\pipe\\docker_engine","Target":"\\\\.\\pipe\\docker_engine"}"#,
                Err(NamedPipe),
            ),
            (
                "M18",
                r#"{"Type":"tmpfs","Target":"/tmp"}"#,
                Out(r#"{"Type":"tmpfs","Target":"/tmp"}"#),
            ),
            (
                "M19",
                r#"{"Type":"bind","Source":"C:\\src","Target":"C:\\app"}"#,
                Out(r#"{"Type":"bind","Source":"/mnt/c/src","Target":"C:\\app"}"#),
            ),
        ];
        assert_eq!(rows.len(), 19);
        let paths = WslHostPaths::default();
        for (id, input, expected) in rows {
            let mut mount: Value = serde_json::from_str(input).unwrap();
            let outcome = rewrite_mount(&paths, &mut mount);
            match (outcome, expected) {
                (Ok(outcome), Out(want)) => {
                    assert_eq!(mount.to_string(), *want, "{id}");
                    let changed = input != want;
                    assert_eq!(outcome == Outcome::Changed, changed, "{id}");
                }
                (Result::Err(err), Err(kind)) => {
                    assert!(is_kind(err.reason(), kind), "{id}: got {err:?}");
                }
                (actual, _) => panic!("{id}: expected {expected:?}, got {actual:?}"),
            }
        }
    }

    #[test]
    fn volume_create_matrix() {
        use Expect::{Err, Out};
        use Kind::*;
        let rows: &[(&str, &str, Expect)] = &[
            (
                "V01",
                r#"{"Driver":"local","DriverOpts":{"type":"none","o":"bind","device":"C:\\data"}}"#,
                Out("/mnt/c/data"),
            ),
            (
                "V02",
                r#"{"DriverOpts":{"type":"none","o":"bind","device":"c:/data"}}"#,
                Out("/mnt/c/data"),
            ),
            (
                "V03",
                r#"{"Driver":"","DriverOpts":{"type":"none","o":"bind","device":"G:/w/proj/data"}}"#,
                Out("/mnt/g/w/proj/data"),
            ),
            (
                "V04",
                r#"{"Driver":"local","DriverOpts":{"type":"none","o":"bind","device":"./data"}}"#,
                Err(Relative),
            ),
            (
                "V05",
                r#"{"Driver":"local","DriverOpts":{"type":"none","o":"rbind,ro","device":"D:\\x"}}"#,
                Out("/mnt/d/x"),
            ),
            (
                "V06",
                r#"{"Driver":"local","DriverOpts":{"type":"none","o":"bind","device":"/data"}}"#,
                Out("/data"),
            ),
            (
                "V07",
                r#"{"Driver":"local","DriverOpts":{"type":"none","o":"bind","device":"/c/abs"}}"#,
                Out("/mnt/c/abs"),
            ),
            (
                "V08",
                r#"{"Driver":"local","DriverOpts":{"type":"cifs","o":"addr=fileserver,username=u","device":"//fileserver/share"}}"#,
                Out("//fileserver/share"),
            ),
            (
                "V09",
                r#"{"Driver":"local","DriverOpts":{"type":"nfs","o":"addr=10.0.0.1,rw","device":":/export"}}"#,
                Out(":/export"),
            ),
            (
                "V10",
                r#"{"Driver":"some-plugin","DriverOpts":{"o":"bind","device":"C:\\x"}}"#,
                Out(r"C:\x"),
            ),
            (
                "V11",
                r#"{"Driver":"local","DriverOpts":{"type":"none","o":"bind","device":"\\\\wsl.localhost\\Ubuntu\\data"}}"#,
                Err(CrossDistro("Ubuntu", "/data")),
            ),
            (
                "V12",
                r#"{"Driver":"local","DriverOpts":{"type":"tmpfs","device":"tmpfs","o":"size=100m"}}"#,
                Out("tmpfs"),
            ),
        ];
        assert_eq!(rows.len(), 12);
        let paths = WslHostPaths::default();
        for (id, input, expected) in rows {
            let mut body: Value = serde_json::from_str(input).unwrap();
            let before = body["DriverOpts"]["device"].clone();
            match (rewrite_volume_create(&paths, &mut body), expected) {
                (Ok(outcome), Out(want)) => {
                    assert_eq!(body["DriverOpts"]["device"], *want, "{id}");
                    assert_eq!(outcome == Outcome::Changed, before != *want, "{id}");
                }
                (Result::Err(err), Err(kind)) => {
                    assert!(is_kind(err.reason(), kind), "{id}: got {err:?}");
                    assert!(matches!(err, RewriteError::VolumeDevice { .. }), "{id}");
                }
                (actual, _) => panic!("{id}: expected {expected:?}, got {actual:?}"),
            }
        }
    }

    #[test]
    fn empty_bind_source_and_device_errors() {
        let paths = WslHostPaths::default();
        let mut body: Value =
            serde_json::from_str(r#"{"DriverOpts":{"o":"bind","device":""}}"#).unwrap();
        let err = rewrite_volume_create(&paths, &mut body).unwrap_err();
        assert!(is_kind(err.reason(), &Kind::Empty));
    }

    #[test]
    fn container_create_keeps_null_fields_and_reports_the_spec() {
        let rewriter = PathRewriter::new(WslHostPaths::default());
        let mut body: Value =
            serde_json::from_str(r#"{"HostConfig":{"Binds":null,"Mounts":null}}"#).unwrap();
        let outcome = rewriter.rewrite(ApiRoute::ContainerCreate, &mut body);
        assert_eq!(outcome, Ok(Outcome::Unchanged));
        assert_eq!(
            body.to_string(),
            r#"{"HostConfig":{"Binds":null,"Mounts":null}}"#,
        );

        let mut body: Value =
            serde_json::from_str(r#"{"HostConfig":{"Binds":["C:\\ok:/ok","./src:/app"]}}"#)
                .unwrap();
        let err = rewriter
            .rewrite(ApiRoute::ContainerCreate, &mut body)
            .unwrap_err();
        assert!(matches!(&err, RewriteError::Bind { spec, .. } if spec == "./src:/app"));
    }

    #[test]
    fn service_spec_mounts_are_translated() {
        let rewriter = PathRewriter::new(WslHostPaths::default());
        let mut body: Value = serde_json::from_str(
            r#"{"Name":"s","TaskTemplate":{"ContainerSpec":{"Image":"alpine","Mounts":[{"Type":"bind","Source":"C:\\src","Target":"/app"}]}}}"#,
        )
        .unwrap();
        let outcome = rewriter.rewrite(ApiRoute::ServiceUpdate, &mut body);
        assert_eq!(outcome, Ok(Outcome::Changed));
        assert_eq!(
            body["TaskTemplate"]["ContainerSpec"]["Mounts"][0]["Source"],
            "/mnt/c/src",
        );
    }

    #[test]
    fn rewrite_body_passes_through_unchanged_and_invalid_bodies() {
        let rewriter = PathRewriter::new(WslHostPaths::default());
        let route = ApiRoute::ContainerCreate;
        assert_eq!(
            rewrite_body(&rewriter, route, b"{not json"),
            Ok(BodyRewrite::Unchanged),
        );
        assert_eq!(
            rewrite_body(&rewriter, route, br#"{"HostConfig":{"Binds":["v:/data"]}}"#),
            Ok(BodyRewrite::Unchanged),
        );
        assert_eq!(
            rewrite_body(
                &rewriter,
                route,
                br#"{"Image":"a","HostConfig":{"Binds":["C:\\x:/x"]},"Labels":{}}"#,
            ),
            Ok(BodyRewrite::Replaced(
                br#"{"Image":"a","HostConfig":{"Binds":["/mnt/c/x:/x"]},"Labels":{}}"#.to_vec(),
            )),
        );
    }
}
