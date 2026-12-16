"""Readable views of the CSV tables for Markdown-only clients."""
from statistics import median

from ingest import ROOT, dump, read, require
from schema import TITLES
from summarize import ED, RATES, reduction

HEAD = {"stock": "Stock", "shim": "Custom", "fast": "Fast CLI", "resident": "Fast resident",
        "runc": "runc", "wisp": "Wisp + runc", "crun": "crun", "wisp-crun": "Wisp + crun", "archive": "Fast archive"}


def f(x, decimals=None):
    if x is None or x == "":
        return "—"
    if decimals is None:
        decimals = 2 if float(x) < 10 else 1
    return f"{float(x):,.{decimals}f}"


def pct(n):
    return f"{float(n):+.1f}%"


def table(head, rows, left=1):
    def line(c):
        return "| " + " | ".join(str(x) for x in c) + " |"
    return "\n".join([line(head), line(["---"] * left + ["---:"] * (len(head) - left)), *[line(r) for r in rows]])


def matrix(ops, keys, editions=ED, paired=True, names=None, label="Time in ms"):
    records = {r["work"]: r for r in ops}
    def show(op, e):
        d = op["ed"].get(e)
        if d is None:
            return "—"
        v = f(d["median_ms"])
        return v + " / " + f(d["p95_ms"]) if paired else v
    names = names or {}
    return table([label] + [names.get(e, HEAD[e]) for e in editions],
                 [[names.get(w, records[w]["title"])] + [show(records[w], e) for e in editions] for w in keys])


def prior(model, out):
    original = read(ROOT / "historical.csv")
    ops = {r["work"]: r for r in model["primary"] if r["kind"] in ("primary", "additional", "targeted")}
    current = []
    for r in original:
        w = r["work"]
        if w not in ops:
            continue
        fast = ops[w]["ed"]["resident"]
        current.append({**r, "new_n": fast["n"], "new_ms": fast["median_ms"], "new_p95_ms": fast["p95_ms"],
                        "rerun_median_reduction_pct": reduction(fast["median_ms"], float(r["recheck_ms"])),
                        "rerun_p95_reduction_pct": reduction(fast["p95_ms"], float(r["recheck_p95_ms"]))})
    require(len(current) == 43, "historical cases")
    dump(out / "repeatability.csv", current)
    return current


def scorecard(model, out):
    results = model["primary"]
    def section(key):
        return [r["work"] for r in results if r["kind"] == key]
    md = ["# All measured operations", "[Results](README.md) · [Interactive comparison](index.html) · [Method](method.md)",
          "Each cell shows **median / p95 in milliseconds** unless a different unit is printed. Lower times are better. The main suite has 24 observations per cell. A dash means that the path has no corresponding operation. The [CSV](summary.csv) includes minima, quartiles, maxima, counts below 100 ms and per-call throughput.",
          "## The original 15", matrix(results, section("primary")),
          "## Nineteen additional cases", matrix(results, section("additional")),
          "The resident client reads one memory snapshot. Docker also samples for CPU rate. The resident builds time tar creation and image loading through the Fast interface, while Docker uses Buildx. Compose uses the plugin across all paths.",
          "## Nine network and volume cases", matrix(results, section("targeted")),
          "## Other command controls", matrix(results, section("extra")),
          "## Throughput including container lifecycle",
          "Rates are medians of individual rates. Higher is better. The 200 MB transfer uses decimal megabytes. Other transfers use mebibytes.",
          table(["Operation", "Unit", *[HEAD[e] for e in ED]], [
              [r["title"], r["ed"]["stock"]["rate_unit"], *[f(r["ed"][e]["median_rate"], 1) for e in ED]]
              for r in results if r["work"] in RATES], 2), matrix(results, section("rate")),
          "## Nested components",
          "The hash and file timers are reported by the program inside the container. Packing is already included in the resident build time. Do not count these components again.",
          matrix(results, section("component")),
          "## Direct Docker API",
          "The fourth column repeats the Fast API measurement in the guest with the resident client idle. All four columns use the same Python named-pipe measurement driver. Component times overlap their totals.",
          matrix(results, section("api"), names={"fast": "Fast", "resident": "Fast repeat"})]
    if model.get("task"):
        md += ["## Fast-only experiments",
               "Each case has 24 measured trials across two Fast resident profiles. The private-peer workload includes a Docker container control. These cases stay outside the main score.",
               table(["Case", "n", "Median ms", "p95 ms", "Max ms", "Under 100 ms"], [
                  [r["title"], d["n"], f(d["median_ms"]), f(d["p95_ms"]), f(d["max_ms"]), d["under_100"]]
                  for r in model["task"] for d in [r["ed"]["resident"]]])]
    for key, title, labels, note in [
        ("repeat", "Follow-up on nine slower Fast CLI p95s", ["stock", "fast"],
         "We selected these cases after the Fast CLI p95 exceeded stock by more than 5% in the main comparison. Each case has 100 measured calls in one fresh profile per path, stock first. These results leave the main scores unchanged."),
        ("workflow", "Whole workflows", ED,
         "Twenty measured runs on two ready profiles per path. The whole PowerShell sequence includes setting up arguments and checking each reply. A session creates, starts, inspects, performs three execs, stops, inspects the exit and removes the container."),
    ]:
        subset = model.get(key, [])
        if not subset:
            continue
        md += ["## " + title, note, matrix(subset, [r["work"] for r in subset], labels)]
    md += ["## Comparison with previous Fast measurements",
           "The [historical check](repeatability.csv) compares the new resident measurements with the earlier December 15 results. These older calls are outside the rerun scores. The earlier saved-task check has no equivalent on the two older engines and is tracked under Fast-only experiments."]
    (out / "operations.md").write_text("\n\n".join(md) + "\n", encoding="utf-8", newline="\n")
