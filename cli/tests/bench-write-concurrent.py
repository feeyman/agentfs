"""Rotate Linux FUSE builds on 1200 4 KiB writes with a final fsync per file."""

import argparse
import csv
import itertools
import os
import subprocess
import runpy
import sys
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("original", type=Path)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--rounds", type=int, default=18)
    parser.add_argument("--single-only", action="store_true",
                        help="alternate the two patched builds with a single writer")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--patched-only", action="store_true",
                       help="all three binaries support precise events, batching and join")
    modes.add_argument("--wal-ab", action="store_true",
                        help="alternate WAL hints off/on using only the candidate")
    args = parser.parse_args()
    if not __debug__ or args.rounds < 1:
        parser.error("enable assertions and use a positive round count")

    def version(exe):
        name = subprocess.check_output([exe, "--version"], text=True).strip()
        return name.split()[-1].split("-")[-1]

    original = args.original.resolve()
    baseline = args.baseline.resolve()
    candidate = args.candidate.resolve()
    if args.wal_ab:
        builds = {"off": candidate, "on": candidate}
    else:
        builds = {version(original): original, version(baseline): baseline,
                  version(candidate): candidate}
        if len(builds) != 3:
            parser.error("expected three distinct release versions")
    members = tuple(label for label in builds if args.wal_ab or args.patched_only or builds[label] != original)

    def select(label):
        if args.wal_ab:
            os.environ["AGENTFS_WAL_WRITEBACK"] = "0" if label == "off" else "1"
        else:
            os.environ.pop("AGENTFS_WAL_WRITEBACK", None)
        return builds[label]

    here = Path(__file__).parent
    run = runpy.run_path(str(here / "bench-write-versions.py"))["run"]
    bench = runpy.run_path(str(here / "bench-write-batch.py"))["bench"]
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(["round", "writers", "variant", "total_ms", "p95_us", "transactions"])
    orders = list(itertools.permutations(members if args.single_only else builds))
    threads = (1,) if args.single_only else (1, 4, 8)
    for r in range(args.rounds):
        for i, n in enumerate(threads):
            for label in orders[(r + i) % len(orders)]:
                stock = label not in members
                row = run(select(label), stock, [], n, 4096, 1200, 0,
                          batch_stats=not stock)
                out.writerow([r + 1, n, label, *row[:2], "" if stock else row[2]])
                sys.stdout.flush()
        if args.single_only:
            continue
        # Rotate all eligible builds, including the first in --patched-only mode.
        member_order = orders[r % len(orders)] if args.patched_only else members[::(-1 if r % 2 else 1)]
        for label in member_order:
            row = bench(select(label), 3, True, True, False)
            out.writerow([r + 1, "3members", label, *row])
            sys.stdout.flush()


if __name__ == "__main__":
    main()
