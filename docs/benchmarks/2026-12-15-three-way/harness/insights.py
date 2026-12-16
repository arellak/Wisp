"""Reproducible cross-profile summaries. Each wave is an independent set of profiles."""
import math
from collections import Counter
from statistics import median, geometric_mean

from ingest import dump, read, require, round4
from summarize import CASES, ED, RATES, TESTS, band, groups, reduction, which


def distribution_across_waves(ops, scope, ref, now, field):
    subset = [r for r in ops if which(r, scope) and ref in r["ed"] and now in r["ed"]]
    if not subset:
        return None
    a = [r["ed"][ref] for r in subset]
    b = [r["ed"][now] for r in subset]
    ratios = [y[field] / x[field] for x, y in zip(a, b)]
    common = set.intersection(*(set(v["waves"]) for v in a + b))
    medians = []
    for w in sorted(common):
        per_wave = [y["waves"][w] / x["waves"][w] for x, y in zip(a, b)]
        medians.append(reduction(geometric_mean(per_wave), 1))
    bands = Counter(map(band, ratios))
    record = dict(scope=scope, reference=ref, current=now, metric=field, cases=len(subset),
                  time_ratio_geomean=round(geometric_mean(ratios), 7), geomean_reduction_pct=reduction(geometric_mean(ratios), 1),
                  typical_reduction_pct=reduction(median(ratios), 1), faster=bands["faster"],
                  close=bands["close"], slower=bands["slower"],
                  reference_sum_ms=round4(sum(x[field] for x in a)), current_sum_ms=round4(sum(x[field] for x in b)),
                  sum_reduction_pct=reduction(sum(y[field] for y in b), sum(x[field] for x in a)))
    if field == "median_ms" and medians:
        for i, reduction_pct in enumerate(medians):
            record[f"wave_{i+1}_geomean_reduction_pct"] = reduction_pct
        record["always_over_5pct_faster"] = sum(all(y["waves"][w] < 0.95 * x["waves"][w] for w in common)
                                               for x, y in zip(a, b))
        record["always_over_5pct_slower"] = sum(all(y["waves"][w] > 1.05 * x["waves"][w] for w in common)
                                               for x, y in zip(a, b))
        clean = [y["clean_median_ms"] / x["clean_median_ms"] for x, y in zip(a, b)
                 if x["clean_median_ms"] and y["clean_median_ms"]]
        record["clean_count"] = len(clean)
        record["clean_geomean_reduction_pct"] = reduction(geometric_mean(clean), 1) if clean else ""
    return record


def paired(rows, out):
    # The same profile and round contain both observations. No assumption of identical cache state.
    contrasts = [
        ("true-bridge", "true-none"), ("run-bridge", "run-none"),
        ("api-run-bridge", "api-run-none"), ("api-run-bridge-create", "api-run-none-create"),
        ("api-run-bridge-start", "api-run-none-start"), ("api-run-bridge-remove", "api-run-none-remove"),
        ("api-run-bridge-wait", "api-run-none-wait"),
        ("build-3", "build-3-offline"), ("bind_write", "volume_write"), ("bind_read", "volume_read"),
        ("docker-http", "docker-echo"), ("layers-edit", "layers-hit"), ("layers-miss", "layers-hit"),
        ("api-exec-4-same", "api-exec-4-separate"), ("api-exec-8-same", "api-exec-8-separate"),
    ]
    contrasts += [(f"api-exec-{n}-{layout}", f"api-exec-1-{layout}")
                  for n in (2, 4, 8) for layout in ("same", "separate")]
    summaries = []
    for (cohort, edition), cases in groups(rows, "cohort", "edition").items():
        by_pair = {}
        for (label, trial), block in groups(cases, "label", "round").items():
            by_pair[label, trial] = {r["work"]: float(r["ms"]) for r in block}
        for test, base in contrasts:
            pairs = [(r[test], r[base]) for r in by_pair.values() if test in r and base in r]
            if not pairs:
                continue
            gaps = [x - y for x, y in pairs]
            ratios = [x / y for x, y in pairs]
            summaries.append(dict(cohort=cohort, edition=edition, measurement=test, subtract=base, pairs=len(gaps),
                                  median_difference_ms=round(median(gaps), 6), positive=sum(d > 0 for d in gaps),
                                  median_ratio=round(median(ratios), 6)))
    dump(out / "within-profile.csv", summaries)


def time_and_disk(data, out):
    blocks = read(data / "blocks.csv")
    profiles = read(data / "profiles.csv")
    stage = []
    for (e, k), cases in groups([b for b in blocks if b["cohort"] == "primary"], "edition", "block").items():
        stage.append(dict(edition=e, block=k, profiles=len(cases), **{
            m: round4(median(float(r[m]) for r in cases)) for m in
            ("duration_s", "guest_cpu_us", "daemon_cpu_ms", "client_cpu_ms", "host_pct", "guest_mib", "peak_mib")
            if all(r[m] for r in cases)}))
    dump(out / "resources.csv", stage)
    totals = []
    for (label,), group in groups(blocks, "label").items():
        meta = next(p for p in profiles if p["label"] == label)
        if meta["cohort"] != "primary":
            continue
        def total(key):
            return sum(float(b[key]) for b in group)
        totals.append(dict(label=label, edition=meta["edition"], wave=meta["wave"],
                           guest_cpu_s=round4(total("guest_cpu_us") / 1e6), daemon_cpu_s=round4(total("daemon_cpu_ms") / 1000),
                           client_cpu_s=round4(total("client_cpu_ms") / 1000), block_seconds=round4(total("duration_s")),
                           guest_peak_mib=round4(max(float(b["peak_mib"]) for b in group)), host_pct=meta["host_pct"],
                           post_build_mib=group[-1]["guest_mib"], growth_mib=meta["growth_mib"]))
    dump(out / "suite-resources.csv", totals)
    devices = []
    for (label,), measures in groups(read(data / "devices.csv"), "label").items():
        meta = next(p for p in profiles if p["label"] == label)
        stages = {b["stage"]: b for b in measures}
        for block, first, last in [("bridge", "bridge-start", "bridge-stop"), ("fsync", "begin-writes", "end-writes")]:
            a, b = stages[first], stages[last]
            delta = lambda key: int(b[key].split()[0]) - int(a[key].split()[0])
            devices.append(dict(label=label, edition=meta["edition"], cohort=meta["cohort"], block=block,
                                **{k: delta(k) for k in ("write", "ms", "io", "discard", "discardms", "flush", "flushms", "journal")}))
    dump(out / "device-deltas.csv", devices)


def build_insights(model, out):
    data = out / "data"
    rows = [r for r in read(data / "samples.csv") if int(r["round"]) > 0]
    overview = [distribution_across_waves(model["primary"], s, ref, cur, stat)
                for s in CASES for ref, cur in TESTS for stat in ("median_ms", "p95_ms")]
    model["overview"] = [s for s in overview if s]
    dump(out / "effects.csv", model["overview"])
    paired(rows, out)
    time_and_disk(data, out)
    rates = [s for s in read(out / "summary.csv") if s["cohort"] == "primary" and s["work"] in RATES]
    dump(out / "throughput.csv", rates)
    model["resource_totals"] = read(out / "suite-resources.csv")
    if (data / "stopped.csv").exists():
        model["stopped"] = [dict(edition=e, median_mib=round4(median(float(v["private_mib"]) for v in group)), n=len(group))
                            for (e,), group in groups([s for s in read(data / "stopped.csv")
                             if s["cohort"] == "startup" and int(s["round"]) > 0], "edition").items()]
