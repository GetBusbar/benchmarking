#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 Busbar Inc and contributors
#
# Coverage siblings to bench-dashboard_test.py: the dashboard is the operator's only view of 13
# boxes billing by the hour, so every number it prints has a way to be wrong that costs money.
# Pinned here: the fail-CLOSED served-cell counter (the "10/8 served, ETA zero" regression), the
# phantom-gateway filter on fanout logs, the midnight-crossing elapsed clock, the phase-weighted
# early ETA, and the hms/phase-fraction helpers' documented boundaries.
#
#   python3 bench-dashboard_coverage_test.py
import importlib.util
import json
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
_SPEC = importlib.util.spec_from_file_location("bench_dashboard", os.path.join(HERE, "bench-dashboard.py"))
bd = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(bd)

_fail = 0


def check(name, got, want):
    global _fail
    if got == want:
        print(f"ok   - {name}")
    else:
        print(f"FAIL - {name}: got {got!r}, want {want!r}")
        _fail = 1


# ── hms: the one formatter every duration goes through ───────────────────────────────────────────
check("hms: None is '-' (no estimate is not zero minutes)", bd.hms(None), "-")
check("hms: negative is '-' (a clock running backwards is not an ETA)", bd.hms(-1), "-")
check("hms: zero is 0m00s, a real 'finishing now', never '-'", bd.hms(0), "0m00s")
check("hms: under an hour is m/s", bd.hms(3599), "59m59s")
check("hms: an hour turns h/m", bd.hms(3600), "1h00m")
check("hms: hours drop the seconds", bd.hms(7325), "2h02m")

# ── cell_fraction_done: the early-ETA prior ──────────────────────────────────────────────────────
check("phase fraction: unknown phase contributes nothing", bd.cell_fraction_done(None), 0.0)
check("phase fraction: an unrecognised phase name contributes nothing (fail-closed)",
      bd.cell_fraction_done("warp_drive"), 0.0)
check("phase fraction: the FIRST phase means the cell has just begun",
      bd.cell_fraction_done(bd.PHASE_ORDER[0]), 0.0)
# The fractions are cumulative in engine order and never reach past the whole cell.
prev = -1.0
monotone = True
for name in bd.PHASE_ORDER:
    f = bd.cell_fraction_done(name)
    if f < prev:
        monotone = False
    prev = f
check("phase fraction: cumulative along the engine's own phase order", monotone, True)
check("phase fraction: the last phase starts inside the cell, not past it",
      0.0 < bd.cell_fraction_done(bd.PHASE_ORDER[-1]) < 1.0, True)
check("phase fraction: the declared weights sum to ~1 (they are shares of one cell)",
      abs(sum(bd.PHASE_COST.values()) - 1.0) < 0.01, True)

# ── parse_progress: the fail-CLOSED served counter ───────────────────────────────────────────────
# The regression this guards: any `[cell N/M] id: <verdict>` line used to count as served unless the
# verdict was in a cheap-list, so a cost-breakdown line under the same prefix double-counted every
# measured cell ("10/8 served") and zeroed the ETA mid-run. Only the engine's own MEASURED verdicts
# may count.
log = "\n".join([
    "[cell 1/36] openai>openai: served",
    "[cell 2/36] openai>anthropic: failed (HTTP 500 across the retry budget)",
    "[cell 3/36] openai>gemini: not_configurable",
    "[cell 4/36] openai>cohere: untestable",
    "[cell 5/36] openai>bedrock: unprobed_auth",
    "[cell 5/36] openai>bedrock: cost throughput=120s memory=200s",  # the regression line shape
    "[phase] openai>bedrock memory",
])
# `complete` was added when the dashboard stopped presenting a lower bound as a count: the log tail
# it reads can start mid-grid, and then served_done is a floor, not a total. Unpacked here so this
# test breaks loudly if the tuple changes again rather than silently reading the wrong field.
cells, total, served_done, phase, complete = bd.parse_progress(log)
check("parse_progress: latest cell position wins", (cells, total), (5, 36))
# `failed (HTTP ...)` is Served::No: the probe answered an error and the engine measured nothing
# (`Served::is_measurable()` is Served::Yes only), so it is not a served cell either.
check("parse_progress: ONLY the engine's `served` verdict counts (1 of 6 lines)", served_done, 1)
# The regression line shape on its own, so the fail-closed rule is pinned independently of the count
# above: a `[cell N/M] id: cost ...` line must add nothing.
check("parse_progress: an unrecognised same-prefix line is ignored, never believed",
      bd.parse_progress("[cell 1/36] openai>openai: cost throughput=120s memory=200s")[2], 0)
