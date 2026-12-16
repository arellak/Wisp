"""Collect verified, exact-coverage pairs from private lab output. Run without -O."""
import argparse
import csv
import json
import math
from pathlib import Path

if not __debug__:
    raise SystemExit("Run with assertions enabled")
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("results", type=Path)
parser.add_argument("destination", type=Path)
parser.add_argument("reference", type=Path, help="2026-12-15-three-way/summary.csv")
parser.add_argument("--prefix", default="bench")
args = parser.parse_args()
out = args.destination
out.mkdir(parents=True, exist_ok=True)

def read(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        return list(csv.DictReader(stream))

def config(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))

def save(name, rows):
    with (out / (name + ".csv")).open("w", encoding="utf-8", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=rows[0].keys(), lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)

def register(block, work, title, group, category=None):
    key = f"{block}/{work}"
    assert key not in cases, key
    cases[key] = dict(key=key, label=title, category=category or categories[block], group=group)

categories = dict(
    core="Lifecycle", parallel="Concurrency", services="Services", api="Engine API",
    network="Networks and volumes", compose="Compose", ioextra="Streams and TTY",
    http="HTTP", transfer="I/O", builds="Uncached builds", layers="Image layers",
    workflow="Shell workflows", persistence="Persistence", tasks="Tasks", peers="Peer HTTP",
    cycle="Task recovery", requests="Configured runs", ports="Port publishing",
    communication="Network membership", livecase="Shell workflows",
    natural="Uncached builds", copyfile="Uncached builds", ioarchive="Uncached builds",
)
cases = {}
for r in read(args.reference):
    if r["edition"] != "resident":
        continue
    group = "Additional"
    if r["historic_baseline_ms"]:
        assert float(r["historic_baseline_ms"]) > 100
        group = "Original 43"
    elif r["kind"] == "workflow":
        group = "Workflows"
    elif r["kind"] in {"component", "api", "memory"} or r["block"] in {"tasks", "peers", "cycle"}:
        group = "Controls"
    register(r["block"], r["work"], r["title"], group)
assert len(cases) == 130
assert sum(v["group"] == "Original 43" for v in cases.values()) == 43
for block, work, title in [
    ("natural", "directory-default", "Directory build, three RUN steps"),
    ("natural", "directory-none", "Directory build, three RUN steps, network off"),
    ("copyfile", "copy-ordinary", "Directory build with a 32 KiB COPY"),
    ("copyfile", "copy-reference", "Bundled Docker control with the same COPY"),
    ("requests", "run-configured-none", "Configured run and remove, network off"),
    ("requests", "run-configured-http", "Configured run, DNS, HTTP and remove"),
    ("ports", "create-published", "Create with a published TCP port"),
    ("ports", "port-lookup", "Look up a published TCP port"),
    ("communication", "network-members", "Inspect a network and its members"),
    ("communication", "network-disconnect-force", "Disconnect a network with --force"),
    ("livecase", "session-published", "Create, start, exec, port, stop and remove"),
    ("livecase", "session-configured", "Create, start, exec, stop and remove, network off"),
    ("ioarchive", "upload-build-16m", "Uncached archive with 16 MiB COPY and SHA-256"),
    ("ioarchive", "directory-build-16m", "Uncached directory with 16 MiB COPY and SHA-256"),
]:
    register(block, work, title, "Controls" if work == "copy-reference" else "Workflows")

samples, resources, starts, environment = [], [], [], []
stops, copies, restart_checks = [], [], []
blocks = None
for wave, pair in enumerate(["BA", "AB", "AB", "BA"], 1):
    for order, flag in enumerate(pair, 1):
        variant = "before" if flag == "B" else "after"
        label = f"{args.prefix}-{wave}-{variant}"
        root = args.results / label
        check = config(root / "verified.json")
        assert check["verified"] and check["label"] == label and check["edition"] == "resident"
        assert check["rounds"] == 6 and check["firewall"] == "nftables" and check["seed"] == wave
        assert check["compiler_samples"] == 0
        if blocks is None:
            blocks = check["blocks"].split(",")
            assert set(blocks) == set(categories)
        assert check["blocks"].split(",") == blocks
        who = dict(wave=wave, variant=variant, order=order)
        setup = config(root / "setup.json")
        assert setup["cap"] == 2**31 and setup["runtime"] == "wisp-crun"
        end = config(root / "after.json")
        assert "oom_kill 0" in end["memory_events"] and "oom 0" in end["memory_events"]
        persisted, = read(root / "persistence/persisted.csv")
        assert set(persisted.values()) == {"1"} and len(persisted) >= 9
        restart_checks.append({**who, **persisted})
        for r in read(root / "copyfile/metadata.csv"):
            copies.append({**who, **r})
        machine = read(root / "machine.csv")
        assert all(m["compiler_count"] == "0" for m in machine)
        assert len(machine) == check["host_samples"]
        first, last = machine[0], machine[-1]
        delta = lambda col: int(last[col]) - int(first[col])
        environment.append(dict(**who, start=first["utc"], end=last["utc"], host_samples=len(machine),
            min_free_mib=check["min_free_mib"], min_free_commit_mib=min(float(m["available_commit_mib"]) for m in machine),
            host_busy_pct=round(100*(1-delta("idle_ticks")/delta("machine_ticks")), 2), compiler_samples=0,
            host_busy_cpu_s=round((delta("machine_ticks")-delta("idle_ticks"))/1e7, 3),
            vhd_initial=setup["disk_bytes"], vhd_final=end["bytes"], bundle=setup["bundle"], shim=setup["shim"],
            first_run_ms=setup["first_run_ms"], image_import_ms=setup["image_import_ms"],
            oom=0, persisted=len(persisted), validated_shell_frames=check["frames"]))
        for r in read(root / "startup.csv"):
            starts.append({**who, **r})
        for r in read(root / "shutdown.csv"):
            stops.append({**who, **r})
        seen = set()
        for block in blocks:
            folder = root / block
            for record in read(folder / "resources.csv"):
                assert record["oom_kill"] == "0"
                resources.append({**who, "block":block, **record})
            response = folder / "checks.csv"
            routes = {r["key"]: r["returned_in_shell"] for r in read(response)} if response.exists() else {}
            for r in read(folder / "samples.csv"):
                assert not r["error"] and 0 < float(r["ms"]) < math.inf
                i = int(r["round"])
                if i < 1:
                    continue
                work = r["work"]
                key = f"{block}/{work}"
                assert key in cases and 1 <= i <= 6 and (key,i) not in seen, (root, key, i)
                seen.add((key,i))
                route = routes.get(f"{i}/{work}", "")
                # Silent successes cannot be identified by their output.
                if block in ("natural", "copyfile", "requests", "ports") or work in ("network-members", "directory-build-16m"):
                    assert route == str(variant == "after" and work != "copy-reference"), (key, i, route)
                samples.append(dict(**who, key=key, round=i, ms=r["ms"], units_s=r["units_s"],
                    ended_utc=r["utc"], returned_in_shell=route))
        assert len(seen) == check["measurements"] == 6*len(cases), (root, set(cases) - {k for k,i in seen})
save("cases",list(cases.values()))
save("samples",samples)
save("profiles",environment)
save("resources",resources)
save("startup",starts)
save("shutdown",stops)
save("copy",copies)
save("persistence",restart_checks)
print(len(samples), "observations,", len(cases), "cases,", len(environment), "profiles")
