"""Replay a single planned profile. Only runs when given a label and explicit workspace paths."""
from argparse import ArgumentParser
from pathlib import Path
import subprocess
import sys
from ingest import ROOT, planned

def main():
    plan = {row["label"]: row for row in planned()}
    cli = ArgumentParser(description=__doc__)
    cli.add_argument("--label", help="One exact label from matrix.json. Omit to list without running anything.")
    for name in ("stock", "shim", "fast", "results"):
        cli.add_argument("--" + name, type=Path)
    args = cli.parse_args()
    if not args.label:
        for label, item in plan.items():
            print(label, item["blocks"], item["firewall"])
        return
    if args.label not in plan:
        cli.error("Choose an existing measurement label from the list")
    job = plan[args.label]
    edition = job["edition"]
    root = args.stock if edition == "stock" else args.shim if edition == "shim" else args.fast
    if not root or not args.fast or not args.results:
        cli.error("Specify the relevant edition root, --fast and a separate --results directory")
    if (args.results / args.label).exists():
        cli.error("Refusing to overwrite an existing profile")
    cmd = [sys.executable, "-B", str(ROOT / "run.py"), "--edition-root", str(root.resolve(strict=True)),
           "--fast-root", str(args.fast.resolve(strict=True)), "--results", str(args.results.resolve())]
    for key in ("label", "edition", "blocks", "rounds", "reopens", "seconds", "seed", "firewall"):
        cmd += ["--" + key, str(job[key])]
    subprocess.run(cmd, check=True)

if __name__ == "__main__":
    main()
