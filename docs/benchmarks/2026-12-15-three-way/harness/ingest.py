"""Flatten only measured fields. Keep private daemon logs, host paths and identifiers out."""
import argparse
import csv
import json
import math
import re
from collections import Counter, defaultdict
from datetime import datetime
from pathlib import Path
from statistics import median

from schema import worklist

ROOT = Path(__file__).resolve().parent
MIB = 2 ** 20
RUN = re.compile(
    r"(\S+) +INFO .+engine started in (\d+) ms \(launched (\d+), "
    r"agent connected (\d+), containerd spawned (\d+), containerd ready (\d+), "
    r"dockerd ready (\d+), agent ready (\d+), transport ready (\d+) ms after the start began\)"
)
TIMING = "engine_ms launch_ms agent_ms spawn_ms containerd_ms dockerd_ms ready_ms transport_ms".split()
MEM_CASES = {"empty": 0, "sleep1": 1, "sleep5": 5, "sleep20": 20, "memory64": 1, "cpu50": 1}


def require(ok, *message):
    if not ok:
        raise ValueError(*message)


def read(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        return list(csv.DictReader(stream))


def obj(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def dump(path, rows):
    if not rows:
        return
    names = dict.fromkeys(k for row in rows for k in row)
    with path.open("w", encoding="utf-8", newline="") as out:
        writer = csv.DictWriter(out, fieldnames=names, lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)


def ts(s):
    return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()


def round4(x):
    return round(x, 4)


def cpu(a, b):
    busy = int(b["machine_ticks"]) - int(a["machine_ticks"])
    return round4(100 * (1 - (int(b["idle_ticks"]) - int(a["idle_ticks"])) / busy)) if busy else ""


def planned():
    matrix = obj(ROOT / "matrix.json")
    for cohort, jobs in matrix.items():
        if cohort in ("order_fields", "notes"):
            continue
        period = len({row[1] for row in jobs})
        for i, row in enumerate(jobs):
            label, edition, blocks, n, reopens, seconds, seed, *extra = row
            yield dict(label=label, cohort=cohort, wave=i // period + 1, slot=i % period + 1,
                       edition=edition, blocks=blocks, rounds=n, reopens=reopens,
                       seconds=seconds, seed=seed, firewall=extra[0] if extra else "nftables")


def phases(folder, starts, samples):
    # The engine can also be started by docker ps while the daemon stays loaded.
    logs = "\n".join(p.read_text(encoding="utf-8", errors="replace")
                     for p in sorted(folder.glob("wispd*.log")))
    require("transport=hvsocket" in logs, folder.name, "no hvsocket")
    events = [(ts(m[0]), dict(zip(TIMING, map(int, m[1:]), strict=True))) for m in RUN.findall(logs)]
    require(len(events) == len(starts) + len(samples), folder.name, "startup events",
            len(events), len(starts), len(samples))
    events.sort(key=lambda t: t[0])
    sections = []
    for row in starts:
        begin = ts(row["utc"])
        sections.append((begin, begin + float(row["ready_ps_ms"]) / 1000, row))
    for lazy in samples:
        end = ts(lazy["utc"])
        val = dict(phase="lazy-" + lazy["round"], utc=lazy["utc"], vm_present=str(lazy["work"] == "lazy-warm"),
                   module="False", start_ms="", ready_ps_ms=lazy["ms"])
        sections.append((end - float(lazy["ms"]) / 1000, end, val))
    for (begin, end, s), (at, timings) in zip(sorted(sections, key=lambda a: a[0]), events, strict=True):
        require(begin - 0.1 <= at <= end + 0.2, folder.name, s["phase"], "start/log mismatch", at - begin, at - end)
        yield {**s, **timings}


def memory(folder, expected, runtime, emit):
    windows = read(folder / "windows.csv")
    samples = read(folder / "resource-samples.csv")
    require([w["case"] for w in windows] == list(MEM_CASES), "memory cases")
    require(sum(s["case"] == "settle" for s in samples) == (11 if expected > 1 else 0), "settle")
    for w in windows:
        case = w["case"]
        group = [s for s in samples if s["case"] == case]
        require(len(group) == int(w["samples"]) == expected + 1, "memory sample count", case)
        require(int(w["shims"]) == int(w["count"]) == MEM_CASES[case] and w["runtime"] == runtime, "shims", case)
        require(int(w["oom_kill"]) == 0 and float(w["elapsed_s"]) >= expected * 0.85, "memory window", case)
        require([int(s["second"]) for s in group] == list(range(expected + 1)), "gap", case)
        for key in ["total_mib", "anon_mib", "file_mib", "daemon_mib", "client_mib"]:
            if key == "client_mib" and not w[key] and all(not s[key] for s in group):
                continue
            require(abs(float(w[key]) - median(float(s[key]) for s in group)) < 0.00001, "window", case, key)
        emit("windows", w)
    for s in samples:
        require(s["case"] in (*MEM_CASES, "settle") and not int(s["oom_kill"]), "memory sample")
        emit("memory-samples", s)


def check_samples(folder, edition, block, n):
    path = folder / "samples.csv"
    if not path.exists():
        require(block in ("resources", "probe"), folder, "missing samples")
        return []
    rows = read(path)
    for row in rows:
        x = float(row["ms"])
        require(math.isfinite(x) and x > 0 and not row["error"] and int(row["round"]) <= n, block, row)
        require(row["series"] == ("api" if block == "api" else "fast" if edition == "resident" else "docker"), block, row)
        if row["units_s"]:
            require(0 < float(row["units_s"]) < math.inf, block, row)
        ts(row["utc"])
    def counts(k):
        return Counter(s["work"] for s in rows if int(s["round"]) == k)
    for k in range(0, n + 1):
        actual = counts(k)
        if block == "boot":
            require(actual["engine-stop"] == 1 and actual["lazy-warm"] + actual["lazy-cold"] == 1
                    and sum(actual.values()) == 2, "engine wake", k, actual)
            continue
        expected = Counter(worklist(edition, block).keys())
        if k == 0:
            require(not (expected - actual), "missing warmup", block, expected - actual)
        else:
            require(expected == actual, "mismatched round", block, k, expected - actual, actual - expected)
    return rows


def process(plan, base, versions, tables):
    label = plan["label"]
    folder = base / label
    facts, setup, after = [obj(folder / (k + ".json")) for k in ("verified", "setup", "after")]
    for field in ("label", "edition", "blocks", "rounds", "seed", "seconds", "firewall", "reopens"):
        require(facts[field] == plan[field], label, field, facts[field], plan[field])
    edition = plan["edition"]
    ver = versions[edition if edition in ("stock", "shim") else "fast"]
    runtime = edition if plan["cohort"] == "runtimes" else ver["runtime"]
    require(facts["verified"] and setup["cap"] == 2 ** 31 and setup["runtime"] == runtime
            and setup["block"] == facts["blocks"] and setup["firewall"] == plan["firewall"]
            and setup["bundle"] == ver["files"]["wisp-distro.tar.gz"], "release", label)
    release = (folder / "guest.txt").read_text(encoding="utf-8-sig").splitlines()
    for evidence in ("WISP_DISTRO_VERSION=" + ver["distro"], "MOBY_VERSION=29.10.2",
                     "BUILD_COMMIT=" + (ver["commit"] if ver["commit"].endswith("-dirty") else ver["commit"][:12]),
                     "data=ordered", "barrier"):
        require(evidence in release, label, evidence)
    require("oom_kill 0" in after["memory_events"] and "oom 0" in after["memory_events"], "oom", label)
    require(re.fullmatch(r"[a-f0-9]{64}", setup["shim"]), "shim", label)
    meta = {k: plan[k] for k in ["cohort", "wave", "slot", "edition", "label"]}
    def emit(table, row, block=None):
        tables[table].append({**meta, **({"block": block} if block else {}), **row})
    host = read(folder / "machine.csv")
    compiler = sum(int(s["compiler_count"]) > 0 for s in host)
    require(len(host) == facts["host_samples"] and compiler == facts["compiler_samples"], "host counters")
    times = [ts(m["utc"]) for m in host]
    for j, m in enumerate(host):
        require(all(p in ("rustc.exe", "cargo.exe", "link.exe", "cl.exe") for p in m["compilers"].split()), "host")
        if j:
            require(times[j] >= times[j - 1], "host clock")
        emit("host", {**m, "load_pct": cpu(host[j - 1], m) if j else ""})
    starts = read(folder / "startup.csv")
    stops = read(folder / "shutdown.csv")
    require(len(starts) == len(stops) and [s["phase"] for s in starts][:2] == ["new", "reuse"], "startup", label)
    require([s["phase"] for s in starts if s["phase"].startswith("warm-")] ==
            [f"warm-{j+1}" for j in range(plan["reopens"])], "warm startup", label)
    for start, stop in zip(starts, stops, strict=True):
        require(ts(start["utc"]) < ts(stop["utc"]), label, "stop order")
        emit("shutdown", {"phase": start["phase"], **stop})
    lazy = []
    count = warm = 0
    for block in plan["blocks"].split(","):
        location = folder / block
        rows = check_samples(location, edition, block, plan["rounds"])
        for sample in rows:
            if sample["work"] in ("lazy-warm", "lazy-cold"):
                lazy.append(sample)
            if int(sample["round"]) > 0:
                count += 1
            else:
                warm += 1
            emit("samples", sample, block)
        usage = read(location / "resources.csv")
        start, end = usage[0], usage[-1]
        require(start["stage"] == "entry" and end["stage"] == "exit", "block endpoints", label, block)
        begin_tm, end_tm = ts(start["utc"]), ts(end["utc"])
        overlaps = [m for j, m in enumerate(host) if begin_tm - 0.5 <= times[j] <= end_tm + 0.5]
        for s in usage:
            require(not int(s["oom_kill"]), "oom during", label, block)
            emit("stages", s, block)
        def delta(name):
            if block in ("boot", "cycle", "persistence"):
                return ""
            return round4(float(end[name]) - float(start[name]))
        emit("blocks", dict(start=start["utc"], end=end["utc"], duration_s=round4(end_tm - begin_tm),
             samples=len(overlaps), compiler_count=sum(int(t["compiler_count"]) > 0 for t in overlaps),
             host_pct=cpu(overlaps[0], overlaps[-1]) if len(overlaps) >= 2 else "",
             guest_cpu_us=delta("guest_cpu_us"), daemon_cpu_ms=delta("daemon_ms"), client_cpu_ms=delta("client_ms"),
             guest_mib=round4(int(end["guest_bytes"]) / MIB), peak_mib=round4(int(end["peak_guest_bytes"]) / MIB),
             daemon_ws_mib=round4(int(end["daemon_ws"]) / MIB),
             client_ws_mib=round4(int(end["client_ws"]) / MIB)), block)
        if block == "resources":
            memory(location, plan["seconds"], setup["runtime"], emit)
        if block == "persistence":
            saved = read(location / "persisted.csv")
            require(len(saved) == 1 and set(saved[0].values()) == {"1"}, "recovery checks", label)
        if block == "idle":
            idle = read(location / "reclaim.csv")
            require([int(s["delay_s"]) for s in idle] == list(range(plan["seconds"] + 1)), "idle samples", label)
            require(float(idle[-1]["actual_s"]) >= plan["seconds"] * 0.95 and all(s["oom_kill"] == "0" for s in idle),
                    "idle durations", label)
        for name in ("devices", "space", "states", "compilers", "stopped", "reclaim", "persisted"):
            if (location / (name + ".csv")).exists():
                for row in read(location / (name + ".csv")):
                    if name == "states":
                        row["link_count"] = len(row.pop("links").split())
                    emit(name, row, block)
    for row in phases(folder, starts, lazy):
        emit("startup", row)
    require(count == facts["measurements"], "measurement count", label, count)
    emit("profiles", {**plan, "runtime": setup["runtime"], "supervisor_sha256": setup["shim"],
          "bundle_sha256": setup["bundle"], "commit": ver["commit"], "distro": ver["distro"],
          "start": host[0]["utc"], "end": host[-1]["utc"], "seconds_used": round4(times[-1] - times[0]),
          "initial_bytes": setup["disk_bytes"], "final_bytes": after["bytes"],
          "growth_mib": (after["bytes"] - setup["disk_bytes"]) / MIB,
          **{k: setup[k] for k in ("profile_import_ms", "profile_setup_ms", "image_import_ms", "first_run_ms")},
          "warmup": warm, "n": count, "daemon_starts": len(starts), "host_samples": len(host),
          "compiler_samples": compiler, "host_pct": cpu(host[0], host[-1]), "min_available_mib": facts["min_free_mib"],
          "min_commit_mib": min(float(s["available_commit_mib"]) for s in host),
          "oom_kill": 0, "verified": True})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--results", type=Path, default=ROOT / "results")
    parser.add_argument("--out", type=Path, default=ROOT / "review")
    parser.add_argument("--partial", action="store_true", help="skip unfinished jobs for monitoring")
    args = parser.parse_args()
    plans = list(planned())
    versions = obj(ROOT / "versions.json")
    tables = defaultdict(list)
    require(len(plans) == len({p["label"] for p in plans}), "duplicate label")
    for plan in plans:
        if args.partial and not (args.results / plan["label"] / "verified.json").exists():
            continue
        process(plan, args.results, versions, tables)
    totals = tables["profiles"]
    require(totals, "no complete runs yet")
    require(not any(p["label"].startswith("pilot") for p in totals), "pilot in results")
    if not args.partial:
        for edition in {p["edition"] for p in totals}:
            require(len({p["supervisor_sha256"] for p in totals if p["edition"] == edition}) == 1, "supervisor", edition)
    print(f"{len(totals)}/{len(plans)} profiles, {sum(t['n'] for t in totals)} measured rows,"
          f" {sum(t['warmup'] for t in totals)} warmups,"
          f" {sum(t['compiler_samples'] for t in totals)} host samples with compiler")
    data = args.out / "data"
    data.mkdir(exist_ok=True, parents=True)
    for name, rows in tables.items():
        dump(data / (name + ".csv"), rows)


if __name__ == "__main__":
    main()