check("parse_progress: the latest phase is reported with its cell id", phase, "memory openai>bedrock")
# A verdict line closes its cell: the phase seen before it must not be credited to the next cell.
check("parse_progress: a cell's verdict clears the phase it finished in",
      bd.parse_progress("[phase] openai>openai cost\n[cell 1/36] openai>openai: served")[3], None)
# An empty tail reports complete=True, which reads like vacuous truth and is not: `complete` only
# ever qualifies a COUNT, and with no cell line there is no count (cells is None, so the caller
# renders "-"). Saying "incomplete" here would attach a bound to a number that does not exist. The
# fail-closed case that matters is the one below: a tail that DID see cells but missed the start.
check("parse_progress: an empty tail has no position, no phase, and nothing to bound",
      bd.parse_progress(""), (None, None, 0, None, True))
check("parse_progress: a log carrying every cell position from 1 is complete", complete, True)
# The fail-closed half: a tail that starts mid-grid knows it cannot count, so the dashboard can say
# 'at least N' rather than passing a floor off as a reading.
_, _, _, _, partial = bd.parse_progress("[cell 7/36] openai>openai: served")
check("parse_progress: a tail starting mid-grid reports itself incomplete", partial, False)

# ── local_state: what the orchestrator's log yields ──────────────────────────────────────────────
with tempfile.TemporaryDirectory() as td:
    p = os.path.join(td, "fanout-x.log")
    with open(p, "w") as f:
        f.write("[10:00:00] launching box\n"
                "[10:00:05] ip=1.2.3.4 up\n"
                "[10:07:00] running x now\n")
    st = bd.local_state(p)
    check("local_state: ip is read from the log", st["ip"], "1.2.3.4")
    check("local_state: start is the FIRST timestamp (wall clock the operator pays from)",
          st["start"], 10 * 3600)
    check("local_state: measuring starts at 'running', not at launch (build time is not cell time)",
          st["measuring"], 10 * 3600 + 7 * 60)
    check("local_state: no terminal verdict while the run is live", st["terminal"], None)

    with open(p, "a") as f:
        f.write("[12:00:00] DONE\n")
    check("local_state: DONE is terminal", bd.local_state(p)["terminal"], "DONE")
    with open(p, "a") as f:
        f.write("[12:01:00] INCOMPLETE after retries\n")
    check("local_state: a later INCOMPLETE overrides (the last word wins)",
          bd.local_state(p)["terminal"], "INCOMPLETE")

# Every line run-on-ec2.sh ends a job on without printing DONE or INCOMPLETE.
with tempfile.TemporaryDirectory() as td:
    p = os.path.join(td, "fanout-x.log")
    for _line in ("[10:00:00] [x] REFUSING: commit 0123456789ab contains no gateways/x - not launching a box for it",
                  "[10:00:00] [x] run-instances FAILED: InsufficientInstanceCapacity",
                  "[10:00:00] [x] could not write /r/box.json - terminating i-0a",
                  "[10:00:00] [x] wait running FAILED",
                  "TimeoutError: AWS console could not authenticate the SSH key within 120 seconds; refusing connection",
                  "[10:00:00] [x] ssh never came up",
                  "[10:00:00] [x] PROVISION FAILED (deps did not install; see above) - tearing down this box",
                  "[10:00:00] [x] FETCH FAILED (rc=1) - harness incomplete; refusing to measure a partial tree",
                  "[10:00:00] [x] RIG COPY FAILED: the rig on the box did not pass its checksums or could not be set up",
                  "[10:00:00] [x] CANDIDATE: archive upload failed",
                  "[10:00:00] [x] SKIPPED - 3 boxes in a row failed box qualification; NOT publishing x this run"):
        with open(p, "w") as f:
            f.write("[09:59:00] [x] launched i-0a\n" + _line + "\n")
        _row = bd.row_for("x", p, 12 * 3600)
        check(f"row_for: '{_line[:44]}...' ends the job as bad", (_row["done"], _row["bad"]), (False, True))
    with open(p, "w") as f:
        f.write("[10:00:00] [x] ip=1.2.3.4 - authenticating\n[10:05:00] [x] running x now\n"
                "[10:05:59] [x] INCOMPLETE (the run crashed, measured nothing, or failed to pull)\n"
                "[10:06:00] [x] box FAILED qualification on attempt 1/3 - terminated it, "
                "launching a replacement box\n")
    st = bd.local_state(p)
    check("local_state: a replacement box is a live job with no ip or measuring stamp yet",
          (st["terminal"], st["ip"], st["measuring"]), (None, None, None))

