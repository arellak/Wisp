# Wisp performance receiver

This service runs separately from the desktop app and static site. It accepts a small report, updates counters in SQLite and returns an empty response. Only an operator with access to the database can run comparisons. There is no public query API. The receiver and CLI use Python 3.10+ and its standard library.

## Wire format

`POST /v1/reports` takes one UTF-8 JSON object with `Content-Type: application/json` and a content length up to 1,024 bytes. See [report.json](report.json) for a synthetic payload. Each field must appear exactly once. Unknown fields, nested values, free-form text and out-of-range numbers are rejected.

| Field | Allowed values |
|---|---|
| `schema` | Integer 1 |
| `release` | A published, operator-approved numeric `major.minor.patch` version |
| `arch` | `x64`, `arm64`, `other` |
| `windows` | `10`, `11`, `other`, `unknown` as strings |
| `wsl` | WSL software major version `1`, `2`, `3`, `other`, `unknown` as strings |
| `start` | `cold`, `warm`, `unknown`, `failed` |

The remaining fields are integer bucket indices, or JSON `null` when unavailable. The first bucket is index 0. Each listed upper bound is inclusive. One extra bucket holds values above the last bound. For example, `ram: 3` means over 16 through 32 GiB.

| Field | Upper bounds |
|---|---|
| `cores` | 2, 4, 8, 16, 32 |
| `ram` (GiB) | 4, 8, 16, 32, 64 |
| `startup` (ms) | 500, 1000, 1500, 2000, 3000, 4000, 6000, 10000, 30000 |
| `daemon_memory` (MiB) | 5, 10, 15, 20, 30, 50, 100 |
| `engine_memory` (MiB) | 100, 200, 300, 500, 1024, 2048, 4096 |
| `engine_cpu` (%) | 1, 5, 10, 25, 50, 100, 200, 400 |
| `containers` | 0, 1, 3, 5, 10, 20, 50 |

Success returns 204. Invalid reports get 4xx. The example proxy returns 429 when saturated. Configuration or storage failures return 503. The service never echoes submitted data.

## Test locally

Run from this directory. The tests use temporary databases, in-memory requests and synthetic fixtures. They need no network access or running Wisp instance.

```sh
python -B -m unittest -v
```

For a local comparison, use a fresh temporary database with synthetic reports. This example uses a POSIX shell and writes no production data.

```sh
export WISP_TELEMETRY_DB="$(mktemp -d)/demo.sqlite"
export WISP_TELEMETRY_RELEASES=0.1.0
python3 -B - <<'PY'
import io, json, pathlib, receiver
sample = json.loads(pathlib.Path("report.json").read_bytes())
for ram, startup in [(1, 6), (3, 2)]:
    for _ in range(10):
        body = json.dumps(sample | {"ram": ram, "startup": startup, "start": "warm"}).encode()
        env = {
            "PATH_INFO": "/v1/reports", "REQUEST_METHOD": "POST",
            "CONTENT_TYPE": "application/json", "CONTENT_LENGTH": str(len(body)),
            "wsgi.input": io.BytesIO(body),
        }
        assert receiver.receive(env) == 204
PY
python3 -B receiver.py summary --by ram
```

The two groups each contain ten samples. The smaller RAM class shows a median warm start above 4,000 through 6,000 ms. The larger class shows above 1,000 through 1,500 ms. Remove the temporary demo directory after inspecting it.

## Linux service configuration

The planned endpoint is `https://analytics.wisp-stack.org/v1/reports`. These files
assume a Linux server with systemd, Python 3.10+, Gunicorn at `/usr/bin/gunicorn`
and Nginx. DNS and certificates are managed on the server. Installing the service
does not enable reports in existing Wisp binaries.

1. Use a dedicated, unprivileged `wisp-telemetry` account and group. Place
   `receiver.py` in the root-owned directory `/opt/wisp-telemetry`. Keep both
   read-only to the service account.
