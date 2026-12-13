"""GH-77 candidate check: migration and diagnostics keep secrets out of what they print and save.

Usage: python -I tests/integration/secrets_check.py

Starts a source and a target engine (wisp-test-secsrc-*, wisp-test-secdst-*) with the
fixture's engine class. The source gets random synthetic secrets in a container's
environment and a volume file. A temporary DOCKER_CONFIG holds a registry login and a
client proxy password, and Docker Desktop settings and daemon.json are passed as files,
so nothing of the user's is read. Runs a preview, a JSON preview, an interrupted copy, its
resume, a failing source and `wisp diag`. Fails if a secret appears in any CLI output, in
either wispd log, in the target's Wisp files or in the diagnostics zip. Both test distros
are unregistered on exit.
"""
import base64, importlib.util, json, os, secrets, subprocess, sys, tempfile, time, zipfile
from pathlib import Path

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("engine_fixture", Path(__file__).with_name("engine_fixture.py"))
fx = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fx)

TAG = secrets.token_hex(4)
SECRETS = {name: f"wisp-synthetic-{name}-{secrets.token_hex(8)}" for name in
           ("env", "file", "login", "client-proxy", "desktop-proxy")}
LOGIN = base64.b64encode(f"wisp-test:{SECRETS['login']}".encode()).decode()
LEGITIMATE = {"desktop-proxy": {"config.toml"}}
failures = []


def check(condition, message):
    print(("ok   " if condition else "FAIL ") + message, flush=True)
    if not condition:
        failures.append(message)


def leaks(text):
    found = [name for name, value in SECRETS.items() if value in text]
    if LOGIN in text:
        found.append("login-base64")
    return found


