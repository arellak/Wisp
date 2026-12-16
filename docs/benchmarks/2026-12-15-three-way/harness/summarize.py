"""Recompute the benchmark from the published CSV files using Python 3.11+."""
import argparse
import csv
import json
import math
import re
from collections import Counter, defaultdict
from pathlib import Path
from statistics import geometric_mean, mean, median

from ingest import ROOT, dump, obj, planned, read, require, round4
from schema import NAMES, STEPS, TAR, TITLES, worklist

ED = list(NAMES)
GOALS = {r["work"]: r for r in read(ROOT / "baselines.csv") if r["work"] != "prepare-after-restart"}
assert len(GOALS) == 43 and all(float(v["baseline_ms"]) > 100 for v in GOALS.values())
RATES = {"stdout_200MB": 200, "stdout_16MiB": 16, "stdin_16MiB": 16, "volume_read": 32, "volume_write": 32,
         "bind_read": 32, "bind_write": 32}
CASES = {"primary": "Original 15", "previous": "Original 34", "targeted": "Network and volumes",
         "fixed": "All 43 historical cases", "qualify": "Above 100 ms on stock again",
         "same": "Excluding stats and alternative build path"}
SKIP = TAR | {"five-stats"}
TESTS = [("stock", "shim"), ("stock", "fast"), ("shim", "fast"), ("stock", "resident"),
         ("shim", "resident"), ("fast", "resident")]


def kind(block, work):
    if block == "api":
        return "api"
    if work in GOALS:
        return GOALS[work]["kind"]
    if work in RATES:
        return "rate"
    if work.endswith("-tar") or work.startswith("body-"):
        return "component"
    return "extra"


def groups(rows, *keys):
    result = defaultdict(list)
    for row in rows:
        result[tuple(row[k] for k in keys)].append(row)
    return result


def percentile(values, p):
    return sorted(values)[math.ceil(len(values) * p / 100) - 1]


def cat(values):
    """Report unrounded comparisons. Warmups never enter these values."""
    series = sorted(map(float, values))
    require(series and all(math.isfinite(x) and x > 0 for x in series), "time", series)
    return {"n": len(series), "best_ms": series[0], "p25_ms": percentile(series, 25), "median_ms": median(series),
            "p75_ms": percentile(series, 75), "p95_ms": percentile(series, 95), "max_ms": series[-1],
            "mean_ms": round(mean(series), 6), "under_100": sum(x < 100 for x in series)}


def describe(work, rows):
    values = cat(r["ms"] for r in rows)
    rates = [float(r["units_s"]) for r in rows if r["units_s"]]
    if rates:
        require(len(rates) == len(rows) and all(0 < r < math.inf for r in rates), "rate", work)
        for t, r in zip(rows, rates, strict=True):
            original = r * float(t["ms"]) / 1000
            require(abs(original - RATES.get(work, round(original))) < 0.001, "unexpected rate unit", work)
        values.update(rate_unit="MB/s" if work == "stdout_200MB" else "MiB/s" if work in RATES else "jobs/s",
                      median_rate=round(median(rates), 6), p05_rate=round(percentile(rates, 5), 6))
    return values


def band(ratio):
    return "faster" if ratio < 0.95 else "slower" if ratio > 1.05 else "close"


def reduction(now, before):
    return round4(100 * (1 - now / before))


def compare(groups_by_wave, reference, current):
    before, after = groups_by_wave[reference], groups_by_wave[current]
    results = {}
    for stat in ("median_ms", "p95_ms"):
        now, prev = after[stat], before[stat]
        key = stat[:-3]
        results.update({key + "_base_ms": prev, key + "_current_ms": now,
                        key + "_saved_ms": round(now - prev, 6) * -1,
                        key + "_reduction_pct": reduction(now, prev), key + "_band": band(now / prev)})
    deltas = [reduction(after["waves"][w], before["waves"][w]) for w in before["waves"] if w in after["waves"]]
    results.update(waves=len(deltas), waves_quicker=sum(d > 0 for d in deltas),
                   waves_over_5pct=sum(d > 5 for d in deltas),
                   min_wave_reduction_pct=min(deltas) if deltas else "",
                   max_wave_reduction_pct=max(deltas) if deltas else "")
    return results


