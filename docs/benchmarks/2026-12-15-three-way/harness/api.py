"""Benchmark an already running, empty Wisp test profile through Docker's HTTP API.

Usage: python -B api.py HOME OUT N RUNTIME
The caller owns engine startup and shutdown. Round zero is a full warmup.
"""

import argparse
import csv
import ctypes
import errno
import http.client
import io
import json
import os
import re
import stat
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path


IMAGE = "alpine:latest"
WIDTHS = (1, 2, 4, 8)
clock = time.perf_counter_ns


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def profile_pipe(home):
    # The outer harness makes both the temporary directory and the profile ID.
    # Their two independently generated tokens need not match.
    temp_dirs = {Path(os.environ[name]).resolve(strict=True)
                 for name in ("TMP", "TEMP") if os.environ.get(name)}
    require(home.is_absolute() and home.name == "home"
            and re.fullmatch(r"wisp-test-bench-[0-9a-f]{32}", home.parent.name)
            and home.parent.parent.resolve(strict=True) in temp_dirs,
            "Expected the harness's temporary benchmark home")
    marker = home / "fast-profile.json"
    for path in (home.parent, home, marker):
        require(not path.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT,
                "Unexpected reparse point in benchmark profile")
    require(marker.is_file(), "Missing profile marker")
    profile = json.loads(marker.read_text(encoding="utf-8-sig"))
    require(profile["root"] == str(home) and re.fullmatch("[0-9a-f]{32}", profile["id"]),
            "Wrong benchmark profile identity")
    return r"\\.\pipe\wisp-test-fast-" + profile["id"] + "-docker"


def open_pipe(path):
    # Windows CRT may report EINVAL when all pipe instances are busy.
    # Only retry the open. Never replay a request with an unknown outcome.
    deadline = time.monotonic() + 5
    while True:
        try:
            return open(path, "r+b", buffering=0)
        except OSError as error:
            if time.monotonic() >= deadline or (
                error.errno != errno.EINVAL and getattr(error, "winerror", None) != 231
            ):
                raise
            kernel = ctypes.WinDLL("kernel32", use_last_error=True)
            if not kernel.WaitNamedPipeW(ctypes.c_wchar_p(path), ctypes.c_ulong(100)):
                code = ctypes.get_last_error()
                if code not in (121, 231):  # Timeout or still busy
                    raise ctypes.WinError(code)


class PipeReader:
    def __init__(self, pipe):
        self.pipe = pipe

    def makefile(self, mode):
        require(mode == "rb", "Unexpected HTTP reader mode")
        return io.BufferedReader(self.pipe)


def object_id(reply):
    value = reply["Id"]
    require(re.fullmatch("[0-9a-f]{64}", value), "Expected a full Docker object ID")
    return value


