"""Disposable engines for the opt-in live GUI checks in tests/integration/README.md.

Usage: python -I tests/integration/engine_fixture.py "<test command>" ...

Starts a throwaway online engine to pull the fixture images, then an isolated engine
(agent in a private network namespace) that serves an htpasswd registry on its own
loopback. Each command runs with WISP_TEST_ENGINE_PIPE, WISP_TEST_REGISTRY_PIPE,
WISP_TEST_REGISTRY_PORT, WISP_TEST_DIST and a temporary BUILDX_CONFIG. Both test distros
are unregistered and a leftover wincred entry for the fixture registry is erased on exit.
"""
import base64, io, os, secrets, shutil, subprocess, sys, tarfile, tempfile, time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DIST = ROOT / "dist"
BUNDLE = Path(os.environ["WISP_TEST_DISTRO_TARBALL"]) if "WISP_TEST_DISTRO_TARBALL" in os.environ else max(DIST.glob("wisp-distro-*.tar.gz"))
WISPD = ROOT / "target" / "debug" / "wispd.exe"
WISP = ROOT / "target" / "debug" / "wisp.exe"
DOCKER = DIST / "bin" / "docker.exe"
USER, PASSWORD = "wisp-test", "wisp-test-fixture-only"
REGISTRY_IMAGE, SMALL_IMAGE, HTPASSWD_IMAGE = "registry:2.8.3", "busybox:1.37", "httpd:2.4-alpine"
EXTRA_IMAGES = os.environ.get("WISP_TEST_EXTRA_IMAGES", "").split()
OLLAMA_IMAGE = os.environ.get("WISP_TEST_OLLAMA_IMAGE", "ollama/ollama:0.40.22")
CONFIG = (
    '[resources]\nmemory_max = "2GiB"\n[general]\nstart_at_login = false\n'
    '[engine]\nstart_at_login = false\nlazy_start = true\ntransport = "hvsocket"\n'
)


def log(*a):
    print("[fixture]", *a, flush=True)


class Engine:
    def __init__(self, name, bundle, work, offline):
        assert name.startswith("wisp-test-")
        self.name, self.pipe, self.endpoint = name, name, name + "-ipc"
        self.home = work / name
        (self.home / "config").mkdir(parents=True)
        text = CONFIG + ('[docker.daemon]\nhost-gateway-ip = "192.0.2.1"\n' if offline else "")
        (self.home / "config" / "config.toml").write_text(text)
        self.docker_config = work / (name + "-docker")
        self.docker_config.mkdir()
        self.log = open(work / (name + ".log"), "wb")
        env = dict(os.environ, WISP_HOME=str(self.home), WISP_DISTRO=name,
                   WISP_DISTRO_BUNDLE=str(bundle), WISP_DOCKER_PIPE=name, WISP_LOG="info")
        env.pop("WISP_AUTOSTART_NAME", None)
        self.proc = subprocess.Popen([str(WISPD), "--endpoint", self.endpoint], env=env,
                                     stdin=subprocess.DEVNULL, stdout=self.log, stderr=self.log)
        deadline = time.time() + 240
        while True:
            if self.docker("version", "--format", "{{.Server.Version}}", check=False).returncode == 0:
                break
            if time.time() > deadline or self.proc.poll() is not None:
                raise RuntimeError(f"engine {name} did not start")
            time.sleep(2)
        log("engine up:", name)

    def docker(self, *args, check=True, input=None):
        env = dict(os.environ, DOCKER_CONFIG=str(self.docker_config), PATH=str(DOCKER.parent))
        for key in ("DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_AUTH_CONFIG"):
            env.pop(key, None)
        result = subprocess.run([str(DOCKER), "--host", f"npipe:////./pipe/{self.pipe}", *args],
                                env=env, input=input, capture_output=True)
        if check and result.returncode != 0:
            raise RuntimeError(f"docker {args}: {result.stderr.decode(errors='replace')}")
        return result

    def stop(self):
        subprocess.run([str(WISP), "--endpoint", self.endpoint, "shutdown"],
                       capture_output=True, timeout=120)
        try:
            self.proc.wait(timeout=60)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        subprocess.run(["wsl.exe", "--terminate", self.name], capture_output=True)
        subprocess.run(["wsl.exe", "--unregister", self.name], capture_output=True)
        self.log.close()
        listed = subprocess.run(["wsl.exe", "-l", "-q"], capture_output=True).stdout
        if self.name in listed.decode("utf-16-le", errors="ignore"):
            log("WARNING: distro still registered:", self.name)
        log("engine down:", self.name)


