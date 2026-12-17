"""Rotate Linux FUSE builds on 1200 4 KiB writes with a final fsync per file."""

import argparse
import csv
import itertools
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
    args = parser.parse_args()
    if not __debug__ or args.rounds < 1:
        parser.error("enable assertions and use a positive round count")
    builds = {
        "v0.6.4": args.original.resolve(),
        "fix8.7": args.baseline.resolve(),
        "fix8.8": args.candidate.resolve(),
    }
    here = Path(__file__).parent
    run = runpy.run_path(str(here / "bench-write-versions.py"))["run"]
    bench = runpy.run_path(str(here / "bench-write-batch.py"))["bench"]
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(["round", "writers", "variant", "total_ms", "p95_us", "transactions"])
    members = ("fix8.7", "fix8.8")
    orders = list(itertools.permutations(members if args.single_only else builds))
    threads = (1,) if args.single_only else (1, 4, 8)
    for r in range(args.rounds):
        for i, n in enumerate(threads):
            for label in orders[(r + i) % len(orders)]:
                original = label == "v0.6.4"
                row = run(builds[label], original, [], n, 4096, 1200, 0,
                          batch_stats=not original)
                out.writerow([r + 1, n, label, *row[:2], "" if original else row[2]])
                sys.stdout.flush()
        # Only the two patched builds support joining a live workspace.
        if args.single_only:
            continue
        for label in reversed(members) if r % 2 else members:
            row = bench(builds[label], 3, True, True, False)
            out.writerow([r + 1, "3members", label, *row])
            sys.stdout.flush()


if __name__ == "__main__":
    main()