check("local_state: an unreadable log is an empty state, not a crash",
      bd.local_state("/nonexistent/nowhere.log"), {})

# ── fanout_logs: the phantom-gateway filter ──────────────────────────────────────────────────────
# An orchestration log (fanout-validate-*.log) is not a gateway, and used to render as a finished
# gateway that measured nothing. Only names with a gateways/<name>/definition.json may appear.
with tempfile.TemporaryDirectory() as td:
    os.makedirs(os.path.join(td, "gateways", "realgw"))
    with open(os.path.join(td, "gateways", "realgw", "definition.json"), "w") as f:
        f.write("{}")
    os.makedirs(os.path.join(td, "results"))
    for name in ["fanout-realgw.log", "fanout-realgw--openai--cohere.log", "fanout-validate-realgw.log",
                 "fanout-field-abc123.log", "unrelated.txt"]:
        with open(os.path.join(td, "results", name), "w") as f:
            f.write("x")
    old = bd.HERE
    bd.HERE = td
    try:
        logs = bd.fanout_logs()
    finally:
        bd.HERE = old
    check("fanout_logs: a real gateway's log is discovered", "realgw" in logs, True)
    check("fanout_logs: a per-cell box has its own row, and orchestration logs never become one",
          sorted(logs), ["realgw", "realgw--openai--cohere"])

# ── declared_served: an empty matrix is UNDECLARED, not "declares zero" ──────────────────────────
with tempfile.TemporaryDirectory() as td:
    _old_here = bd.HERE
    try:
        bd.HERE = td
        for _gw, _matrix in (("undeclared", []), ("declared", ["110000", "010000"])):
            os.makedirs(os.path.join(td, "gateways", _gw))
            with open(os.path.join(td, "gateways", _gw, "definition.json"), "w") as f:
                json.dump({"matrix": _matrix}, f)
        check("declared_served: an empty matrix has no denominator (None), not 0",
              bd.declared_served("undeclared"), None)
        check("declared_served: a declared matrix counts its '1's", bd.declared_served("declared"), 3)
    finally:
        bd.HERE = _old_here

# ── row_for: the assembled row, with the remote leg stubbed ──────────────────────────────────────
bd.remote_tail = lambda ip: ""
bd.declared_served = lambda gw: 8

