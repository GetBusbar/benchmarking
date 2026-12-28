#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 Busbar Inc and contributors
#
# RE-DERIVE THE ADDED-LATENCY FIGURES FROM THE TWO LEGS THEY ARE A DIFFERENCE OF.
#
# WHY THIS EXISTS. Two engine bugs were found in one night, and BOTH were found the same way: a second
# implementation of one rule disagreeing with the first. The frontier's tie-break surfaced because
# Python's `max` and Rust's `max_by` break ties at opposite ends. The NaN-sort corruption surfaced
# because I went looking for the same class afterwards. Neither was caught by a test.
#
# That makes the discovery mechanism luck plus a habit, not coverage - and it means ANY published
# quantity computed by exactly one piece of code, with no independent re-derivation, is unaudited in
# precisely the way those two were. The frontier is now re-derived three independent ways. Added
# latency was re-derived zero ways. This is the second way.
#
# WHAT CAN AND CANNOT BE CHECKED, stated plainly, because the limit is the point:
#
#   CAN:    `added_latency_p*_us` is a DIFFERENCE of two published numbers - the gateway leg and the
#           direct-to-mock leg at concurrency 1. Both operands ride in the artifact, so the subtraction
#           is fully checkable, and a published difference that disagrees with its own operands is a
#           defect no other tool here would notice.
#
#   CANNOT: the two operands are themselves percentiles over raw per-request latencies, and those
#           samples are NOT published. So this verifies the ARITHMETIC, never the percentiles. If
#           `percentile()` were wrong, both legs would be wrong consistently and this would pass. That
#           is a real limit and it is reported rather than papered over - see the closing note, which
#           prints it every run so nobody mistakes a pass here for a fully audited figure.
#
# The streaming TTFT figures CANNOT be re-derived here at all. `ttft_gw_samples` /
# `ttft_direct_samples` are sample COUNTS (`Measurement<i64>` in record.rs CellStream - the weight behind
# each percentile), not the samples themselves, and neither leg's TTFT percentile is published. The tool
# says so every run, with the number of cells it applies to, rather than silently skipping, because a
# checker that quietly finds nothing looks exactly like a clean bill of health.

import json
import os
import sys

# Anchored to this file, not the caller's cwd (bench-audit.py's ledger TOOL-03): a cwd-relative glob
# run from anywhere but the repo root found zero snapshots and printed PASS.
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "lib"))
from published_snapshots import every_cell, published_snapshots  # noqa: E402


def num(v):
    """A published Measurement is a bare number or null. Absence is None, never 0. A JSON bool is not a
    number (Python's `True` would read as 1)."""
    if isinstance(v, dict):
        v = v.get("value")
    return v if isinstance(v, (int, float)) and not isinstance(v, bool) else None


