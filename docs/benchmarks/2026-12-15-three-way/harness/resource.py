"""Measure an already-running isolated Wisp benchmark engine on Windows x64.

python -B resource.py HOME OUT RUNTIME DAEMONPID CLIENTPID DOCKER SECONDS

Alpine must already be present. The caller owns the engine and its lifecycle.
Only the containers with this run's random label belong to this script.
windows.csv reports median memory, endpoint CPU rates and post-window shim
totals. The peak and OOM counters cover the whole cgroup lifetime. CPU rates
are per core except host_pct, which uses all logical CPUs. Missing client
values mean this setup had no resident client. Runtime and case identify
each window. The optional settle series appears only in resource-samples.csv.
"""
from __future__ import annotations

import contextlib
import csv
import ctypes as C
from ctypes import wintypes as W
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import queue
import re
import secrets
from statistics import median
import subprocess as sub
import sys
import threading
import time

MIB = 1024**2
K = C.WinDLL("kernel32", use_last_error=True)
K.OpenProcess.restype = W.HANDLE
K.CreateToolhelp32Snapshot.restype = W.HANDLE


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def timestamp():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds")


class ProcessEntry(C.Structure):
    _fields_ = [
        ("size", W.DWORD), ("usage", W.DWORD), ("pid", W.DWORD),
        ("heap", C.c_size_t), ("module", W.DWORD), ("threads", W.DWORD),
        ("parent", W.DWORD), ("priority", W.LONG), ("flags", W.DWORD),
        ("name", W.WCHAR * 260),
    ]


def compilers():
    # Keep only a count. No paths, process IDs or image names enter the CSVs.
    snapshot = W.HANDLE(K.CreateToolhelp32Snapshot(2, 0))
    check(snapshot.value != W.HANDLE(-1).value, "Cannot sample compiler activity")
    try:
        proc = ProcessEntry()
        proc.size = C.sizeof(proc)
        check(K.Process32FirstW(snapshot, C.byref(proc)), "Process snapshot failed")
        total = 0
        while True:
            total += proc.name.lower() in {"cargo.exe", "rustc.exe", "link.exe", "cl.exe"}
            if not K.Process32NextW(snapshot, C.byref(proc)):
                return total
    finally:
        K.CloseHandle(snapshot)


class Memory(C.Structure):
    # PROCESS_MEMORY_COUNTERS_EX2 on 64-bit Windows.
    _fields_ = [("cb", W.DWORD), ("faults", W.DWORD)] + [
        (name, C.c_size_t) for name in (
            "peak_working_set", "working_set", "peak_paged", "paged",
            "peak_nonpaged", "nonpaged", "pagefile", "peak_pagefile",
            "private_commit", "private_working_set", "shared_commit",
        )
    ]


@contextlib.contextmanager
def process(pid, expected):
    check(0 < pid < 2**32, "Invalid process ID")
    # SYNCHRONIZE, PROCESS_QUERY_LIMITED_INFORMATION and PROCESS_VM_READ.
    handle = W.HANDLE(K.OpenProcess(0x101010, 0, pid))
    check(handle, f"Could not open {expected}")
    try:
        path = C.create_unicode_buffer(32768)
        size = W.DWORD(len(path))
        check(K.QueryFullProcessImageNameW(handle, 0, path, C.byref(size)),
              f"Cannot verify {expected}")
        check(Path(path.value).name.lower() == expected, "Unexpected process image")
        yield handle
    finally:
        K.CloseHandle(handle)


def process_usage(handle, name):
    if handle is None:
        return {name + suffix: "" for suffix in ("_mib", "_ws_mib", "_s")}
    check(K.WaitForSingleObject(handle, 0) == 258, f"{name} exited during measurement")
    mem = Memory()
    mem.cb = C.sizeof(mem)
    check(K.K32GetProcessMemoryInfo(handle, C.byref(mem), mem.cb), "Cannot read working set")
    times = (C.c_ulonglong * 4)()
    check(K.GetProcessTimes(handle, *(C.byref(times, 8*i) for i in range(4))),
          "Cannot read process CPU")
    check(0 < mem.private_working_set <= mem.working_set, "Private working set unavailable")
    return {
        name + "_mib": mem.private_working_set / MIB,
        name + "_ws_mib": mem.working_set / MIB,
        name + "_s": (times[2] + times[3]) / 1e7,
    }


