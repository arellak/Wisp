"""Independent check of the portable report. Requires only the Python standard library."""
import argparse
from collections import defaultdict, Counter
import csv
from hashlib import sha256
import json
from math import ceil, exp, isclose, log
from pathlib import Path
import re
import sys


def load_csv(p):
    with p.open(encoding="utf-8-sig", newline="") as src:
        return list(csv.DictReader(src))


def middle(a):
    s = sorted(a)
    return (s[(len(s)-1)//2] + s[len(s)//2]) / 2


def check(ok, *message):
    if not ok:
        raise ValueError(*message)


def check_files(base):
    manifest = base / "SHA256SUMS"
    paths = set()
    for entry in manifest.read_text(encoding="utf8").splitlines():
        digest, raw = entry.split("  ", 1)
        file = (base / raw).resolve(strict=True)
        check(file.is_relative_to(base.resolve()) and file.is_file() and raw not in paths, "path", raw)
        paths.add(raw)
        check(sha256(file.read_bytes()).hexdigest() == digest, "digest", raw)
    check(paths == {p.relative_to(base).as_posix() for p in base.rglob("*")
                    if p.is_file() and p.name != "SHA256SUMS" and "__pycache__" not in p.parts}, "manifest coverage")
    print("File hashes verified", len(paths))


def validate(base, preview=False, skip_manifest=False):
    if not preview and not skip_manifest:
        check_files(base)
    def table(name):
        return load_csv(base / (name + ".csv"))
    samples = table("data/samples")
    ledger = table("data/profiles")
    plan = json.loads((base / "harness/matrix.json").read_text(encoding="utf8"))
    labels = [r[0] for k, entries in plan.items() if k != "order_fields" for r in entries]
    completed = set(p["label"] for p in ledger)
    check(len(labels) == len(set(labels)), "plan contains duplicates")
    check(completed <= set(labels) if preview else set(labels) == completed, "coverage")
    check(all("pilot" not in name for name in completed), "pilot included")
    check(len(ledger) == len(completed), "duplicate profiles")
    check(len(samples) == sum(int(p["n"])+int(p["warmup"]) for p in ledger), "observation total")
    for p in ledger:
        check(p["oom_kill"] == "0" and p["verified"] == "True", "failed verification", p["label"])
    times = defaultdict(list)
    by_wave = defaultdict(list)
    primary = defaultdict(dict)
    seen = set()
    for s in samples:
        check(not s["error"] and s["label"] in completed, "unexpected error", s)
        if int(s["round"]) <= 0:
            continue
        unique = (s["label"], s["block"], s["work"], s["round"])
        check(unique not in seen, "duplicate timing", unique)
        seen.add(unique)
        k = (s["cohort"], s["block"], s["work"], s["edition"])
        times[k].append(float(s["ms"]))
        by_wave[k + (s["wave"],)].append(float(s["ms"]))
    check(len(seen) == sum(int(p["n"]) for p in ledger), "wrong measured count")
    for name, dims in [("summary", times), ("waves", by_wave)]:
        summary = table(name)
        check(len(dims) == len(summary), "summary row count", name)
        matched = set()
        for row in summary:
            key = tuple(row[k] for k in ("cohort", "block", "work", "edition"))
            if name == "waves":
                key += (row["wave"],)
            check(key not in matched, "duplicate summary row", key)
            matched.add(key)
            a = sorted(dims[key])
            check(0 < min(a) and len(a) == int(row["n"]), "trial count", key)
            check(middle(a) == float(row["median_ms"]), "median", key)
            check(a[ceil(95*len(a)/100)-1] == float(row["p95_ms"]), "p95", key)
            check(sum(x < 100 for x in a) == int(row["under_100"]), "deadline", key)
            if name == "summary" and row["cohort"] == "primary":
                check(preview or len(a) == 24, "main trial count", key)
                primary[row["work"]][row["edition"]] = (middle(a), a[ceil(95*len(a)/100)-1])
    if not preview:
        check(len(primary) == 100, "main metrics", len(primary))
        check(sum(k[0] == "primary" for k in times) == 384, "main series")
        check(sum(len(v) for k, v in times.items() if k[0] == "primary") == 9216, "positive main observations")
        tasks = [v for k, v in times.items() if k[0] == "task"]
        check(len(tasks) == 26 and all(len(v) == 24 for v in tasks), "task series")
        sequences = [v for k, v in times.items() if k[0] == "workflow"]
        check(len(sequences) == 12 and all(len(v) == 20 for v in sequences), "workflow series")
        repeated = [v for k, v in times.items() if k[0] == "repeat"]
        check(len(repeated) == 18 and all(len(v) == 100 for v in repeated), "100-trial series")
        check(len(table("data/windows")) == 24 and len(table("data/memory-samples")) == 308, "resource observations")
        check(len(table("data/persisted")) == 4, "persistence observations")
    if len(primary.get("ps", {})) == 4:
        historical = {r["work"]: r["kind"] for r in table("harness/baselines")
                      if r["work"] != "prepare-after-restart" and float(r["baseline_ms"]) > 100}
        check(Counter(historical.values()) == {"primary": 15, "additional": 19, "targeted": 9}, "historical denominator")
        goals = {w for w in historical if primary[w]["stock"][0] > 100}
        scopes = {"primary": {w for w in historical if historical[w] == "primary"},
                  "previous": {w for w in historical if historical[w] != "targeted"},
                  "targeted": {w for w in historical if historical[w] == "targeted"},
                  "fixed": set(historical), "qualify": goals,
                  "same": goals - {"five-stats", "layers-hit", "layers-edit", "layers-miss", "build-3"}}
        summary = table("scores")
        check(len(summary) == 24, "score row count")
        for r in summary:
            edition = r["edition"]
            cases = scopes[r["scope"]]
            check(len(cases) == int(r["cases"]), "scope size")
            for i, key in enumerate(("median_under", "p95_under")):
                check(sum(primary[w][edition][i] < 100 for w in cases) == int(r[key]), "score", r)
            for ref in {"stock", "shim", "fast", "resident"} - {edition}:
                ratios = [primary[w][edition][0]/primary[w][ref][0] for w in cases]
                diff = 100 * (1 - exp(sum(log(v) for v in ratios) / len(ratios)))
                check(isclose(float(r[ref+"_geomean_reduction_pct"]), diff, abs_tol=.000051), "geomean", edition, ref)
                check(sum(v < .95 for v in ratios) == int(r[ref+"_faster"]) and
                      sum(v > 1.05 for v in ratios) == int(r[ref+"_slower"]), "direction", edition, ref)
    page = (base / "index.html").read_text(encoding="utf-8-sig")
    payload = json.loads(page.split('<script id="data" type="application/json">')[1].split('</script>')[0])
    measured = {}
    for cohort in plan.keys() - {"order_fields"}:
        for record in payload.get("recovery" if cohort == "memory" else cohort, []):
            for edition, series in record["ed"].items():
                key = (cohort, record["block"], record["work"], edition)
                measured[key] = sorted(value for wave in series["values"].values() for value in wave)
    check(measured == {k: sorted(v) for k, v in times.items()}, "HTML missing or altered observations")
    if not preview:
        check("Partial data for layout" not in page, "incomplete page")
        for doc in base.rglob("*.md"):
            for path in re.findall(r"\[[^\]]+\]\(([^)]+)\)", doc.read_text(encoding="utf-8-sig")):
                if path.startswith(("https://", "#")):
                    continue
                target = (doc.parent / path.split("#")[0]).resolve()
                check(target.is_file() and target.is_relative_to(base.resolve()), "invalid link", doc.name, path)
    print("Verified", len(completed), "profiles,", len(times), "measurements,", len(seen), "observations")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--preview", action="store_true")
    args = parser.parse_args()
    validate(args.out, args.preview)
