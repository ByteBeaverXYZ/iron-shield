"""Print median measurements for one runtime.py JSONL file as Markdown."""
from collections import defaultdict
import json
from statistics import median
import sys


def report(lines):
    runs = defaultdict(list)
    for line in lines:
        row = json.loads(line)
        runs[row["mode"], row["binary"]].append(row)
    print("| Workload | Build | Runs | CPU ms | Steady % of core | RSS MiB | GET p95 ms |")
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: |")
    for (mode, binary), group in sorted(runs.items()):
        values = [mode, binary.split("/")[-1], str(len(group))]
        for key in ("cpu_ms", "steady_core_pct", "rss_mib", "p95_ms"):
            values.append(str(round(median(row[key] for row in group), 3)) if key in group[0] else "—")
        print("| " + " | ".join(values) + " |")


if __name__ == "__main__":
    report(sys.stdin)