def host_times():
    idle, kernel, user = (C.c_ulonglong() for _ in range(3))
    check(K.GetSystemTimes(C.byref(idle), C.byref(kernel), C.byref(user)),
          "Cannot read system CPU")
    return {"host_idle_s": idle.value / 1e7, "host_all_s": (kernel.value + user.value) / 1e7}


class Fixture:
    def __init__(self, home, runtime, docker):
        self.home = Path(home)
        self.docker = Path(docker)
        self.runtime = runtime
        check(runtime in ("runc", "wisp", "wisp-crun"), "Unexpected runtime")
        check(self.docker.is_absolute() and self.docker.is_file()
              and self.docker.name.lower() == "docker.exe", "Expected an absolute Docker CLI path")
        self.guest = self.identity()
        self.endpoint = "npipe:////./pipe/" + self.guest + "-docker"
        self.env = {k: v for k, v in os.environ.items() if not k.upper().startswith(
            ("DOCKER_", "WISP_", "COMPOSE_", "BUILDX_", "BUILDKIT_"))}
        self.env["WSL_UTF8"] = "1"
        self.label = "org.wisp.bench.resources=" + secrets.token_hex(16)

    def identity(self):
        home = self.home
        temp = Path(os.environ["TEMP"]).resolve(strict=True)
        check(home.is_absolute() and home.name == "home"
              and re.fullmatch("wisp-test-bench-[0-9a-f]{32}", home.parent.name)
              and home.parent.parent == temp and home.resolve(strict=True) == home,
              "Expected an isolated benchmark home")
        marker = home / "fast-profile.json"
        config = home / "docker"
        check(marker.resolve(strict=True) == marker and config.resolve(strict=True) == config
              and config.is_dir(), "Private configuration path changed")
        profile = json.loads(marker.read_text(encoding="utf-8-sig"))
        check(Path(profile["root"]) == home and isinstance(profile["id"], str)
              and re.fullmatch("[0-9a-f]{32}", profile["id"]), "Profile identity mismatch")
        return "wisp-test-fast-" + profile["id"]

    def dock(self, *args):
        check(self.identity() == self.guest, "Benchmark identity changed")
        result = sub.run(
            [self.docker, "--host", self.endpoint, "--config", self.home / "docker", *args],
            env=self.env, stdin=sub.DEVNULL, capture_output=True, timeout=90,
            creationflags=sub.CREATE_NO_WINDOW,
        )
        check(result.returncode == 0, f"Docker {args[0]} failed with status {result.returncode}")
        return result.stdout.decode("utf-8").strip()

    def empty(self):
        check(not self.dock("ps", "--all", "--quiet"), "Expected zero containers")

    def verify_engine(self):
        version = self.dock("info", "--format", "{{.DefaultRuntime}} {{.Driver}}")
        check(version == self.runtime + " overlay2", "Unexpected runtime or storage driver")
        self.empty()

    def start(self, case):
        args = ["run", "--pull=never", "-d", "--label", self.label, "--network", "none",
                "--init", "--memory", "160m"]
        cmd = ["sleep", "1800"]
        if case == "cpu50":
            args.extend(["--cpus", "0.5"])
            cmd = ["sh", "-ec", "exec sha256sum /dev/zero"]
        elif case == "memory64":
            args.extend(["--shm-size", "96m"])
            cmd = ["sh", "-ec", "dd if=/dev/zero of=/dev/shm/page bs=1M count=64 2>/dev/null && exec sleep 1800"]
        ident = self.dock(*args, "alpine:latest", *cmd)
        check(re.fullmatch("[0-9a-f]{64}", ident), "Missing container ID")
        return ident

    def verify_containers(self, ids):
        check(len(ids) == len(set(ids)) and set(self.dock("ps", "-aq", "--no-trunc").splitlines()) == set(ids),
              "Unexpected containers in the resource fixture")
        if ids:
            fmt = "{{.State.Running}} {{.HostConfig.Runtime}} {{.HostConfig.NetworkMode}}"
            states = self.dock("inspect", "--format", fmt, *ids)
            check(states.splitlines() == [f"true {self.runtime} none"] * len(ids),
                  "Unexpected container state or runtime")

    def release(self):
        # A failed run can leave a created container even if the CLI never returned its ID.
        ids = self.dock("ps", "-aq", "--no-trunc", "--filter", "label=" + self.label).splitlines()
        if ids:
            check(all(re.fullmatch("[0-9a-f]{64}", i) for i in ids), "Invalid owned ID")
            self.dock("rm", "-f", *ids)
        self.empty()


