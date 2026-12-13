"""GH-290: count dockerd's BuildKit session health messages per build, through the relay and without it.

Usage: python -I tests/integration/buildkit_health.py

Starts an isolated wisp-test-bkhealth-* engine with the fixture's engine class, builds a small
FROM scratch image RUNS times (default 3) from Windows through wispd's relay, then the same
number of times inside the distro against /var/run/docker.sock with a Linux buildx, and counts
the health entries in the wispd log after each series. Needs the installed Wisp's
docker-buildx.exe and the Linux buildx v0.39.1 in .cache/buildx-0.39.1-linux/docker-buildx
(SHA256 903090816da68f8bc1a2ff5346dd163a5adacfce4548d003c75df42cd47a9bf4). The distro is
unregistered on exit.
"""
import importlib.util, os, secrets, shutil, subprocess, sys, tempfile, time
from pathlib import Path

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("engine_fixture", ROOT / "tests" / "integration" / "engine_fixture.py")
fx = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fx)

BUILDX_WIN = Path(os.environ["LOCALAPPDATA"]) / "Wisp" / "bin" / "cli-plugins" / "docker-buildx.exe"
BUILDX_LINUX = ROOT / ".cache" / "buildx-0.39.1-linux" / "docker-buildx"
RUNS = int(os.environ.get("RUNS", "3"))
SETTLE = 20
MARKERS = ("healthcheck failed", "BuildKit session healthcheck")


def wslpath(path):
    drive, rest = str(path).split(":", 1)
    return f"/mnt/{drive.lower()}{rest.replace(chr(92), '/')}"


def count(log):
    text = log.read_text(errors="replace")
    return sum(1 for line in text.splitlines() if any(m in line for m in MARKERS))


def main():
    work = Path(tempfile.mkdtemp(prefix="wisp-gh290-"))
    name = f"wisp-test-bkhealth-{secrets.token_hex(4)}"
    bundle = work / "isolated.tar.gz"
    fx.isolate(fx.BUNDLE, bundle)
    engine = None
    try:
        engine = fx.Engine(name, bundle, work, offline=True)
        plugins = engine.docker_config / "cli-plugins"
        plugins.mkdir()
        shutil.copy(BUILDX_WIN, plugins / "docker-buildx.exe")
        ctx = work / "ctx"
        ctx.mkdir()
        (ctx / "Dockerfile").write_text("FROM scratch\nCOPY payload /payload\n")
        log = work / f"{name}.log"
        results = {}

        before = count(log)
        for i in range(RUNS):
            (ctx / "payload").write_bytes(os.urandom(4 << 20))
            started = time.time()
            engine.docker("build", "--no-cache", "-q", "-t", f"gh290-relay:{i}", str(ctx))
            print(f"relay build {i}: {time.time() - started:.2f} s", flush=True)
        time.sleep(SETTLE)
        results["relay"] = count(log) - before

        setup = (
            "set -e; mkdir -p /tmp/gh290/cli-plugins; "
            f"cp '{wslpath(BUILDX_LINUX)}' /tmp/gh290/cli-plugins/docker-buildx; "
            "chmod 755 /tmp/gh290/cli-plugins/docker-buildx; "
            "DOCKER_CONFIG=/tmp/gh290 docker buildx version"
        )
        out = subprocess.run(["wsl.exe", "-d", name, "-u", "root", "--", "sh", "-c", setup],
                             capture_output=True, text=True)
        print("in-distro buildx:", out.stdout.strip(), out.stderr.strip(), flush=True)
        if out.returncode != 0:
            raise RuntimeError("buildx does not run in the distro")
        before = count(log)
        for i in range(RUNS):
            (ctx / "payload").write_bytes(os.urandom(4 << 20))
            script = (f"cd '{wslpath(ctx)}' && DOCKER_CONFIG=/tmp/gh290 "
                      f"docker -H unix:///var/run/docker.sock build --no-cache -q -t gh290-local:{i} .")
            started = time.time()
            out = subprocess.run(["wsl.exe", "-d", name, "-u", "root", "--", "sh", "-c", script],
                                 capture_output=True, text=True)
            print(f"local build {i}: {time.time() - started:.2f} s rc={out.returncode} {out.stderr.strip()[-200:]}", flush=True)
            if out.returncode != 0:
                raise RuntimeError("in-distro build failed")
        time.sleep(SETTLE)
        results["local"] = count(log) - before

        for path, n in results.items():
            print(f"RESULT {path}: {n} health entries in {RUNS} builds", flush=True)
        lines = [l for l in log.read_text(errors="replace").splitlines() if any(m in l for m in MARKERS)]
        print("\n".join(lines[-12:]), flush=True)
    finally:
        if engine:
            engine.stop()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
