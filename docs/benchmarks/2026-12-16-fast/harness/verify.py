"""Verify the comparison bundle and recompute benchmark statistics."""
import csv
from collections import Counter
import hashlib
import json
from pathlib import Path
import re
import subprocess
from statistics import median
import sys

if not __debug__:
    raise SystemExit("Run with assertions enabled")
here = Path(__file__).resolve().parent
root = here.parent
listed = set()
for line in (root/"SHA256SUMS").read_text(encoding="utf-8").splitlines():
    digest, filename = line.split("  ", 1)
    target = (root/filename).resolve()
    assert root in target.parents and filename not in listed and target.is_file()
    listed.add(filename)
    # This report contains only UTF-8 text. Accept a git checkout that has
    # translated LF to CRLF, including for PowerShell and the CSVs.
    content = target.read_bytes().replace(b"\r\n",b"\n")
    assert hashlib.sha256(content).hexdigest() == digest, filename
required = {"index.html", "summary.csv", "README.md", "data/artifacts.json",
            "data/samples.csv", "data/cases.csv", "data/profiles.csv", "data/startup.csv",
            "data/resources.csv", "harness/verify.py", "harness/compare.py", "harness/run.py",
            "harness/areas.py", "harness/focus.py", "harness/README.md", "data/platform.json",
            "data/shutdown.csv", "data/copy.csv", "data/persistence.csv", "harness/template.html",
            "harness/overhead.py", "harness/prepare.py", "harness/collect.py",
            "data/archive-clients.csv", "harness/crossover.ps1", "harness/archive_control.py",
            "data/windows-pipe.csv", "harness/pipecheck.ps1"}
assert required <= listed
print(len(listed), "files verified", flush=True)
builds = json.loads((root / "data/artifacts.json").read_text(encoding="utf-8"))
before = builds["before"]["files"]
after = builds["after"]["files"]
for key in ["docker.exe","docker-compose.exe","docker-buildx.exe"]:
    assert before[key] == after[key]
for key in ["dockerd", "crun", "runtime", "distro"]:
    assert builds["before"][key] == builds["after"][key]
assert "nft" not in builds["before"] and re.fullmatch(r"[a-f0-9]{64}", builds["after"]["nft"])
for key in ["wisp.exe","wispd.exe","Wisp.Fast.psm1","wisp-distro.tar.gz","wisp-distro.vhdx"]:
    assert before[key] != after[key] and re.fullmatch(r"[a-f0-9]{64}", after[key])
def load(name):
    with (root/"data"/(name+".csv")).open(encoding="utf-8",newline="") as stream:
        return list(csv.DictReader(stream))
profiles = load("profiles")
def identity(row):
    return row["wave"], row["variant"], row["order"]

ids = {identity(profile) for profile in profiles}
assert len(ids) == 8
for name, per_profile in [("startup",11), ("shutdown",11), ("copy",14), ("persistence",1)]:
    assert Counter(map(identity,load(name))) == {key:per_profile for key in ids}
for r in load("persistence"):
    assert all(v=="1" for k,v in r.items() if k not in ("wave","variant","order"))
for i in range(7):
    pairs = [r for r in load("copy") if int(r["round"])==i]
    assert {(identity(r),r["kind"]) for r in pairs} == {
        (key, kind) for key in ids for kind in ("reference","ordinary")}
    assert len({(r["during"],r["after"],r["digest"]) for r in pairs})==1
    expected_mode = "555" if i%2 else "755"
    assert pairs[0]["during"] == pairs[0]["after"]
    assert pairs[0]["after"].startswith(expected_mode + " 0 0 32768 ")
for row in load("startup"):
    assert row["vm_present"] == row["module"] == "True"
    assert float(row["ready_ps_ms"]) >= float(row["start_ms"]) > 0
for row in load("shutdown"):
    assert float(row["through_unload_ms"]) >= float(row["stop_ms"]) > 0
pipe = load("windows-pipe")
assert len(pipe)==48 and {(r["sender"],int(r["round"])) for r in pipe} == {
    (s,i) for s in ("before","after") for i in range(1,25)}
assert len({r["sha256"] for r in pipe})==1 and all(int(r["bytes"])==16778752 for r in pipe)
assert all(float(r["reply_ms"])>=float(r["drain_ms"])>0 for r in pipe)
for sender in ("before","after"):
    value = median(float(r["drain_ms"]) for r in pipe if r["sender"]==sender)
    print(sender, "client to local test receiver", round(value,2), "ms", flush=True)
for profile in profiles:
    expected = builds[profile["variant"]]
    assert profile["bundle"] == expected["files"]["wisp-distro.tar.gz"]
    assert profile["shim"] == expected["shim"]
    assert profile["compiler_samples"] == profile["oom"] == "0"
    assert profile["start"] < profile["end"]
    assert int(profile["validated_shell_frames"]) == 175
for prev,nxt in zip(profiles,profiles[1:]):
    assert prev["end"] < nxt["start"]
for state in load("resources"):
    assert state["oom_kill"] == state["builds"] == "0"
    assert identity(state) in ids
for r in load("samples"):
    block, work = r["key"].split("/")
    if block in ("natural", "copyfile", "requests", "ports") or work in ("network-members", "directory-build-16m"):
        assert r["returned_in_shell"] == str(r["variant"] == "after" and work != "copy-reference")
subprocess.run([sys.executable, "-B", str(here/"compare.py"), str(root)], check=True)
subprocess.run([sys.executable, "-B", str(here/"focus.py"), str(root)], check=True)
subprocess.run([sys.executable, "-B", str(here/"overhead.py"), str(root)], check=True)
subprocess.run([sys.executable, "-B", str(here/"archive_control.py"), str(root)], check=True)
