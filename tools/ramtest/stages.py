#!/usr/bin/env python3
"""The time and peak memory of each stage of a build run by run.sh.

    stages.py name    reads name.log and name.mem in the current folder

"own" is the program's own memory, without file cache; "mapped" adds the files it has mapped.
Both are sampled once a second, so a shorter peak can be missed. A stage that runs once per
band is one row, with its total time and highest peak.
"""

import re
import sys

# `  streets: 93.1 s, peak RSS …`, `  PBF: 338473 blobs: …; 33.3 s` and, with --reuse-stages,
# `  cache: graph-1f… saved, 8.0 s`: each printed when that part ends.
STAGE = re.compile(r"  ([a-zA-Z ]+): [\d.]+ s, peak RSS")
INDEX = re.compile(r"  PBF: .*; [\d.]+ s$")
CACHE = re.compile(r"  cache: ([a-z]+)-[0-9a-f]+ (saved|reused), ([\d.]+) s$")
# Stages that print their own line only after they are saved.
SAVED_FIRST = {"admin": "admin", "graph": "routing graph", "ch": "routing CH"}


def ends_at(t, line):
    """The (time, stage) of each part that ended with this line of the log."""
    if m := STAGE.match(line):
        return [(t, m[1])]
    if INDEX.match(line):
        return [(t, "block index")]
    if m := CACHE.match(line):
        ends = [(t, f"({m[1]} {m[2]})")]
        if m[2] == "saved" and m[1] in SAVED_FIRST:
            ends.insert(0, (t - float(m[3]), SAVED_FIRST[m[1]]))
        return ends
    return []


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    name = sys.argv[1]
    with open(name + ".mem") as f:
        mem = [[float(v) for v in line.split()] for line in f]
    with open(name + ".log") as f:
        log = [line.rstrip("\n").split(" ", 1) for line in f]
    if not mem or not log:
        sys.exit(f"{name}: nothing logged")

    rows, order, start = {}, [], 0.0
    ends = [e for t, text in log for e in ends_at(float(t), text)]
    # What was running when the log ends: the reports, or the stage that failed.
    ends.append((float(log[-1][0]), "(after the last)"))
    for end, stage in ends:
        if stage not in rows:
            rows[stage] = [0.0, 0.0, 0.0]
            order.append(stage)
        r = rows[stage]
        r[0] += end - start
        for t, own, _, mapped, _ in mem:
            if start <= t <= end:
                r[1] = max(r[1], own)
                r[2] = max(r[2], own + mapped)
        start = end

    print(f"{'stage':<24}{'s':>8}{'own GiB':>10}{'mapped GiB':>12}")
    for stage in order:
        s, own, mapped = rows[stage]
        print(f"{stage:<24}{s:>8.1f}{own / 1024:>10.1f}{mapped / 1024:>12.1f}")
    own = max(m[1] for m in mem)
    mapped = max(m[1] + m[3] for m in mem)
    print(f"{'whole run':<24}{start:>8.1f}{own / 1024:>10.1f}{mapped / 1024:>12.1f}")
    print(f"highest total with file cache: {mem[-1][4] / 1024:.1f} GiB")
    print(log[-1][1])


main()