def which(rows, scope):
    if scope == "primary":
        return rows["kind"] == "primary"
    if scope == "previous":
        return rows["kind"] in ("primary", "additional")
    if scope == "targeted":
        return rows["kind"] == "targeted"
    if scope == "fixed":
        return rows["work"] in GOALS
    if scope in ("qualify", "same"):
        return (rows["work"] in GOALS and rows["ed"]["stock"]["median_ms"] > 100 and
                (scope == "qualify" or rows["work"] not in SKIP))
    raise ValueError(scope)


def scores(complete):
    output = []
    for group in CASES:
        eligible = [r for r in complete if which(r, group)]
        if not eligible:
            continue
        for e in ED:
            selected = [r["ed"][e] for r in eligible]
            score = {"scope": group, "edition": e, "cases": len(eligible),
                     "median_under": sum(a["median_ms"] < 100 for a in selected),
                     "p95_under": sum(a["p95_ms"] < 100 for a in selected),
                     "all_under": sum(a["max_ms"] < 100 for a in selected)}
            for ref in ED:
                if ref == e:
                    continue
                ratios = [r["ed"][e]["median_ms"] / r["ed"][ref]["median_ms"] for r in eligible]
                bands = Counter(map(band, ratios))
                score[ref + "_geomean_reduction_pct"] = round4(100 * (1 - geometric_mean(ratios)))
                score[ref + "_median_reduction_pct"] = round4(100 * (1 - median(ratios)))
                for b in ("faster", "close", "slower"):
                    score[ref + "_" + b] = bands[b]
            output.append(score)
    return output


def summarize(rows, excluded, cohort, partial=False):
    results = []
    by_wave = []
    by_op = []
    diffs = []
    for (block, work), group in groups(rows, "block", "work").items():
        if block == "boot":
            title = {"engine-stop": "Stop engine only", "lazy-cold": "Wake on ps with WSL absent",
                     "lazy-warm": "Wake on ps with WSL loaded"}[work]
        else:
            title = worklist("resident" if work.endswith("-tar") else "fast", block)[work]
        description = dict(cohort=cohort, block=block, work=work, title=title,
                           kind=kind(block, work) if cohort == "primary" else cohort)
        ops = {}
        for (edition,), edition_rows in groups(group, "edition").items():
            stats = describe(work, edition_rows)
            waves, observations = {}, {}
            for (wave,), wave_rows in groups(edition_rows, "wave").items():
                values = describe(work, wave_rows)
                waves[wave] = values["median_ms"]
                observations[wave] = [float(r["ms"]) for r in sorted(wave_rows, key=lambda x: int(x["round"]))]
                by_wave.append({**description, "edition": edition, "wave": wave, "slot": wave_rows[0]["slot"],
                                "label": wave_rows[0]["label"], **values})
            clean = [float(r["ms"]) for r in edition_rows if (r["label"], block) not in excluded]
            stats.update(wave_count=len(waves), min_wave_ms=min(waves.values()), max_wave_ms=max(waves.values()),
                         clean_n=len(clean), clean_median_ms=median(clean) if clean else "")
            by_op.append({**description, "edition": edition,
                          "historic_baseline_ms": GOALS.get(work, {}).get("baseline_ms", "") if cohort == "primary" else "",
                          **stats})
            ops[edition] = {**stats, "waves": waves, "values": observations}
        if not partial and cohort == "primary":
            expected = {"resident"} if work.endswith("-tar") else set(ED) - ({"resident"} if work == "version" else set())
            require(set(ops) == expected and all(x["n"] == 24 and len(x["waves"]) == 4 for x in ops.values()),
                    block, work, list(ops))
        pairs = TESTS
        if cohort == "runtimes":
            pairs = [(r, t) for r in ("runc", "wisp", "crun") for t in ("wisp", "crun", "wisp-crun") if r != t]
        if cohort == "storage":
            pairs = [("archive", "fast")]
        for ref, current in pairs:
            if current in ops and ref in ops:
                diffs.append({**description, "reference": ref, "current": current, **compare(ops, ref, current)})
        results.append({**description, "ed": ops})
    if not partial and cohort == "primary":
        require(Counter(r["work"] for r in results if r["work"] in GOALS) == Counter(GOALS.keys()),
                "Every qualifying case must appear exactly once")
    results.sort(key=lambda r: (list(TITLES).index(r["block"]) if r["block"] in TITLES else 100,
                                list(STEPS.get(r["block"], {})).index(r["work"]) if r["work"] in STEPS.get(r["block"], {}) else 100))
    return results, by_wave, by_op, diffs