# One read-only observer stays outside the engine cgroup for the complete run.
# smaps_rollup is collected after each window so its cost is outside CPU deltas.
OBSERVER = r"""
set -eu
cd /sys/fs/cgroup/wisp
test -d containers && test -d engine
pid=$(pidof dockerd)
test -n "$pid"
test "$(readlink /proc/$pid/ns/net)" != "$(readlink /proc/self/ns/net)"
while read -r action; do
  case "$action" in
    sample)
      read up rest < /proc/uptime
      read total < memory.current
      read cont < containers/memory.current
      read eng < engine/memory.current
      read peak < memory.peak
      read key cpu < cpu.stat
      test "$key" = usage_usec
      read key ccpu < containers/cpu.stat
      test "$key" = usage_usec
      read key ecpu < engine/cpu.stat
      test "$key" = usage_usec
      anon=-1; file=-1; mapped=-1; shmem=-1; kernel=-1; oom=-1
      while read -r key value; do
        case "$key" in
          anon) anon=$value;;
          file) file=$value;;
          file_mapped) mapped=$value;;
          shmem) shmem=$value;;
          kernel) kernel=$value;;
        esac
      done < memory.stat
      while read -r key value; do
        case "$key" in oom_kill) oom=$value;; esac
      done < memory.events
      echo "$up $total $cont $eng $peak $cpu $ccpu $ecpu $anon $file $mapped $shmem $kernel $oom"
      ;;
    shims)
      n=0; pss=0; private=0; rss=0; threads=0; agent=0
      while read -r pid; do
        p=/proc/$pid
        exe=$(readlink "$p/exe" || :)
        case "$exe" in
          */containerd-shim-runc-v2|*/containerd-shim-wisp-v2|*/containerd-shim-wisp-crun-v2)
            n=$((n+1))
            for t in "$p"/task/*; do threads=$((threads+1)); done
            while read -r key value rest; do
              case "$key" in
                Pss:) pss=$((pss+value));;
                Private_Clean:|Private_Dirty:) private=$((private+value));;
                Rss:) rss=$((rss+value));;
              esac
            done < "$p/smaps_rollup"
            ;;
          */wisp-agent|*/wisp-agent.real)
            while read -r key value rest; do
              case "$key" in VmRSS:) agent=$((agent+value));; esac
            done < "$p/status"
            ;;
        esac
      done < engine/cgroup.procs
      echo "$n $pss $private $rss $threads $agent"
      ;;
    *) exit 2;;
  esac
done
"""


def pipe_reader(pipe, messages):
    try:
        for line in pipe:
            messages.put(line)
    finally:
        messages.put(b"")


