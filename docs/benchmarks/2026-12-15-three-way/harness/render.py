"""Build the standalone, offline HTML explorer and all summary CSVs."""
import argparse
import json
from pathlib import Path
from statistics import median

from ingest import ROOT, dump, read, require
from summarize import ED, build, groups
from insights import build_insights
from tables import prior, scorecard


def dashboard(model, out, preview=False):
    data = out / "data"
    if (data / "reclaim.csv").exists():
        rows = read(data / "reclaim.csv")
        model["reclaim"] = []
        for (delay,), group in groups(rows, "delay_s").items():
            if int(delay) not in (0, 10, 30, 60, 120):
                continue
            by_edition = groups(group, "edition")
            model["reclaim"].append({"title": f"After {delay} s",
                **{e: median(float(x["total_mib"]) for x in vs) for (e,), vs in by_edition.items()}})
    for cohort in ("workflow", "repeat"):
        if not model.get(cohort):
            continue
        editions = [e for e in ED if any(e in r["ed"] for r in model[cohort])]
        editions += [e for e in ("runc", "wisp", "crun", "wisp-crun", "archive") if any(e in r["ed"] for r in model[cohort])]
        for row in model[cohort]:
            row["ed"] = {e: row["ed"][e] for e in editions if e in row["ed"]}
    def load(name):
        return (ROOT / name).read_text(encoding="utf-8-sig")
    payload = json.dumps(model, ensure_ascii=False, allow_nan=False, separators=(",", ":")).replace("<", "\\u003c")
    page = load("layout.html").replace("/*STYLE*/", load("style.css")).replace("/*JS*/", load("viewer.js")).replace("/*DATA*/", payload)
    if preview:
        page = page.replace("<body>", '<body><div style="background:#ffe5a0;text-align:center;padding:5px;font:13px system-ui">Partial data for layout verification only</div>')
    require(not any(s in page for s in ("/*JS*/", "/*STYLE*/", "/*DATA*/", "wisp-test-fast-", "Users\\", "workspaces\\")),
            "incomplete or unsanitized page")
    (out / "index.html").write_text(page, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT.parent)
    parser.add_argument("--partial", action="store_true")
    args = parser.parse_args()
    model = build(args.out, args.partial)
    build_insights(model, args.out)
    require(any(set(r["ed"]) == set(ED) for r in model.get("primary", [])), "at least one full wave is needed")
    prior(model, args.out)
    scorecard(model, args.out)
    dashboard(model, args.out, args.partial)
