"""Assemble the previous comparison's workload scripts and this run's additions in a fresh directory."""
import argparse
import shutil
from pathlib import Path

here = Path(__file__).resolve().parent
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("work", type=Path)
parser.add_argument("--archive-control", action="store_true", help="include the separate same-engine experiment")
parser.add_argument("--shared", type=Path, default=here.parents[1] / "2026-12-15-three-way" / "harness")
args = parser.parse_args()
work = args.work
shared = args.shared
work.mkdir(parents=True, exist_ok=False)

common = ("api.py", "measure.ps1", "service.ps1", "core.ps1", "parallel.ps1", "services.ps1",
          "network.ps1", "compose.ps1", "ioextra.ps1", "http.ps1", "transfer.ps1", "builds.ps1",
          "layers.ps1", "workflow.ps1", "persistence.ps1", "tasks.ps1", "peers.ps1", "cycle.ps1")
added = ("natural", "copyfile", "requests", "livecase", "communication", "ports", "ioarchive")
if args.archive_control:
    added += ("crossover",)
for name in common:
    shutil.copyfile(shared/name, work/name)
for name in added:
    shutil.copyfile(here/(name+".ps1"), work/(name+".ps1"))
shutil.copyfile(here/"run.py", work/"run.py")

# Share the registration, readiness and teardown guards with the previous suite.
# Take all versioned inputs from each frozen edition including the shell module.
lab = (shared / "lab.ps1").read_text(encoding="utf-8-sig")
def replace(old, new):
    global lab
    if lab.count(old) != 1:
        raise ValueError(f"Unexpected version of the shared harness at {old!r}")
    lab = lab.replace(old,new)

replace("ValidateSet('stock','shim','fast','resident','archive','runc','wisp','crun','wisp-crun')",
        "ValidateSet('resident')")
replace("'resources','tasks','peers','cycle','probe','persistence','boot','idle','workflow','repeat'",
        "'tasks','peers','cycle','persistence','workflow'," + ",".join(repr(x) for x in added))
replace("SetEnvironmentVariable($key,$null,'Process')", "SetEnvironmentVariable($key,[NullString]::Value,'Process')")
replace("Join-Path $PSScriptRoot 'versions.json'", "Join-Path $editionDir 'versions.json'")
replace("$modulePath=Join-Path $root ", "$modulePath=Join-Path $editionDir ")
(work/"lab.ps1").write_text(lab, encoding="utf-8", newline="\n")
print("Prepared",work)
