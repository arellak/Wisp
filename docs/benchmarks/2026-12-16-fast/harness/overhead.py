"""Recalculate the per-profile medians for boot, disk, host and guest usage."""
from collections import defaultdict
import argparse
import csv
from pathlib import Path
from statistics import median

if not __debug__:
    raise SystemExit("Run with assertions enabled")
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("report", type=Path, nargs="?", default=Path(__file__).resolve().parents[1])
folder = parser.parse_args().report / "data"

def read(name):
    with (folder / (name + ".csv")).open(encoding="utf-8-sig", newline="") as stream:
        return list(csv.DictReader(stream))

starts, stops = read("startup"), read("shutdown")
resources = read("resources")
totals = defaultdict(lambda: defaultdict(list))
for p in read("profiles"):
    def matches(r):
        return r["wave"] == p["wave"] and r["variant"] == p["variant"]

    def add(name, value):
        totals[name][p["variant"]].append(value)

    for phase, name in [
        ("new", "New profile through first list, ms"),
        ("reuse", "First restart through list, ms"),
        ("warm-1", "Second restart through list, ms"),
        ("recover", "Restart with saved data through list, ms"),
    ]:
        boot, = (r for r in starts if matches(r) and r["phase"] == phase)
        add(name, float(boot["ready_ps_ms"]))
    add("Stop through guest unload, ms", median(float(r["through_unload_ms"]) for r in stops if matches(r)))
    add("Final VHDX file, MiB", int(p["vhd_final"])/2**20)
    add("Image import with a fresh Docker CLI, ms", float(p["image_import_ms"]))
    add("First run with a fresh Docker CLI, ms", float(p["first_run_ms"]))

    # These boundaries enclose the Docker workload in one daemon session,
    # before the forced restart for the persistence checks.
    logs = [x for x in resources if matches(x)]
    start, = (x for x in logs if x["block"] == "core" and x["stage"] == "entry")
    end, = (x for x in logs if x["block"] == "ioarchive" and x["stage"] == "exit")
    assert start["utc"] < end["utc"]
    for field, name, divisor in [
        ("guest_cpu_us","Guest cgroup CPU, s",1e6),
        ("daemon_ms","Windows daemon CPU, s",1e3),
        ("client_ms","Resident client CPU, s",1e3),
    ]:
        delta = float(end[field]) - float(start[field])
        assert delta >= 0
        add(name, delta / divisor)
    for field,name in [
        ("peak_guest_bytes","Guest cgroup peak, MiB"),
        ("daemon_peak_ws","Windows daemon peak working set, MiB"),
        ("client_peak_ws","Resident client peak working set, MiB"),
    ]:
        add(name, int(end[field]) / 2**20)
    add("Machine CPU busy, %", float(p["host_busy_pct"]))
    add("Machine CPU across all processes, s", float(p["host_busy_cpu_s"]))

print("\n| Resource or phase | Previous | Current |")
print("| --- | ---: | ---: |")
for name, series in totals.items():
    old, new = series["before"], series["after"]
    assert len(old) == len(new) == 4
    print(f"| {name} | {median(old):,.2f} | {median(new):,.2f} |")

print("\n| Transfer | Unit | Previous median | Current median |")
print("| --- | --- | ---: | ---: |")
samples = read("samples")
expected = {"stdout_16MiB", "stdin_16MiB", "stdout_200MB", "volume_write", "volume_read",
            "bind_write", "bind_read"}
assert {r["key"] for r in samples if r["key"].startswith("transfer/") and r["units_s"]} == {
    "transfer/" + name for name in expected}
for case in read("cases"):
    key = case["key"]
    if not key.startswith("transfer/"):
        continue
    rate = [s for s in samples if s["key"] == key and s["units_s"]]
    if not rate:
        continue
    size = 200 if key.endswith("200MB") else 16 if key.endswith("16MiB") else 32
    unit = "MB/s" if size == 200 else "MiB/s"
    assert all(abs(float(s["units_s"])*float(s["ms"])/1000-size) < 1e-6 for s in rate)
    before, after = [[float(s["units_s"]) for s in rate if s["variant"] == v] for v in ("before","after")]
    assert len(before) == len(after) == 24
    print(f"| {case['label']} | {unit} | {median(before):,.2f} | {median(after):,.2f} |")