class Observer:
    def __init__(self, fixture, daemon, client):
        self.fixture = fixture
        self.daemon = daemon
        self.client = client

    def __enter__(self):
        check(self.fixture.identity() == self.fixture.guest, "Probe guest mismatch")
        self.proc = sub.Popen(
            ["wsl.exe", "--distribution", self.fixture.guest, "--user", "root",
             "--exec", "/bin/sh", "-ec", OBSERVER],
            stdin=sub.PIPE, stdout=sub.PIPE, stderr=sub.DEVNULL,
            creationflags=sub.CREATE_NO_WINDOW, env=self.fixture.env,
        )
        self.messages = queue.Queue()
        self.thread = threading.Thread(target=pipe_reader, args=(self.proc.stdout, self.messages),
                                       daemon=True)
        self.thread.start()
        return self

    def __exit__(self, kind, value, trace):
        # EOF only closes the observer shell. The caller owns WSL and engine shutdown.
        with contextlib.suppress(BrokenPipeError):
            self.proc.stdin.close()
        status = self.proc.wait(timeout=20)
        self.thread.join(timeout=2)
        self.proc.stdout.close()
        check(kind or status == 0, "Guest observer did not close cleanly")

    def read(self, request):
        self.proc.stdin.write(request + b"\n")
        self.proc.stdin.flush()
        try:
            line = self.messages.get(timeout=20)
        except queue.Empty:
            raise RuntimeError("No response from the resource observer") from None
        check(line, "Missing guest resource sample or failed isolation check")
        return line.split()

    def sample(self):
        parts = self.read(b"sample")
        up = float(parts[0])
        memory = [int(x) for x in parts[1:]]
        total, cont, eng, peak, cpu, ccpu, ecpu, anon, file, mapped, shmem, kernel, oom = memory
        check(min(memory) >= 0 and total and eng and peak, "Invalid guest counters")
        return dict(
            uptime=up, total_mib=total/MIB, containers_mib=cont/MIB, engine_mib=eng/MIB,
            peak_mib=peak/MIB, cpu_s=cpu/1e6, container_s=ccpu/1e6, engine_s=ecpu/1e6,
            anon_mib=anon/MIB, file_mib=file/MIB, file_mapped_mib=mapped/MIB,
            shmem_mib=shmem/MIB, kernel_mib=kernel/MIB, oom_kill=oom,
            **process_usage(self.daemon, "daemon"), **process_usage(self.client, "client"),
            **host_times(),
        )

    def shim_stats(self, count):
        n, pss, private, rss, threads, agent = map(int, self.read(b"shims"))
        check(n == count and (not n or (pss and rss and threads >= n)), "Shim count or PSS mismatch")
        return dict(
            shims=n, pss_mib=pss/1024, private_mib=private/1024, rss_mib=rss/1024,
            threads=threads, agent_rss_mib=agent/1024 if agent else "",
            pss_per_shim_mib=pss/1024/n if n else "",
        )


class Writer:
    def __init__(self, stream):
        self.stream = stream
        self.writer = None

    def write(self, row):
        if self.writer is None:
            self.writer = csv.DictWriter(self.stream, fieldnames=list(row), lineterminator="\n")
            self.writer.writeheader()
        self.writer.writerow(row)


def window(meter, samples, case, count, seconds, settle_s):
    builds = compilers()
    records = []
    begin = time.perf_counter()
    for i in range(seconds + 1):
        time.sleep(max(0, begin+i-time.perf_counter()))
        row = meter.sample()
        row.update(utc=timestamp(), elapsed=time.perf_counter()-begin)
        records.append(row)
        samples.write(dict(runtime=meter.fixture.runtime, case=case, count=count, second=i, **row))
    samples.stream.flush()

    first, last = records[0], records[-1]
    wall = last["elapsed"] - first["elapsed"]
    guest = last["uptime"] - first["uptime"]
    check(min(wall, guest) >= seconds*0.85, "Insufficient time in sampling window")
    check(last["oom_kill"] == 0, "OOM kill recorded")
    if case == "settle":
        return time.perf_counter() - begin

    result = dict(
        runtime=meter.fixture.runtime, case=case, count=count, seconds=seconds,
        samples=len(records), utc=first["utc"], settle_s=round(settle_s, 4),
        elapsed_s=round(wall, 6), guest_elapsed_s=round(guest, 6),
        max_gap_s=round(max(b["elapsed"]-a["elapsed"] for a, b in zip(records, records[1:])), 6),
        builds=max(builds, compilers()), oom_kill=last["oom_kill"],
    )
    for key in first:
        if key.endswith("_mib"):
            values = [r[key] for r in records]
            aggregate = max if key == "peak_mib" else median
            result[key] = round(aggregate(values), 6) if values[0] != "" else ""
    for key in ("cpu", "container", "engine", "daemon", "client"):
        field = key + "_s"
        duration = wall if key in ("daemon", "client") else guest
        result[key + "_pct"] = (
            round(100*(last[field]-first[field])/duration, 5) if first[field] != "" else ""
        )
    host = last["host_all_s"]-first["host_all_s"]
    check(host > 0, "Host CPU counter did not advance")
    result["host_pct"] = round(100*(1-(last["host_idle_s"]-first["host_idle_s"])/host), 4)
    result.update(meter.shim_stats(count))
    if case == "memory64":
        check(result["shmem_mib"] >= 63, "Missing 64 MiB shared-memory allocation")
    if case == "cpu50":
        check(result["container_pct"] > 0, "No CPU consumption by capped container")
        if seconds >= 10:
            check(34 < result["container_pct"] < 65, "Unexpected half-core utilization")
    return result


