#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 Busbar Inc and contributors
#
# Covers bench-cost's snapshot-selection function: which snapshot a cost report describes is a
# silent failure mode (wrong gateway, wrong age, wrong engine all produce a plausible table).
# Pins newest-per-gateway selection, the gateway/engine-prefix filters, and that a malformed
# snapshot is skipped rather than sinking the report.
#
#   python3 bench-cost_test.py
import contextlib
import importlib.util
import io
import json
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
_SPEC = importlib.util.spec_from_file_location("bench_cost", os.path.join(HERE, "bench-cost.py"))
bc = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(bc)

_fail = 0


def check(name, got, want):
    global _fail
    if got == want:
        print(f"ok   - {name}")
    else:
        print(f"FAIL - {name}: got {got!r}, want {want!r}")
        _fail = 1


def snap(gw, stamp, engine_sha):
    return (f"result_{gw}_{stamp}.json",
            {"gateway": gw, "measured_at": stamp, "rig": {"engine": {"commit": engine_sha}}})


with tempfile.TemporaryDirectory() as td:
    d = os.path.join(td, "results", "snapshots")
    os.makedirs(d)
    fixtures = [
        snap("alpha", "2026-07-01T00-00-00Z", "aaa1111"),
        snap("alpha", "2026-07-20T00-00-00Z", "bbb2222"),   # newer: must win for alpha
        snap("bravo", "2026-07-10T00-00-00Z", "aaa1111"),
    ]
    for fname, body in fixtures:
        with open(os.path.join(d, fname), "w") as f:
            json.dump(body, f)
    # A snapshot that does not parse must be SKIPPED, not sink the whole report.
    with open(os.path.join(d, "result_broken_2026-07-25.json"), "w") as f:
        f.write("{not json")
    # A snapshot with no gateway key describes nothing and is ignored.
    with open(os.path.join(d, "result_anon_2026-07-25.json"), "w") as f:
        json.dump({"measured_at": "x"}, f)

    # Point bench-audit's path anchor at the fixture; do NOT chdir. snapshot_paths() resolves
    # against the script's own directory so the audit runs from anywhere - a chdir here would not
    # redirect it, and this test would silently assert against whatever the real repo has checked
    # out. Same fix bench-audit_test.py's RED proof uses.
    audit_mod = sys.modules.get("bench_audit") or bc._audit
    old_here = audit_mod.HERE
    audit_mod.HERE = td
    old_cwd = os.getcwd()
    try:
        allsnaps = bc.newest_snapshots()
        check("every real gateway appears once", sorted(allsnaps), ["alpha", "bravo"])
        check("the NEWEST snapshot wins per gateway (older runs must not describe the current engine)",
              allsnaps["alpha"][1]["measured_at"], "2026-07-20T00-00-00Z")
        check("a malformed snapshot is skipped, never a crash and never a row",
              "broken" in allsnaps, False)

        only = bc.newest_snapshots(gw_filter="bravo")
        check("the gateway filter narrows to exactly that gateway", sorted(only), ["bravo"])

        pinned = bc.newest_snapshots(engine="aaa")
        check("the engine prefix filter keeps only matching engines", sorted(pinned), ["alpha", "bravo"])
        check("under an engine pin, the newest MATCHING snapshot wins (not the globally newest)",
              pinned["alpha"][1]["measured_at"], "2026-07-01T00-00-00Z")
        check("a non-matching engine prefix yields nothing rather than a fallback",
              bc.newest_snapshots(engine="zzz"), {})

        # PINNED BY INSTRUMENT, as bench-audit pins: charlie was measured by ccc3333, which
        # instrument-equivalence.json attests builds the same binary as aaa1111 (equal sha256 per
        # commit). A raw prefix match dropped it from an `--engine aaa` cost report.
        name, body = snap("charlie", "2026-07-11T00-00-00Z", "ccc3333")
        with open(os.path.join(d, name), "w") as f:
            json.dump(body, f)
        os.makedirs(os.path.join(td, "site"))
        with open(os.path.join(td, "site", "instrument-equivalence.json"), "w") as f:
            json.dump({"instruments": [{"id": "inst-1", "commits": ["aaa1111", "ccc3333"],
                                        "evidence": {"otb_release_sha256": {"aaa1111": "h", "ccc3333": "h"}}}]},
                      f)
        check("an attested-identical commit is the same engine",
              sorted(bc.newest_snapshots(engine="aaa")), ["alpha", "bravo", "charlie"])

        # One cell that cost 100s: halving it over the full 8x6 grid saves 48 * 50s = 40.0m.
        name, body = snap("delta", "2026-07-30T00-00-00Z", "ddd4444")
        body["matrix"] = {"upstreams": {"openai": {"cells": {"openai": {"timings_s": {"memory": 100}}}}}}
        with open(os.path.join(d, name), "w") as f:
            json.dump(body, f)
        out, old_argv = io.StringIO(), sys.argv
        sys.argv = ["bench-cost.py", "--engine", "ddd4444"]
        try:
            with contextlib.redirect_stdout(out):
                bc.main()
        finally:
            sys.argv = old_argv
        check("the projection covers the full 48-cell grid",
              "a 48-cell gateway would save 40.0m by halving it" in out.getvalue(), True)
    finally:
        audit_mod.HERE = old_here
        os.chdir(old_cwd)

if _fail == 0:
    print("all bench-cost tests passed")
    sys.exit(0)
print("BENCH-COST TESTS FAILED")
sys.exit(1)