def starts(data, profiles, out):
    measures = []
    def add(edition, key, value, label):
        measures.append({"edition": edition, "work": key, "ms": float(value), "label": label})
    for s in read(data / "startup.csv"):
        key = s["phase"]
        cohort = s["cohort"]
        prefix = cohort + "-" if cohort in ("iptables", "local") else ""
        if cohort == "local" and key.startswith("warm-"):
            add(s["edition"], "local-ready_ps_ms", s["ready_ps_ms"], s["label"])
        if cohort == "persistence" and key == "recover":
            add(s["edition"], "loaded-reopen", s["ready_ps_ms"], s["label"])
        if cohort == "primary" and key in ("new", "reuse"):
            add(s["edition"], key, s["ready_ps_ms"], s["label"])
        if cohort == "primary" and key.startswith("warm-"):
            for name in ("ready_ps_ms", "engine_ms", "launch_ms", "agent_ms", "spawn_ms", "containerd_ms",
                         "dockerd_ms", "ready_ms", "transport_ms"):
                add(s["edition"], ("warm-" if s["vm_present"] == "True" else "cold-") + name, s[name], s["label"])
            for component, a, b in (("after-launch", "launch_ms", "agent_ms"), ("containerd", "spawn_ms", "containerd_ms"),
                                    ("docker", "containerd_ms", "dockerd_ms")):
                elapsed = int(s[b]) - int(s[a])
                if elapsed > 0:
                    add(s["edition"], "stage-" + component, elapsed, s["label"])
        if key.startswith("lazy-") and key != "lazy-0":
            add(s["edition"], prefix + ("lazy-warm" if s["vm_present"] == "True" else "lazy-cold"),
                s["ready_ps_ms"], s["label"])
        if key == "opportunistic":
            add(s["edition"], prefix + ("retry-warm" if s["vm_present"] == "True" else "retry-cold"),
                s["ready_ps_ms"], s["label"])
        if key == "reopen" and cohort == "task":
            add(s["edition"], "task-reopen", s["ready_ps_ms"], s["label"])
    for s in read(data / "shutdown.csv"):
        if s["cohort"] == "primary" and s["phase"].startswith("warm-") and s["phase"] != "warm-6":
            for name in ("stop_ms", "through_unload_ms"):
                add(s["edition"], name, s[name], s["label"])
    for p in profiles:
        if p["cohort"] == "primary":
            for key in ("image_import_ms", "first_run_ms", "profile_import_ms", "profile_setup_ms"):
                if float(p[key]) > 0:
                    add(p["edition"], key, p[key], p["label"])
    output = []
    for (e, k), group in groups(measures, "edition", "work").items():
        output.append(dict(edition=e, work=k, **cat(s["ms"] for s in group)))
    dump(out / "startup.csv", output)
    return output


