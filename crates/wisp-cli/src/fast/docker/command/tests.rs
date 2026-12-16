use serde_json::json;
use wisp_engine::rewrite::rewrite_container_create;
use wisp_platform::wsl::{MountRoot, WslHostPaths};

use super::{Command, Pipe};

mod service;

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

#[test]
fn raw_sources_stay_available_to_the_relays_custom_mount_root_and_bind_gate() {
    let Some(Command::Create(mut create)) = Command::parse(&words(&[
        "run",
        "--rm",
        "--pull=never",
        "-v",
        r"D:\work tree\π:/in:ro",
        "--volume=bench_data:/data:rw",
        "--mount",
        "type=bind,source=e:/outputs,target=/out",
        "--mount=type=volume,src=cache-2,dst=/cache,readonly",
        "alpine",
        "echo",
        "--volume",
        "other:/ignored",
    ])) else {
        panic!("missing local run");
    };
    assert!(create.run && !create.pull_if_missing);
    assert_eq!(
        create.body["Cmd"],
        json!(["echo", "--volume", "other:/ignored"]),
    );
    assert_eq!(
        create.body["HostConfig"],
        json!({
            "AutoRemove": true,
            "Binds": [r"D:\work tree\π:/in:ro", "bench_data:/data:rw"],
            "Mounts": [
                {"Type":"bind", "Source":"e:/outputs", "Target":"/out", "ReadOnly":false},
                {"Type":"volume", "Source":"cache-2", "Target":"/cache", "ReadOnly":true},
            ],
        }),
    );
    let paths = WslHostPaths::new(MountRoot::new("/drives").unwrap(), "wisp-test-fixture");
    rewrite_container_create(&paths, &mut create.body).unwrap();
    let host = &create.body["HostConfig"];
    assert_eq!(
        host["Binds"],
        json!(["/drives/d/work tree/π:/in:ro", "bench_data:/data:rw"]),
    );
    assert_eq!(host["Mounts"][0]["Source"], "/drives/e/outputs");
    assert_eq!(host["Mounts"][1]["Source"], "cache-2");
}

#[test]
fn structured_binds_and_short_named_volumes_work_for_create_and_binary_runs() {
    let mount = r"type=bind,source=C:\project,destination=/src,readonly";
    let args = ["-v", "data:/out", "--mount", mount, "alpine", "cat"];
    let Some(Command::Create(create)) = Command::parse(&words(&[&["create"][..], &args].concat()))
    else {
        panic!("missing create");
    };
    let Some(Pipe::Run(run)) = Pipe::parse(&words(&[&["run", "--rm", "-i"][..], &args].concat()))
    else {
        panic!("missing pipe run");
    };
    assert!(!create.run);
    assert_eq!(run.body["OpenStdin"], true);
    for cmd in [create, run] {
        let host = &cmd.body["HostConfig"];
        assert_eq!(host["Binds"], json!(["data:/out"]));
        assert_eq!(
            host["Mounts"],
            json!([{"Type":"bind", "Source":r"C:\project", "Target":"/src", "ReadOnly":true}]),
        );
    }
}

#[test]
fn named_volume_population_and_subdirectory_selection_stay_explicit() {
    let Some(Command::Create(mut create)) = Command::parse(&words(&[
        "create",
        "-v",
        "work:/first:ro,nocopy",
        "-v",
        "output:/out:nocopy",
        "--mount",
        "type=volume,source=work,target=/cache,volume-nocopy,volume-subpath=node/cache,ro",
        "--mount",
        "type=volume,source=work,target=/copy,volume-subpath=client",
        "alpine",
    ])) else {
        panic!("missing local create");
    };
    let paths = WslHostPaths::new(MountRoot::new("/drives").unwrap(), "wisp-test-fixture");
    rewrite_container_create(&paths, &mut create.body).unwrap();
    let host = &create.body["HostConfig"];
    assert_eq!(
        host["Binds"],
        json!(["work:/first:ro,nocopy", "output:/out:nocopy"]),
    );
    assert_eq!(
        host["Mounts"],
        json!([
            {"Type":"volume","Source":"work","Target":"/cache","ReadOnly":true,
             "VolumeOptions":{"NoCopy":true,"Subpath":"node/cache"}},
            {"Type":"volume","Source":"work","Target":"/copy","ReadOnly":false,
             "VolumeOptions":{"Subpath":"client"}},
        ]),
    );
}

#[test]
fn ambiguous_or_unsupported_volumes_never_submit_a_partial_create() {
    for flags in [
        &["-v", "/anonymous"][..],
        &["--volume", "x:/ambiguous"],
        &["-v", "name:/"],
        &["-v", "name:/src/../dst"],
        &["-v", "name:/src:ro,rshared"],
        &["-v", "name:/src:rw:ro"],
        &["-v", "name:/src:nocopy,nocopy"],
        &["-v", "name:/src:rw,ro,nocopy"],
        &["-v", r"C:\sdk:/src:nocopy"],
        &[
            "--mount",
            "type=volume,src=data,dst=/x,volume-nocopy,volume-nocopy",
        ],
        &["--mount", "type=bind,src=C:/tmp,dst=/x,volume-nocopy"],
        &["--mount", "type=bind,src=C:/tmp,dst=/x,volume-subpath=lib"],
        &[
            "--mount",
            "type=volume,src=data,dst=/x,volume-subpath=../lib",
        ],
        &["--mount", "type=volume,src=data,dst=/x,volume-subpath=/lib"],
        &[
            "--mount",
            "type=volume,src=data,dst=/x,volume-subpath=lib/./a",
        ],
        &[
            "--mount",
            "type=volume,src=data,dst=/x,volume-subpath=a,volume-subpath=b",
        ],
        &["-v", "/var/run/docker.sock:/s"],
        &["-v", r"\\?\C:\src:/src"],
        &["-v", r"\\host\share:/src"],
        &["-v", r"C:\:/src"],
        &["-v", r"C:relative:/src"],
        &["-v", r"C:\tmp\..\other:/src"],
        &["-v", r"C:\tmp:file:/src"],
        &["-v", r"C:\tmp:/src:Z"],
        &[
            "-v",
            "name:/dup",
            "--mount",
            "type=bind,src=C:/tmp,dst=/dup",
        ],
        &[
            "-v",
            "data:/good",
            "--mount",
            "type=npipe,source=bad,target=/x",
        ],
        &["--mount", "type=volume,src=data,source=cache,dst=/x"],
        &["--mount", "type=volume,src=data,dst=/x,target=/y"],
        &[
            "--mount",
            "type=volume,src=data,target=/x,volume-driver=local",
        ],
        &["--mount", "type=volume,src=C:/tmp,target=/x"],
        &["--mount", "type=bind,src=./data,dst=/x"],
        &["--mount", "type=bind,src=/run,dst=/x"],
        &[
            "--mount",
            "type=bind,src=C:/tmp,dst=/x,bind-propagation=shared",
        ],
        &["--mount", "type=bind,src=C:/tmp,dst=/x,readonly,readonly"],
        &["--mount", r#"type=bind,"src=C:/dir,other",dst=/x"#],
        &["--mount", "type=volume,dst=/x"],
    ] {
        let args = [flags, &["alpine", "true"]].concat();
        let create = words(&[&["create"][..], &args].concat());
        let pipe = words(&[&["run", "--rm", "-i"][..], &args].concat());
        assert!(Command::parse(&create).is_none(), "{flags:?}");
        assert!(Pipe::parse(&pipe).is_none(), "{flags:?}");
    }
}