def isolate(source, dest):
    with tarfile.open(source, "r:gz") as src, tarfile.open(dest, "w:gz", compresslevel=1) as out:
        found = False
        for member in src:
            path = member.name[2:] if member.name.startswith("./") else member.name
            data = src.extractfile(member) if member.isfile() else None
            if path == "usr/local/bin/wisp-agent":
                found = True
                member.name = "usr/local/bin/wisp-agent.real"
            out.addfile(member, data)
        assert found
        launch = b"#!/bin/sh\nexec /usr/bin/unshare -n /usr/local/bin/wisp-agent.real \"$@\"\n"
        info = tarfile.TarInfo("usr/local/bin/wisp-agent")
        info.size, info.mode = len(launch), 0o755
        out.addfile(info, io.BytesIO(launch))


def ollama(tests):
    import socket, urllib.request
    with socket.socket() as probe:
        if probe.connect_ex(("127.0.0.1", 11434)) == 0:
            log("FAILED: 127.0.0.1:11434 is already in use; stop the other runner first")
            sys.exit(1)
    work = Path(tempfile.mkdtemp(prefix="wisp-live-"))
    engine, failed = None, False
    try:
        engine = Engine(f"wisp-test-ollama-{secrets.token_hex(4)}", BUNDLE, work, offline=False)
        engine.docker("pull", "-q", OLLAMA_IMAGE)
        engine.docker("run", "-d", "--name", "wisp-test-ollama", "-p", "127.0.0.1:11434:11434",
                      "-e", "OLLAMA_NO_CLOUD=1", OLLAMA_IMAGE)
        deadline = time.time() + 120
        while True:
            try:
                urllib.request.urlopen("http://127.0.0.1:11434/api/tags", timeout=5).read()
                break
            except OSError:
                if time.time() > deadline:
                    raise RuntimeError("Ollama did not answer on 127.0.0.1:11434")
                time.sleep(2)
        version = engine.docker("exec", "wisp-test-ollama", "ollama", "--version").stdout.decode().strip()
        log("runner ready:", version)
        env = dict(os.environ, WISP_TEST_OLLAMA="1")
        for test in tests:
            log("running:", test)
            result = subprocess.run(test, shell=True, cwd=ROOT, env=env)
            log("result:", test, "exit", result.returncode)
            failed |= result.returncode != 0
    except Exception as error:
        log("FAILED:", error)
        failed = True
    finally:
        if engine:
            engine.stop()
        shutil.rmtree(work, ignore_errors=True)
    log("overall:", "FAILED" if failed else "ok")
    sys.exit(1 if failed else 0)