def observe(fixture, meter, samples, summary, seconds):
    meter.sample()  # Start the reader outside all measured intervals.
    baseline = {}
    settle_s = 0
    if seconds > 1:
        settle_s = window(meter, samples, "settle", 0, 10, 0)
    ids = []
    for case, count in (("empty", 0), ("sleep1", 1), ("sleep5", 5), ("sleep20", 20),
                        ("memory64", 1), ("cpu50", 1)):
        if case in ("memory64", "cpu50"):
            fixture.release()
            ids.clear()
        if count:
            while len(ids) < count:
                ids.append(fixture.start(case))
            fixture.verify_containers(ids)
            begin = time.perf_counter()
            time.sleep(2 if seconds > 1 else 1)
            settle_s = time.perf_counter() - begin
        result = window(meter, samples, case, count, seconds, settle_s)
        fixture.verify_containers(ids)
        if case == "empty":
            baseline = result.copy()
        result["growth_mib"] = round(result["total_mib"] - baseline["total_mib"], 6)
        result["growth_anon_mib"] = round(result["anon_mib"] - baseline["anon_mib"], 6)
        summary.write(result)
        summary.stream.flush()
        print(case, "cgroup MiB", round(result["total_mib"], 2), "CPU %", result["cpu_pct"],
              "shim PSS MiB", round(result["pss_mib"], 3), flush=True)


def main(args):
    check(len(args) == 7, "Expected HOME OUT RUNTIME DAEMONPID CLIENTPID DOCKER SECONDS")
    home, output, runtime, daemon_id, client_id, docker, seconds = args
    check(C.sizeof(C.c_void_p) == 8 and C.sizeof(Memory) == 96, "Use 64-bit Windows Python")
    seconds, daemon_id, client_id = map(int, (seconds, daemon_id, client_id))
    check(seconds > 0, "Expected a positive window duration")
    fixture = Fixture(home, runtime, docker)
    out = Path(output)
    out.mkdir(parents=True, exist_ok=True)
    with contextlib.ExitStack() as stack:
        daemon = stack.enter_context(process(daemon_id, "wispd.exe"))
        client = stack.enter_context(process(client_id, "wisp.exe")) if client_id else None
        fixture.verify_engine()

        def csv_file(name):
            return Writer(stack.enter_context((out / name).open("x", encoding="utf-8", newline="")))

        summary = csv_file("windows.csv")
        samples = csv_file("resource-samples.csv")
        meter = stack.enter_context(Observer(fixture, daemon, client))
        try:
            observe(fixture, meter, samples, summary, seconds)
        finally:
            fixture.release()


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except Exception as exc:
        # Keep private arguments, paths and source excerpts out of the report logs.
        message = str(exc) if isinstance(exc, RuntimeError) else type(exc).__name__
        print("Resource measurement failed", message, file=sys.stderr)
        sys.exit(1)