2. Copy [wisp-telemetry.conf](systemd/wisp-telemetry.conf) to
   `/etc/wisp-telemetry.conf` and replace the example version with the approved
   release list. Install the two service files and timer from [systemd](systemd/)
   under `/etc/systemd/system/`. systemd creates the private state directory.
3. Run `systemctl daemon-reload` then
   `systemctl enable --now wisp-telemetry.service wisp-telemetry-prune.timer`.
   The service checks its release list and opens the database before accepting
   traffic. The daily timer runs independently of the web workers.
4. Include [nginx.conf](nginx.conf) in the server's HTTP configuration. Adjust
   the certificate paths and check the configuration with `nginx -t` before
   reloading. Apply the logging and retention rules below to the entire route.
   Keep the upstream on loopback. Monitor service and timer status with systemd.
5. To disable collection, remove the public route and stop the web service.
   Leave the expiry timer running until the retention window has elapsed.

## Operate the service

1. Use an operator-controlled HTTPS hostname and a dedicated service account. Put `receiver.py` in a read-only application directory. Give the service a private local state directory (mode 0700) outside the web root and repository. Use a restrictive umask such as 077. Keep the application, Python, SQLite, WSGI server and proxy patched.
2. Set `WISP_TELEMETRY_DB` to an absolute database filename. Set `WISP_TELEMETRY_RELEASES` to one to eight comma-separated versions without spaces, such as `0.1.0,0.2.0`. Add the next release before distributing it. Only numeric versions with up to five digits per component are accepted. Missing or invalid settings fail closed.
3. Run a production WSGI server under a supervisor with a loopback-only bind. For example, with Gunicorn available, start in the application directory as the service account.

```sh
umask 077
export WISP_TELEMETRY_DB=/var/lib/wisp-telemetry/counts.sqlite
export WISP_TELEMETRY_RELEASES=0.1.0
python3 -B receiver.py prune
gunicorn --bind 127.0.0.1:8081 --workers 2 --timeout 10 --umask 0o077 \
    --error-logfile /dev/null receiver:application
```

4. Put the [example Nginx configuration](nginx.conf) behind your DNS name and certificate. Use a dedicated listener. Keep request and error logs disabled on the listener, WSGI host, load balancer and any other intermediaries. Disable request tracing, body capture, crash dumps and forwarding of client addresses. The example uses a global rate limit and keeps request bodies in memory. Keep the WSGI port private. Use aggregate response counts and process health for monitoring.
5. Schedule `python3 -B receiver.py prune` daily as the service account with the same database setting, even while no reports arrive. Each accepted submission also prunes old counters. The rolling window covers today and the preceding 29 UTC dates. Keep snapshots and backups out of longer-lived archives. SQLite is capped at 32,768 pages (128 MiB at 4 KiB per page). Allow additional space for the rollback journal. Monitor disk capacity and aggregate 503 counts.
6. Before shipping an endpoint, validate the proxy configuration and use an isolated staging database. Send the synthetic fixture over HTTPS and check for 204. Check a malformed body for 400, an oversized body for 413 and a public query for 404. Confirm no request details, client IPs or bodies appear in logs at any layer. Run the summary after ten fixture submissions and verify expiry. Keep test traffic away from production.

## Interpret the results

Run `python3 -B receiver.py summary --by ram` as an authorized operator. Other grouping choices are `cores`, `arch`, `windows`, `wsl` and `containers`. Each output row shows one release and one grouping, its report count, failed start count and p50/p95 intervals for each available metric. Startup intervals separate cold, warm and unknown starts. Failed starts are excluded from those timing distributions. Missing values are excluded from percentile denominators. A metric appears only with at least ten samples, and the CLI omits groups below ten reports.

SQLite stores daily counters for one dimension and one metric at a time. There are no raw reports, exact arrival times, device IDs or stored IPs. The HTTPS endpoint necessarily sees the connection address in transit. Low counts can still reveal rare combinations to someone with direct database access. Restrict database and summary access accordingly. Ten reports can come from the same machine. Repeated or forged submissions can skew the results, so use them as a performance signal, never as a count of unique installations.