with tempfile.TemporaryDirectory() as td:
    # Terminal rows: no SSH, no numbers, just the verdict.
    p = os.path.join(td, "done.log")
    with open(p, "w") as f:
        f.write("[09:00:00] ip=1.2.3.4\n[11:00:00] DONE\n")
    row = bd.row_for("gw", p, 12 * 3600)
    check("row_for: a DONE box is done and never bad", (row["done"], row["bad"]), (True, False))
    check("row_for: a terminal row carries no stale ETA", row["eta"], "-")

    p2 = os.path.join(td, "inc.log")
    with open(p2, "w") as f:
        f.write("[09:00:00] ip=1.2.3.4\nINCOMPLETE\n")
    row = bd.row_for("gw", p2, 12 * 3600)
    check("row_for: an INCOMPLETE box is bad and never done", (row["done"], row["bad"]), (False, True))

    # Midnight crossing: started 23:59:00, asked at 00:01:00 -> 2 minutes, not -23h58m.
    p3 = os.path.join(td, "mid.log")
    with open(p3, "w") as f:
        f.write("[23:59:00] ip=1.2.3.4 launched\n")
    row = bd.row_for("gw", p3, 60)
    check("row_for: elapsed survives midnight (2m, never negative)", row["elapsed"], "2m00s")

    # The early ETA: no cell has completed, but the phase prior gives the one in flight a fraction,
    # so an estimate exists exactly when the operator is deciding whether the run is healthy.
    bd.remote_tail = lambda ip: "[cell 1/36] openai>openai: probing\n[phase] openai>openai memory\n"
    p4 = os.path.join(td, "early.log")
    with open(p4, "w") as f:
        f.write("[10:00:00] ip=1.2.3.4\n[10:00:30] running gw\n")
    row = bd.row_for("gw", p4, 10 * 3600 + 10 * 60)
    check("row_for: an ETA exists before the first cell completes (phase-weighted prior)",
          row["eta"] not in ("-", "~"), True)
    check("row_for: served shows measured-vs-declared", row["served"], "0/8")

    # A box that runs two cells is measured against those two, not the gateway's declared 8.
    p5 = os.path.join(td, "unit.log")
    with open(p5, "w") as f:
        f.write("[10:00:00] [gw] launched i-0a for cells openai>openai,openai>cohere\n"
                "[10:00:10] [gw] ip=1.2.3.4 - authenticating\n[10:00:30] [gw] running gw\n")
    row = bd.row_for("gw--openai--openai", p5, 10 * 3600 + 10 * 60)
    check("row_for: a per-cell box counts against its own cells", row["served"], "0/2")

    # No progress signal at all: the honest '~', never a number.
    bd.remote_tail = lambda ip: ""
    row = bd.row_for("gw", p4, 10 * 3600 + 10 * 60)
    check("row_for: with nothing measured and no phase, the ETA is the honest '~'", row["eta"], "~")

# ── main(): an INCOMPLETE box is not a clean exit ────────────────────────────────────────────────
import contextlib  # noqa: E402
import io  # noqa: E402

_saved = (bd.fanout_logs, bd.row_for, sys.argv)
try:
    bd.fanout_logs = lambda: {"gw": "/nonexistent"}
    sys.argv = ["bench-dashboard.py"]
    for _bad, _want in ((True, 1), (False, 0)):
        bd.row_for = lambda gw, path, now_s, _b=_bad: dict(
            gw=gw, phase="INCOMPLETE" if _b else "DONE", cells="-", served="-", elapsed="-", eta="-",
            done=not _b, bad=_b)
        with contextlib.redirect_stdout(io.StringIO()):
            _rc = bd.main()
        check(f"main: exit {_want} when the board ends {'INCOMPLETE' if _bad else 'DONE'}", _rc, _want)

    # --watch must see a job whose log appeared after it started.
    _polls = iter([{"a": "/a"}, {"a": "/a", "b": "/b"}])
    bd.fanout_logs = lambda: next(_polls)
    _seen = []
    bd.row_for = lambda gw, path, now_s: _seen.append(gw) or dict(
        gw=gw, phase="-", cells="-", served="-", elapsed="-", eta="-", done="b" in _seen, bad=False)
    _naps = iter(range(5))
    _sleep, _clear = bd.time.sleep, bd.os.system
    bd.time.sleep, bd.os.system = (lambda _s: next(_naps)), (lambda _c: 0)
    sys.argv = ["bench-dashboard.py", "--watch"]
    try:
        with contextlib.redirect_stdout(io.StringIO()):
            bd.main()
    except StopIteration:
        pass  # out of polls or naps; only which logs were read matters here
    finally:
        bd.time.sleep, bd.os.system = _sleep, _clear
    check("main --watch: a log that appears later is picked up", "b" in _seen, True)
finally:
    bd.fanout_logs, bd.row_for, sys.argv = _saved

if _fail == 0:
    print("all bench-dashboard coverage tests passed")
    sys.exit(0)
print("BENCH-DASHBOARD COVERAGE TESTS FAILED")
sys.exit(1)