def main():
    if sys.argv[1:2] == ["--ollama"]:
        ollama(sys.argv[2:])
    tests = sys.argv[1:]
    work = Path(tempfile.mkdtemp(prefix="wisp-live-"))
    suffix = secrets.token_hex(4)
    port = 49152 + secrets.randbelow(16000)
    engines = []
    cred_registry = f"127.0.0.1:{port}"
    failed = False
    try:
        prep = Engine(f"wisp-test-regprep-{suffix}", BUNDLE, work, offline=False)
        engines.append(prep)
        for image in (REGISTRY_IMAGE, SMALL_IMAGE, HTPASSWD_IMAGE, *EXTRA_IMAGES):
            prep.docker("pull", "-q", image)
        htpasswd = prep.docker("run", "--rm", "--entrypoint", "htpasswd", HTPASSWD_IMAGE,
                               "-Bbn", USER, PASSWORD).stdout.decode().strip()
        assert htpasswd.startswith(USER + ":$2")
        images = work / "images.tar"
        prep.docker("save", "-o", str(images), REGISTRY_IMAGE, SMALL_IMAGE, *EXTRA_IMAGES)
        prep.stop()
        engines.remove(prep)

        isolated = work / "isolated.tar.gz"
        isolate(BUNDLE, isolated)
        name = f"wisp-test-registry-{suffix}"
        engine = Engine(name, isolated, work, offline=True)
        engines.append(engine)
        engine.docker("load", "-q", "-i", str(images))
        engine.docker("run", "--rm", "--network", "host", "--cap-add", "NET_ADMIN", SMALL_IMAGE,
                      "ip", "link", "set", "lo", "up")
        engine.docker("volume", "create", "wisp-test-registry-auth")
        engine.docker("run", "--rm", "-i", "-v", "wisp-test-registry-auth:/auth", SMALL_IMAGE,
                      "sh", "-c", "cat > /auth/htpasswd", input=(htpasswd + "\n").encode())
        engine.docker("run", "-d", "--name", "wisp-test-registry", "--network", "host",
                      "-v", "wisp-test-registry-auth:/auth:ro",
                      "-e", f"REGISTRY_HTTP_ADDR=127.0.0.1:{port}",
                      "-e", "REGISTRY_AUTH=htpasswd", "-e", "REGISTRY_AUTH_HTPASSWD_REALM=wisp-test",
                      "-e", "REGISTRY_AUTH_HTPASSWD_PATH=/auth/htpasswd", REGISTRY_IMAGE)
        deadline = time.time() + 60
        while True:
            probe = engine.docker("run", "--rm", "--network", "host", SMALL_IMAGE, "wget", "-S",
                                  "-q", "-O", "/dev/null", f"http://127.0.0.1:{port}/v2/", check=False)
            if b"401" in probe.stderr:
                break
            if time.time() > deadline:
                raise RuntimeError("registry did not answer: " + probe.stderr.decode(errors="replace"))
            time.sleep(1)
        engine.docker("tag", SMALL_IMAGE, f"127.0.0.1:{port}/wisp-fixture:test")
        log("registry ready at", cred_registry, "pipe", name)

        env = dict(os.environ, WISP_TEST_REGISTRY_PIPE=name, WISP_TEST_REGISTRY_PORT=str(port),
                   WISP_TEST_ENGINE_PIPE=name, WISP_TEST_DIST=str(DIST),
                   BUILDX_CONFIG=str(work / "buildx"))
        for test in tests:
            log("running:", test)
            result = subprocess.run(test, shell=True, cwd=ROOT, env=env)
            log("result:", test, "exit", result.returncode)
            failed |= result.returncode != 0

        engine.log.flush()
        text = (work / (name + ".log")).read_bytes()
        encoded = base64.b64encode(f"{USER}:{PASSWORD}".encode())
        leaked = PASSWORD.encode() in text or encoded in text
        log("daemon log leaks the fixture secret:", leaked)
        failed |= leaked
    except Exception as error:
        log("FAILED:", error)
        failed = True
    finally:
        for engine in engines:
            try:
                engine.stop()
            except Exception as error:
                log("WARNING: cleanup of", engine.name, error)
        erase = subprocess.run([str(DIST / "bin" / "docker-credential-wincred.exe"), "list"],
                               capture_output=True)
        if cred_registry.encode() in erase.stdout:
            subprocess.run([str(DIST / "bin" / "docker-credential-wincred.exe"), "erase"],
                           input=cred_registry.encode(), capture_output=True)
            log("erased a leftover wincred entry for", cred_registry)
        shutil.rmtree(work, ignore_errors=True)
    log("overall:", "FAILED" if failed else "ok")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