class Engine:
    def __init__(self, home, runtime):
        self.pipe = profile_pipe(home)
        self.runtime = runtime
        self.prefix = ""
        self.owned = set()
        _, version = self.call("GET", "/version")
        require(version["Version"] == "29.10.2" and re.fullmatch(r"1\.\d+", version["ApiVersion"]),
                "Unexpected Docker version")
        self.prefix = "/v" + version["ApiVersion"]
        _, info = self.call("GET", "/info")
        require(info["DefaultRuntime"] == runtime and runtime in info["Runtimes"]
                and info["Driver"] == "overlay2", "Unexpected runtime or storage driver")
        self.empty()
        _, image = self.call("GET", f"/images/{IMAGE}/json")
        self.image = image["Id"]
        require(re.fullmatch("sha256:[0-9a-f]{64}", self.image), "Expected local Alpine")

    def call(self, method, uri, payload=None, status=200, raw=False):
        data = b"" if payload is None else json.dumps(payload, separators=(",", ":")).encode()
        message = (f"{method} {self.prefix}{uri} HTTP/1.1\r\nHost: docker\r\n"
                   f"Content-Type: application/json\r\nConnection: close\r\n"
                   f"Content-Length: {len(data)}\r\n\r\n").encode() + data
        start = clock()
        with open_pipe(self.pipe) as pipe:
            require(pipe.write(message) == len(message), "Short pipe write")
            with http.client.HTTPResponse(PipeReader(pipe), method=method) as response:
                response.begin()
                body = response.read()
        elapsed = (clock() - start) / 1e6
        if response.status != status:
            raise RuntimeError(f"{method} {uri}: expected HTTP {status}, got {response.status}, {body[:250]!r}")
        return elapsed, body if raw or not body else json.loads(body)

    def empty(self):
        _, items = self.call("GET", "/containers/json?all=1")
        require(items == [] and not self.owned, "Expected no running or stopped containers")

    def create(self, cmd, network="none"):
        elapsed, response = self.call("POST", "/containers/create", {
            "Image": IMAGE, "Cmd": cmd, "HostConfig": {"NetworkMode": network, "Init": True},
        }, status=201)
        cid = object_id(response)
        self.owned.add(cid)
        return elapsed, cid

    def remove(self, cid, force=False):
        require(cid in self.owned, "Refusing to remove an untracked container")
        path = f"/containers/{cid}" + ("?force=1" if force else "")
        elapsed, _ = self.call("DELETE", path, status=204)
        self.owned.remove(cid)
        return elapsed

    def start_holder(self):
        created, cid = self.create(["sleep", "1800"])
        started, _ = self.call("POST", f"/containers/{cid}/start", status=204)
        inspected, info = self.call("GET", f"/containers/{cid}/json")
        host = info["HostConfig"]
        require(info["Id"] == cid and info["Image"] == self.image and info["State"]["Running"]
                and host["Runtime"] == self.runtime and host["NetworkMode"] == "none"
                and host["Init"] is True, "Unexpected running holder")
        return cid, {"api-create": created, "api-start": started, "api-inspect": inspected}

    def stop_holder(self, cid):
        stopped, _ = self.call("POST", f"/containers/{cid}/stop?t=3", status=204)
        _, reply = self.call("POST", f"/containers/{cid}/wait?condition=not-running")
        require(reply["StatusCode"] in (0, 143) and not reply.get("Error"), "Unexpected holder exit")
        return {"api-stop": stopped, "api-remove": self.remove(cid)}

    def one_off(self, network):
        key = "api-run-" + network
        begin = clock()
        created, cid = self.create(["true"], network)
        path = f"/containers/{cid}"
        started, _ = self.call("POST", path + "/start", status=204)
        waited, reply = self.call("POST", path + "/wait?condition=not-running")
        require(reply["StatusCode"] == 0 and not reply.get("Error"), "One-off command failed")
        removed = self.remove(cid)
        elapsed = (clock() - begin) / 1e6
        self.empty()
        return {key: elapsed, key + "-create": created, key + "-start": started,
                key + "-wait": waited, key + "-remove": removed}

    def exec_job(self, cid, token):
        begin = clock()
        created, job = self.call("POST", f"/containers/{cid}/exec", {
            "AttachStdin": False, "AttachStdout": True, "AttachStderr": True,
            "Tty": False, "Cmd": ["echo", token],
        }, status=201)
        job_id = object_id(job)
        path = f"/exec/{job_id}"
        attached, output = self.call("POST", path + "/start", {"Detach": False, "Tty": False}, raw=True)
        expected = (token + "\n").encode()
        frame = b"\x01\0\0\0" + len(expected).to_bytes(4, "big") + expected
        require(output == frame, "Expected exactly one matching Docker stdout frame")
        # Docker can close the streams before publishing the exit code. Use
        # the resident client's backoff and charge all polls to the timer.
        check_start = clock()
        delay = 0.001
        while True:
            _, info = self.call("GET", path + "/json")
            require(info["ID"] == job_id and info["ContainerID"] == cid
                    and isinstance(info["Running"], bool), "Incorrect exec identity or state")
            if not info["Running"] and info["ExitCode"] is not None:
                require(info["ExitCode"] == 0, "Unexpected exec exit code")
                break
            require(clock() - check_start < 2_000_000_000, "No final exec status after EOF")
            time.sleep(delay)
            delay = min(delay * 2, 0.064)
        end = clock()
        return end, {"api-exec-create": created, "api-exec-attach": attached,
                     "api-exec-inspect": (end - check_start) / 1e6, "api-exec": (end - begin) / 1e6}

    def lifecycle(self, index):
        listed, result = self.call("GET", "/containers/json")
        require(result == [], "Expected an empty container list")
        cid, durations = self.start_holder()
        durations["api-ps"] = listed
        durations.update(self.exec_job(cid, "OK")[1])
        durations.update(self.stop_holder(cid))
        self.empty()
        for network in (("none", "bridge") if index % 2 else ("bridge", "none")):
            durations.update(self.one_off(network))
        return durations


