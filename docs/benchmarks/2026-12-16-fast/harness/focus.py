"""Summarize the three areas from the verified Fast comparison.

Use unrounded timings. Each task contributes once to a group, regardless
of its absolute latency or number of CLI invocations.
"""
import argparse
import csv
from collections import defaultdict
from pathlib import Path
from statistics import median, geometric_mean

from areas import groups

if not __debug__:
    raise SystemExit("Run with assertions enabled")
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("report", type=Path, nargs="?", default=Path(__file__).resolve().parents[1])
args = parser.parse_args()
groups = dict(groups)
keys = [key for group in groups.values() for key in group]
assert len(set(keys)) == len(keys)
data = args.report / "data"
with (data / "cases.csv").open("r", encoding="utf-8-sig", newline="") as stream:
    cases = {row["key"]: row for row in csv.DictReader(stream)}
assert set(keys) <= cases.keys()
groups["Original 43"] = [key for key, row in cases.items() if row["group"] == "Original 43"]
assert len(groups["Original 43"]) == 43
values = defaultdict(lambda: defaultdict(list))
with (data / "samples.csv").open("r", encoding="utf-8-sig", newline="") as stream:
    for row in csv.DictReader(stream):
        key, variant, wave = row["key"], row["variant"], int(row["wave"])
        ms = float(row["ms"])
        values[key][variant, wave].append(ms)
        values[key][variant, 0].append(ms)
assert all(len(values[k][v, w]) == (6 if w else 24)
           for k in cases for v in ("before", "after") for w in range(5))

def ratio(key, wave=0):
    return median(values[key]["after", wave]) / median(values[key]["before", wave])

def change(selection, wave=0):
    return 100 * (1 - geometric_mean(ratio(k, wave) for k in selection))

for name, group in groups.items():
    selected = [k for k in group if median(values[k]["before", 0]) > 100]
    print(f"\n{name}  {len(selected)} of {len(group)} previous medians above 100 ms")
    for selection in (group, selected):
        if not selection:
            continue
        waves = [change(selection, i) for i in range(1, 5)]
        repeat = sum(max(ratio(k, i) for i in range(1, 5)) <= .95 for k in selection)
        slower = sum(min(ratio(k, i) for i in range(1, 5)) >= 1.05 for k in selection)
        new = sum(median(values[k]["after", 0]) < 100 for k in selection)
        print(f"n={len(selection)} reduction {change(selection):+.2f}%  "
              f"paired range {min(waves):+.2f}% to {max(waves):+.2f}%  "
              f"consistent faster {repeat}  slower {slower}  now under 100 ms {new}")
    if name != "Original 43":
        for key in group:
            b, a = (values[key][v, 0] for v in ("before", "after"))
            print(f"{key:40} {median(b):8.2f} {median(a):8.2f} {change([key]):+6.1f}%  "
                  f"p95 {sorted(b)[22]:8.2f} {sorted(a)[22]:8.2f}")
