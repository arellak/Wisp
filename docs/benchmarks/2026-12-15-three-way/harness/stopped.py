"""Private working set of the benchmark daemon while its engine is stopped."""
import sys
from resource import process, process_usage
with process(int(sys.argv[1]), "wispd.exe") as daemon:
    print(process_usage(daemon, "daemon")["daemon_mib"])
