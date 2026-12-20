"""Recompute the CSV and the numbers in the offline Wisp report from normalized observations."""
import argparse
import csv
import json
import math
import statistics
from collections import defaultdict
from io import StringIO
from pathlib import Path

from areas import groups

if not __debug__:
    raise SystemExit("Run with assertions enabled")
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("report", type=Path, help="directory containing data/ and index.html")
parser.add_argument("--template", type=Path, help="generate report files from the supplied template")
args = parser.parse_args()
root = args.report
median = statistics.median

def read(name):
    with (root / "data" / (name + ".csv")).open(encoding="utf-8-sig", newline="") as stream:
        return list(csv.DictReader(stream))

def p95(values):
    return sorted(values)[math.ceil(.95 * len(values)) - 1]

def reduction(b, a):
    return (1 - a/b) * 100

cases = read("cases")
profiles = read("profiles")
assert len(cases) == len({row["key"] for row in cases}) == 144
assert len(profiles) == 8
order = dict()
for row in profiles:
    wave, variant = int(row["wave"]), row["variant"]
    assert row["compiler_samples"] == row["oom"] == "0" and int(row["persisted"]) >= 9
    assert row["order"] == ("1" if (wave in [1,4]) == (variant == "before") else "2")
    order[wave,variant] = row["order"]
for variant in ["before","after"]:
    for field in ("shim", "bundle"):
        assert len({r[field] for r in profiles if r["variant"] == variant}) == 1

observations = defaultdict(dict)
for sample in read("samples"):
    wave, variant = int(sample["wave"]), sample["variant"]
    assert sample["order"] == order[wave,variant]
    key = sample["key"]
    position = (wave, int(sample["round"]))
    group = observations[key,variant]
    assert 0 < float(sample["ms"]) < math.inf and position not in group
    group[position] = float(sample["ms"])
positions = [(w,i) for w in range(1,5) for i in range(1,7)]
assert len(observations) == 2*len(cases)
assert all(sorted(x) == positions for x in observations.values())
rows, summary = [], []
for case in cases:
    key = case["key"]
    b, a = [[obs[p] for p in positions] for obs in (observations[key,"before"], observations[key,"after"])]
    wave = [reduction(median(b[j:j+6]), median(a[j:j+6])) for j in range(0,24,6)]
    area = next((name for name, keys in groups.items() if key in keys), "")
    rows.append(dict(**case, unit="ms", b=b, a=a, wave=wave, area=area))
    summary.append(dict(**case, n=len(a),
        before_ms=median(b), after_ms=median(a), saved_ms=median(b)-median(a),
        reduction_pct=reduction(median(b),median(a)), before_p95_ms=p95(b), after_p95_ms=p95(a),
        before_under_100=sum(t<100 for t in b), after_under_100=sum(t<100 for t in a),
        **{f"wave_{i+1}_pct":v for i,v in enumerate(wave)},
        consistent="faster" if min(wave)>=5 else "slower" if max(wave)<=-5 else "mixed"))
original = [r for r in summary if r["group"] == "Original 43"]
assert len(original) == 43
print(len(cases), "cases", sum(len(x) for x in observations.values()), "verified measurements")
for stat in ("ms","p95_ms"):
    print(stat, "under 100", *[sum(r[v+"_"+stat] < 100 for r in original) for v in ("before","after")])
for group in [original, [r for r in original if r["before_ms"] > 100]]:
    print("original", len(group), "geometric mean time reduction", round(100*(1-statistics.geometric_mean(
        r["after_ms"]/r["before_ms"] for r in group)),2), "%")
    print("repeatable faster/slower", *[sum(r["consistent"]==kind for r in group) for kind in ("faster","slower")])
body = dict(
    before="Fast from the three-version comparison", after="Fast with this round of improvements",
    subtitle="Persistent WSL disk · 4 matched profile pairs · 24 measurements per case and build",
    notes=[
        "Both versions use the resident PowerShell client with the same Moby, crun, nftables and isolated networking. They run in separate, disposable WSL profiles on the same PC. No compiler was sampled during these runs.",
        "The original 43 are the operations that exceeded 100 ms on stock Wisp in the previous study. The filter for earlier medians over 100 ms uses this run’s previous Fast measurements. The score always uses the same original 43.",
        "Each pair runs six measured rounds after warm-up. Previous Fast ran first in pairs 1 and 4. The order was reversed in pairs 2 and 3. P95 is the second slowest of the 24 samples. Thresholds use unrounded times.",
        "Positive percentages mean less time. Matched profile reductions compare each pair’s medians. The CSV marks a change as consistent when it reaches at least 5% in the same direction in all four pairs. Four pairs support a practical comparison but give limited statistical precision.",
        "Directory builds include discovery and packing. The three-step archive and 64 MiB layer cases include tar creation. The 16 MiB upload starts from a prepared tar. Only the supplied local Alpine image is available.",
        "Complete container sessions include removal. Task controls use a different execution model and do not count toward the Docker score. Loopback port checks and DNS run inside the private guest network.",
    ],
    areas=list(groups), rows=rows,
)

buf = StringIO()
writer = csv.DictWriter(buf, fieldnames=summary[0].keys(), lineterminator="\n")
writer.writeheader()
for row in summary:
    writer.writerow({k:round(v,7) if type(v) is float else v for k,v in row.items()})
summary_file = root / "summary.csv"
page = root / "index.html"
data = json.dumps(body, separators=(",", ":"), ensure_ascii=True, allow_nan=False).replace("<", "\\u003c")
placeholder = "__WISP_RESULTS__"
if args.template:
    source = args.template.read_text(encoding="utf8")
    assert source.count(placeholder) == 1
    page.write_text(source.replace(placeholder,data), encoding="utf8", newline="\n")
    summary_file.write_text(buf.getvalue(), encoding="utf8", newline="\n")
else:
    assert summary_file.read_text(encoding="utf8") == buf.getvalue()
    source = page.read_text(encoding="utf8")
    original_data = source.split('<script type="application/json" id="data">',1)[1].split('</script>',1)[0]
    assert json.loads(original_data) == body
    print("Verified the CSV and all embedded report data")
