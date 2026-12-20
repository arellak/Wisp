"""Check the supplementary 16 MiB archive experiment, separate from the main suite."""
import argparse
import csv
import json
from pathlib import Path
from statistics import median, mean

if not __debug__:
    raise SystemExit("Run with assertions enabled")
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("report", type=Path, nargs="?", default=Path(__file__).resolve().parents[1])
parser.add_argument("--collect", type=Path, help="directory of private profile results to collect")
args = parser.parse_args()
data = args.report / "data"
target = data / "archive-clients.csv"
engines = (("before",1), ("after",1), ("after",2), ("before",2))

def load(f):
    with f.open(encoding="utf-8-sig", newline="") as s:
        return list(csv.DictReader(s))

if args.collect:
    artifacts = json.loads((data / "artifacts.json").read_text(encoding="utf-8-sig"))
    collected = []
    for i, (engine, seed) in enumerate(engines,1):
        variant = "before" if engine == "before" else "round2"
        name = f"cross-x-{variant}-{seed}"
        folder = args.collect / name
        info = json.loads((folder/"verified.json").read_text(encoding="utf-8-sig"))
        setup = json.loads((folder/"setup.json").read_text(encoding="utf-8-sig"))
        assert info["label"] == name and info["verified"] and info["seed"] == seed
        assert info["compiler_samples"] == 0 and info["measurements"] == 24
        assert setup["bundle"] == artifacts[engine]["files"]["wisp-distro.tar.gz"]
        assert setup["shim"] == artifacts[engine]["shim"]
        for row in load(folder/"crossover/cross.csv"):
            if int(row["round"]) > 0:
                collected.append(dict(profile=i,engine=engine,seed=seed,**row))
    with target.open("w",encoding="utf-8",newline="") as s:
        writer = csv.DictWriter(s,fieldnames=collected[0].keys(),lineterminator="\n")
        writer.writeheader()
        writer.writerows(collected)

samples = load(target)
assert len(samples) == 96
def stats(label, rows):
    pairs = [[float(r["elapsed_ms"]) for r in rows if r["client"] == v] for v in ("before","after")]
    old, new = pairs
    assert len(old) == len(new)
    print(f"| {label} | {len(old)} | {median(old):,.1f} | {median(new):,.1f} | {100*(1-median(new)/median(old)):+.1f}% |")

print("| Engine | Trials per client | Previous client | Current client | Saved |")
print("| --- | ---: | ---: | ---: | ---: |")
for i, (engine, seed) in enumerate(engines,1):
    rows = [r for r in samples if int(r["profile"]) == i]
    assert len(rows) == 24
    seen = set()
    for r in rows:
        number, pos = int(r["round"]), int(r["position"])
        assert r["engine"] == engine and int(r["seed"]) == seed
        assert 1 <= number <= 12 and pos in (1,2) and (number,pos) not in seen
        assert r["client"] == ("before" if (number+seed)%2 == (pos%2) else "after")
        assert 0 < float(r["elapsed_ms"]) < 60000 and float(r["cpu_ms"]) >= 0
        seen.add((number,pos))
    stats(("Previous" if engine=="before" else "Current") + f", profile {i}", rows)
stats("All",samples)
for client in ("before","after"):
    cpu = [float(r["cpu_ms"]) for r in samples if r["client"]==client]
    print(f"Mean {client} client CPU {mean(cpu):.2f} ms")