def check(path, owns=every_cell):
    d = json.load(open(path))
    gw = d.get("gateway", "?")
    problems, checked, unverifiable = [], 0, 0
    ttft_published = 0
    for eg, up in ((d.get("matrix") or {}).get("upstreams") or {}).items():
        for ing, cell in (up.get("cells") or {}).items():
            if cell.get("served") is not True or not owns(ing, eg):
                continue
            at = f"{gw} {ing}>{eg}"
            perf = cell.get("perf") or {}
            st = cell.get("stream") or {}
            if num(st.get("added_ttft_p50_us")) is not None or num(st.get("added_ttft_p99_us")) is not None:
                ttft_published += 1
            gw_leg = num(perf.get("gateway_c1_p99_us"))
            direct = num(perf.get("direct_c1_p99_us"))
            added = num(perf.get("added_latency_p99_us"))

            # A cell may legitimately withhold all three (egress re-verification proved the gateway did
            # not translate, so every number there describes a different wire). Absent-together is fine;
            # a difference present without its operands is not - it would be a number nothing can check.
            if added is None:
                continue
            if gw_leg is None or direct is None:
                unverifiable += 1
                problems.append(
                    f"{at}: publishes added_latency_p99_us={added} but not both legs it is a difference "
                    f"of (gateway_c1_p99={gw_leg}, direct_c1_p99={direct}) - the figure cannot be "
                    f"re-derived by anyone, which is the condition this tool exists to prevent"
                )
                continue
            checked += 1
            mine = gw_leg - direct
            if abs(mine - added) > 1:
                problems.append(
                    f"{at}: published added_latency_p99_us={added} but its own legs give "
                    f"{gw_leg} - {direct} = {mine}"
                )
            # A NEGATIVE difference would mean the gateway beat the direct leg, which is not a
            # measurement of overhead - it is the two legs having been taken under conditions that are
            # not comparable. charts.py refuses to plot one; nothing checked the artifact for it.
            if mine < 0:
                problems.append(
                    f"{at}: the gateway leg ({gw_leg}us) is FASTER than direct-to-mock ({direct}us), so "
                    f"'added latency' is negative - the two legs are not comparable and the difference "
                    f"is not overhead"
                )
            # NO p50<=p99 CHECK, AND THE ONE REMOVED FROM HERE WAS UNSOUND FOR THE SAME REASON AS ITS
            # TWIN IN audit-every-metric.py - which is the point worth recording, because the two were
            # written in one sitting and the second was missed when the first was found.
            #
            # It read "p50 must not exceed p99 from the same distribution. Cheap, and it catches a
            # swap." Both added_latency figures are DIFFERENCES (gateway leg minus direct leg), not one
            # distribution, and a difference does not inherit monotonicity: constant gateway overhead
            # under a stretching direct baseline is smaller at p99 than at p50 with nothing out of
            # order. The sibling rule fired on agentgateway in the 2026-07-30 field run (added_gap
            # p50=4us vs p99=3us); this one had simply not been unlucky yet.
            #
            # Catching a SWAP was a fair motive, but it cannot be done from the differences alone, and
            # the swap it would catch is indistinguishable from a legitimate reading. What this tool
            # does prove - that each added figure equals the difference of its own published legs - is
            # the statement that is actually true of these numbers, and it stays.
    return gw, checked, unverifiable, ttft_published, problems


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("-")]
    if args:
        paths, missing = [(a, every_cell) for a in args], []
    else:
        paths, missing = published_snapshots(HERE)
    total = unver = ttft = 0
    allp = [f"site/data.json publishes {name} but it is not in results/snapshots - not checked"
            for name in missing]
    skipped = []
    for p, owns in paths:
        try:
            gw, n, u, t, probs = check(p, owns)
        except Exception as e:
            # A snapshot mid-write during a live run is not a defect in the DATA - but it was not
            # checked, so it can never be part of a PASS. Re-run once the write lands.
            print(f"  SKIP {p}: {e}")
            skipped.append(p)
            continue
        total += n
        unver += u
        ttft += t
        allp += probs
        if n or u:
            print(f"{gw:16s} {n} added-latency figure(s) re-derived from their own legs"
                  + (f"  <-- {len(probs)} PROBLEM(S)" if probs else ""))
    print(f"\n{'=' * 78}")
    print(f"re-derived {total} added-latency figure(s) from the two legs each is a difference of")
    if unver:
        print(f"{unver} figure(s) published WITHOUT both legs - unverifiable by anyone")
    print(
        f"{ttft} cell(s) publish added-TTFT percentiles; ttft_*_samples are sample COUNTS and neither "
        f"leg's TTFT percentile is published, so none of those are re-derivable here"
    )
    # PRINTED EVERY RUN, PASS OR FAIL. A pass here means the subtraction is right - not that the
    # percentiles feeding it are. Saying so on every run is the difference between a known limit and a
    # false sense of coverage.
    print(
        "LIMIT: this verifies the ARITHMETIC of a difference, not the percentiles it subtracts. The raw\n"
        "       per-request latencies behind gateway_c1_p99_us and direct_c1_p99_us are not published, so\n"
        "       a systematic error in percentile() would move both legs together and pass this check."
    )
    for x in allp:
        print(f"  PROBLEM: {x}")
    if skipped:
        print(f"\nFAIL: {len(skipped)} snapshot(s) could not be checked at all - a PASS cannot cover "
              f"data nobody examined" + (f"; plus {len(allp)} problem(s)" if allp else ""))
        return 1
    if allp:
        print(f"\nFAIL: {len(allp)} problem(s)")
        return 1
    if not paths:
        print("\nSKIP: no snapshots present (empty board) - nothing published, nothing to re-derive")
        return 0
    if not total:
        # A board of TTFT figures alone holds nothing this tool can check, which is no defect.
        print("\nNOT A PASS: no published added-latency figure was re-derived")
        return 0 if ttft else 1
    print("\nPASS: every added-latency figure equals the difference of its own published legs")
    return 0


if __name__ == "__main__":
    sys.exit(main())