def burst(engine, pool, holders, width, layout):
    # Exclude creation of the worker pool and holder containers. Include
    # scheduling after release, pipe contention, output and exit inspection.
    released = []
    barrier = threading.Barrier(width + 1, action=lambda: released.append(clock()), timeout=15)

    def worker(slot):
        cid = holders[slot] if layout == "separate" else holders[0]
        token = f"OK{slot}"
        barrier.wait()
        return engine.exec_job(cid, token)[0]

    futures = [pool.submit(worker, slot) for slot in range(width)]
    barrier.wait()
    last = max(future.result(timeout=45) for future in futures)
    return (last - released[0]) / 1e6


def measure(engine, stream, rounds):
    writer = csv.writer(stream, lineterminator="\n")
    writer.writerow(["series", "work", "round", "ms", "units_s", "error", "utc"])
    seen = set()

    def record(work, ms, jobs=0, error=""):
        require((work, index) not in seen, "Duplicate sample")
        seen.add((work, index))
        rate = f"{1000 * jobs / ms:.5f}" if jobs else ""
        writer.writerow(["api", work, index, f"{ms:.6f}", rate, error,
                         datetime.now(timezone.utc).isoformat(timespec="milliseconds")])
        stream.flush()

    index = 0
    active = "api-lifecycle"
    try:
        for index in range(rounds + 1):
            for work, elapsed in engine.lifecycle(index).items():
                record(work, elapsed)
        active = "api-setup"
        holders = [engine.start_holder()[0] for _ in range(max(WIDTHS))]
        with ThreadPoolExecutor(max_workers=max(WIDTHS)) as pool:
            for index in range(rounds + 1):
                widths = WIDTHS if index % 2 else reversed(WIDTHS)
                layouts = ("same", "separate") if index % 2 else ("separate", "same")
                offset = index % len(holders)
                rotated = holders[offset:] + holders[:offset]
                for width in widths:
                    for layout in layouts:
                        active = f"api-exec-{width}-{layout}"
                        record(active, burst(engine, pool, rotated, width, layout), width)
        active = "api-cleanup"
        for cid in holders:
            engine.stop_holder(cid)
        engine.empty()
    except Exception as exc:
        if (active, index) not in seen:
            record(active, 0, error=str(exc))
        raise
    finally:
        # Only IDs returned by our own successful create calls are eligible.
        for cid in tuple(engine.owned):
            engine.remove(cid, force=True)
    require(len(seen) == 28 * (rounds + 1), "Incomplete API series")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("rounds", type=int)
    parser.add_argument("runtime", choices=("runc", "wisp", "crun", "wisp-crun"))
    args = parser.parse_args()
    require(os.name == "nt" and args.rounds > 0, "Expected Windows and positive rounds")
    engine = Engine(args.home, args.runtime)
    args.out.mkdir(parents=True, exist_ok=True)
    with (args.out / "samples.csv").open("x", encoding="utf-8", newline="") as stream:
        measure(engine, stream, args.rounds)
    print(f"Verified {28 * args.rounds} direct API timings plus 28 warmups for {args.runtime}")


if __name__ == "__main__":
    main()
