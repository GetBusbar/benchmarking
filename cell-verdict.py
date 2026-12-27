#!/usr/bin/env python3
"""Per-cell live verdict: compare a running gateway's partial snapshot to a baseline, cell by cell.

Emits one verdict line per newly-measured cell (throughput headline = frontier RPS at the 10ms p99
bound), so an operator watching a 36-cell grid sees each result as it lands.

Numbering is append-only, persisted in --state as reported "ingress>egress" keys: a cell is
numbered once, on first sight, and never renumbered even if later cells complete out of order.
Re-run against the same --state to get only what's new.

  cell-verdict.py --baseline <snap.json> --new <partial.json> --state <state.json> [--count-only]

A cell counts as "measured" once it has a frontier RPS at the 10ms p99 bound; latency rides along
as corroboration. A served cell without that reading is reported once as "unmeasured", with its reason.

Exits non-zero, with a message, when the baseline or the state cannot be read.
"""
import argparse
import json
import os
import sys

BOUND_US = 10_000          # headline: frontier rung whose p99 bound is 10ms
SAME_BAND_PCT = 3.0        # |delta| < this -> "same"; else better/worse (throughput, higher better)


def load(path):
    try:
        with open(path) as f:
            return json.load(f)
    except Exception:
        return None


def load_baseline(path):
    """The baseline snapshot. An unreadable one is an error: read as empty, it would make every cell "new"."""
    try:
        with open(path) as f:
            doc = json.load(f)
    except (OSError, ValueError) as e:
        raise SystemExit(f"cell-verdict: cannot read baseline {path}: {e}")
    if not isinstance(doc, dict):
        raise SystemExit(f"cell-verdict: baseline {path} is not a snapshot")
    return doc


def load_state(path):
    """The cells already reported; empty only when no state has been written yet."""
    try:
        with open(path) as f:
            state = json.load(f)
    except FileNotFoundError:
        return []
    except (OSError, ValueError) as e:
        raise SystemExit(f"cell-verdict: cannot read state {path}: {e} - delete it to report every cell again")
    if not isinstance(state, list):
        raise SystemExit(f"cell-verdict: state {path} is not a list of cells - delete it to report every cell again")
    return state


def cells_in_order(doc):
    """Yield (ingress, egress, cell) in the snapshot's own upstream/ingress insertion order."""
    if not doc:
        return
    ups = (doc.get("matrix") or {}).get("upstreams") or {}
    for egress, u in ups.items():
        for ingress, cell in ((u or {}).get("cells") or {}).items():
            yield ingress, egress, cell


def frontier_rps(cell, bound_us=BOUND_US):
    if not cell:
        return None
    for r in ((cell.get("perf") or {}).get("frontier") or []):
        if r.get("p99_bound_us") == bound_us:
            return r.get("rps")
    return None


def perf_num(cell, field):
    return ((cell or {}).get("perf") or {}).get(field)


def why_unmeasured(cell):
    entry = (cell.get("absences") or {}).get(f"perf.frontier.{BOUND_US // 1000}ms.rps") or {}
    return ": ".join(x for x in (entry.get("reason"), entry.get("detail")) if x) or "no reason recorded"


def cell_map(doc):
    return {f"{ing}>{eg}": c for ing, eg, c in cells_in_order(doc)}


def measured_keys_in_order(doc):
    """Keys of cells that have a headline frontier RPS, in snapshot order."""
    out = []
    for ing, eg, c in cells_in_order(doc):
        if frontier_rps(c) is not None:
            out.append(f"{ing}>{eg}")
    return out


def finished_keys_in_order(doc):
    """Keys of served cells, in snapshot order. The engine writes a cell only once it is finished."""
    return [f"{ing}>{eg}" for ing, eg, c in cells_in_order(doc)
            if (c or {}).get("served") is True or frontier_rps(c) is not None]


def verdict_of(old_rps, new_rps):
    if new_rps is None:
        return "unmeasured", None
    if old_rps is None or old_rps == 0:
        return "new", None
    pct = (new_rps - old_rps) / old_rps * 100.0
    if abs(pct) < SAME_BAND_PCT:
        return "same", pct
    return ("better" if pct > 0 else "worse"), pct


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--new", required=True)
    ap.add_argument("--state", required=True)
    ap.add_argument("--count-only", action="store_true")
    a = ap.parse_args()

    new_doc = load(a.new)
    measured = measured_keys_in_order(new_doc) if new_doc else []
    if a.count_only:
        print(len(measured))
        return

    base = cell_map(load_baseline(a.baseline))
    newm = cell_map(new_doc)

    reported = load_state(a.state)
    reported_set = set(reported)

    finished = finished_keys_in_order(new_doc)
    fresh = [k for k in finished if k not in reported_set]
    for k in fresh:
        idx = len(reported) + 1
        oc, nc = base.get(k), newm.get(k)
        o_rps, n_rps = frontier_rps(oc), frontier_rps(nc)
        v, pct = verdict_of(o_rps, n_rps)
        o_lat, n_lat = perf_num(oc, "added_latency_p50_us"), perf_num(nc, "added_latency_p50_us")
        o_cpu, n_cpu = perf_num(oc, "cpu_us_per_request"), perf_num(nc, "cpu_us_per_request")

        def r(x):
            return f"{x:,.0f}" if isinstance(x, (int, float)) else "n/a"

        pcts = f" ({pct:+.1f}%)" if pct is not None else ""
        if n_rps is None:
            pcts = f" ({why_unmeasured(nc)})"
        lat = ""
        if o_lat is not None or n_lat is not None:
            lat = f"; added-lat p50 {r(o_lat)}->{r(n_lat)}us"
        cpu = ""
        if o_cpu is not None or n_cpu is not None:
            cpu = f"; cpu {r(o_cpu)}->{r(n_cpu)}us/req"
        # Human relay line (the operator copies this to the user verbatim).
        print(f"RELAY: cell {idx} ({k}): {v} - RPS@10ms was {r(o_rps)} now {r(n_rps)}{pcts}{lat}{cpu}")
        reported.append(k)

    tmp = a.state + ".writing"
    with open(tmp, "w") as f:
        json.dump(reported, f)
    os.replace(tmp, a.state)

    # Machine tail so the caller knows counts without reparsing.
    print(f"COUNT: measured={len(measured)} unmeasured={len(finished) - len(measured)} "
          f"reported={len(reported)} new={len(fresh)}")


if __name__ == "__main__":
    main()