def metrics(data, out):
    rows = []
    if (data / "windows.csv").exists():
        for (e, k), windows in groups(read(data / "windows.csv"), "edition", "case").items():
            summary = dict(edition=e, case=k, windows=len(windows))
            for key in windows[0]:
                if key.endswith(("_mib", "_pct")) or key in ("shims", "threads"):
                    values = [float(r[key]) for r in windows if r[key]]
                    summary[key] = round(median(values), 6) if values else ""
            rows.append(summary)
    dump(out / "memory.csv", rows)
    return rows

def validate(profiles, rows, partial):
    expected = {p["label"]: p for p in planned()}
    complete = {p["label"] for p in profiles}
    require(len(complete) == len(profiles) and (complete <= set(expected) if partial else complete == set(expected)),
            "unexpected or duplicate profiles", set(expected) ^ complete)
    for p in profiles:
        plan = expected[p["label"]]
        for k in plan:
            require(str(plan[k]) == p[k], "profile mismatch", p["label"], k)
        require(p["verified"] == "True" and p["oom_kill"] == "0", "incomplete profile")
    by_label = groups(rows, "label")
    require(set(k[0] for k in by_label) <= complete, "unknown labels")
    for p in profiles:
        samples = by_label.get((p["label"],), [])
        require(len(samples) == int(p["n"]) + int(p["warmup"]), "observations", p["label"])
        measured = [s for s in samples if int(s["round"]) > 0]
        require(len(measured) == int(p["n"]), "wrong n", p["label"])
        require(all(s["edition"] == p["edition"] and s["cohort"] == p["cohort"] and s["wave"] == p["wave"]
                    and s["slot"] == p["slot"] and not s["error"] and float(s["ms"]) > 0 for s in samples),
                "metadata", p["label"])
        for block in p["blocks"].split(","):
            if block in ("probe", "resources"):
                continue
            block_rows = [s for s in measured if s["block"] == block]
            for i in range(1, int(p["rounds"]) + 1):
                got = Counter(s["work"] for s in block_rows if int(s["round"]) == i)
                if block == "boot":
                    require(got["engine-stop"] == 1 and got["lazy-cold"] + got["lazy-warm"] == 1 and sum(got.values()) == 2,
                            "boot cases", i)
                else:
                    require(got == Counter(worklist(p["edition"], block).keys()), "incomplete round", block, i)


def build(out, partial=False):
    data = out / "data"
    profiles, rows, blocks = [read(data / f"{name}.csv") for name in ("profiles", "samples", "blocks")]
    validate(profiles, rows, partial)
    excluded = {(s["label"], s["block"]) for s in blocks if int(s["compiler_count"]) > 0}
    model = {"versions": obj(ROOT / "versions.json"), "platform": obj(ROOT / "platform.json"),
             "names": NAMES, "sections": TITLES, "profiles": profiles, "goals": GOALS}
    results = defaultdict(list)
    for (cohort,), subset in groups([r for r in rows if int(r["round"]) > 0], "cohort").items():
        ops, waves, stats, comparisons = summarize(subset, excluded, cohort, partial=partial)
        results["waves"].extend(waves)
        results["summary"].extend(stats)
        results["differences"].extend(comparisons)
        # A separate single recovery check follows each dedicated resource run.
        model["recovery" if cohort == "memory" else cohort] = ops
        if cohort == "primary":
            complete = [r for r in ops if set(r["ed"]) == set(ED)]
            score = scores(complete)
            results["scores"] = model["scores"] = score
            if score:
                for s in score:
                    if s["scope"] in ("qualify", "previous"):
                        print(f"{s['scope']:9} {s['edition']:9} {s['median_under']:2}/{s['cases']} med, "
                              f"{s['p95_under']:2} p95, {s.get('stock_geomean_reduction_pct', 0):.2f}% vs stock")
    for name, records in results.items():
        dump(out / (name + ".csv"), records)
    model["starts"] = starts(data, profiles, out)
    model["memory"] = metrics(data, out)
    return model


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT.parent)
    parser.add_argument("--partial", action="store_true")
    args = parser.parse_args()
    report = build(args.out, args.partial)
    print(f"Summarized {len(report['profiles'])} profiles")