def main():
    work = Path(tempfile.mkdtemp(prefix="wisp-secrets-"))
    src = dst = None
    outputs = {}
    try:
        src = fx.Engine(f"wisp-test-secsrc-{TAG}", fx.BUNDLE, work, offline=False)
        dst = fx.Engine(f"wisp-test-secdst-{TAG}", fx.BUNDLE, work, offline=False)
        src.docker("pull", fx.SMALL_IMAGE)
        src.docker("volume", "create", "wisp-test-secret-data")
        src.docker("run", "-i", "--rm", "-v", "wisp-test-secret-data:/data", fx.SMALL_IMAGE,
                   "sh", "-c", "cat > /data/secret.txt", input=SECRETS["file"].encode())
        src.docker("volume", "create", "wisp-test-bulk")
        src.docker("run", "--rm", "-v", "wisp-test-bulk:/data", fx.SMALL_IMAGE,
                   "dd", "if=/dev/urandom", "of=/data/blob", "bs=1M", "count=400")
        src.docker("create", "--name", "wisp-test-secret-app", "-e", f"API_TOKEN={SECRETS['env']}",
                   "-v", "wisp-test-secret-data:/data", fx.SMALL_IMAGE, "sleep", "3600")

        client = work / "client-docker"
        client.mkdir()
        (client / "config.json").write_text(json.dumps({
            "auths": {"registry.example.test": {"auth": LOGIN}},
            "credsStore": "desktop",
            "proxies": {"default": {"httpProxy": f"http://wisp-test:{SECRETS['client-proxy']}@proxy.example.test:3128"}},
        }))
        desktop = work / "settings-store.json"
        proxy = f"http://wisp-test:{SECRETS['desktop-proxy']}@proxy.example.test:3128"
        desktop.write_text(json.dumps({"proxyHttpMode": "manual", "overrideProxyHttp": proxy,
                                       "overrideProxyHttps": proxy, "overrideProxyExclude": "localhost"}))
        daemon_json = work / "daemon.json"
        daemon_json.write_text(json.dumps({"log-level": "info"}))

        env = {k: v for k, v in os.environ.items() if not k.startswith("DOCKER_")}
        env.pop("WISP_AUTOSTART_NAME", None)
        env.update(WISP_HOME=str(dst.home), DOCKER_CONFIG=str(client),
                   PATH=os.pathsep.join([str(fx.DOCKER.parent), r"C:\Windows\System32", r"C:\Windows"]))
        base = [str(fx.WISP), "--endpoint", dst.endpoint, "--docker-pipe", dst.pipe, "--distro", dst.name]
        source = f"npipe:////./pipe/{src.pipe}"
        migrate = [*base, "migrate", "--from", source, "--containers",
                   "--desktop-settings", str(desktop), "--daemon-json", str(daemon_json)]

        def run(label, args, timeout=900):
            r = subprocess.run(args, env=env, capture_output=True, timeout=timeout)
            text = r.stdout.decode(errors="replace") + r.stderr.decode(errors="replace")
            outputs[label] = text
            print(f"---- {label} (exit {r.returncode})\n{text.strip()[:1500]}", flush=True)
            return r.returncode, text

        code, text = run("preview", [*migrate, "--dry-run"])
        check(code == 0 and "wisp-test-secret-app" in text, "preview lists the container")
        code, text = run("preview-json", [*migrate, "--dry-run", "--json"])
        check(code == 0 and json.loads(text[text.index("{"):]) is not None, "JSON preview parses")

        proc = subprocess.Popen([*migrate, "--yes"], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        time.sleep(8)
        interrupted = proc.poll() is None
        if interrupted:
            proc.kill()
        out, _ = proc.communicate(timeout=60)
        outputs["interrupted"] = out.decode(errors="replace")
        print(f"---- interrupted (killed while running: {interrupted})\n{outputs['interrupted'].strip()[:1500]}", flush=True)
        check(interrupted, "the first copy was still running when it was killed")

        code, text = run("resume", [*migrate, "--yes"])
        check(code == 0, "the second run finishes")
        inspect = json.loads(dst.docker("inspect", "wisp-test-secret-app").stdout)
        check(f"API_TOKEN={SECRETS['env']}" in inspect[0]["Config"]["Env"], "the container arrived with its environment")
        copied = dst.docker("run", "--rm", "-v", "wisp-test-secret-data:/data", fx.SMALL_IMAGE, "cat", "/data/secret.txt")
        check(copied.stdout.decode().strip() == SECRETS["file"], "the volume arrived with its file")
        config = json.loads((client / "config.json").read_text())
        check(config.get("credsStore") == "wincred" and config["auths"]["registry.example.test"]["auth"] == LOGIN,
              "the client config switched helpers and kept its login")

        code, text = run("failing-source", [*base, "migrate", "--from", f"npipe:////./pipe/wisp-test-gone-{TAG}", "--dry-run"])
        check(code != 0, "a missing source fails")

        code, text = run("diag", [*base, "diag"])
        check(code == 0, "wisp diag writes a bundle")
        zips = list(dst.home.rglob("wisp-diag-*.zip"))
        check(len(zips) == 1, f"one diagnostics zip ({len(zips)})")
        for archive in zips:
            with zipfile.ZipFile(archive) as z:
                for member in z.namelist():
                    found = leaks(z.read(member).decode(errors="replace"))
                    check(not found, f"diagnostics zip member {member} has no secret {found or ''}")
    finally:
        for engine in (src, dst):
            if engine:
                engine.stop()

    for label, text in outputs.items():
        found = leaks(text)
        check(not found, f"CLI output '{label}' has no secret {found or ''}")
    for log_file in work.glob("*.log"):
        found = leaks(log_file.read_text(errors="replace"))
        check(not found, f"{log_file.name} has no secret {found or ''}")
    for path in sorted(dst.home.rglob("*")):
        if not path.is_file() or path.suffix in (".vhdx", ".zip") or path.stat().st_size > 50_000_000:
            continue
        found = [n for n in leaks(path.read_text(errors="replace")) if path.name not in LEGITIMATE.get(n, ())]
        check(not found, f"{path.relative_to(dst.home)} has no secret {found or ''}")
    stored = (dst.home / "config" / "config.toml")
    if stored.exists():
        print("note config.toml keeps the migrated proxy:", SECRETS["desktop-proxy"] in stored.read_text(), flush=True)
    print(f"[secrets] overall: {'FAILED ' + str(len(failures)) if failures else 'ok'}", flush=True)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
