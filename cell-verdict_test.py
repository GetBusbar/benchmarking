#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Runs cell-verdict.py the way watch-cells.sh does: one baseline, one partial, one state file.

  python3 cell-verdict_test.py"""
import json
import os
import subprocess
import sys
import tempfile
import unittest

TOOL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "cell-verdict.py")


def cell(rps, **perf):
    return {"served": True, "perf": dict({"frontier": [{"p99_bound_us": 10_000, "rps": rps}]}, **perf)}


def snapshot(cells):
    return {"matrix": {"upstreams": {"openai": {"cells": cells}}}}


class CellVerdictTests(unittest.TestCase):
    def run_tool(self, baseline, new, state=None):
        """(process, state file text or None). A str is written as it is, None leaves the file out."""
        with tempfile.TemporaryDirectory() as tmp:
            paths = {}
            for name, doc in (("baseline", baseline), ("new", new), ("state", state)):
                paths[name] = os.path.join(tmp, name + ".json")
                if doc is not None:
                    with open(paths[name], "w") as f:
                        f.write(doc if isinstance(doc, str) else json.dumps(doc))
            proc = subprocess.run([sys.executable, TOOL, "--baseline", paths["baseline"], "--new", paths["new"],
                                   "--state", paths["state"]], capture_output=True, text=True)
            self.assertEqual([n for n in os.listdir(tmp) if n.endswith(".writing")], [])
            if not os.path.exists(paths["state"]):
                return proc, None
            with open(paths["state"]) as f:
                return proc, f.read()

    def test_a_cell_the_baseline_lacks_is_new_and_does_not_stop_the_others(self):
        new = snapshot({"cohere": cell(50.0, added_latency_p50_us=9), "openai": cell(200.0)})
        proc, state = self.run_tool(snapshot({"openai": cell(100.0)}), new)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("cell 1 (cohere>openai): new", proc.stdout)
        self.assertIn("cell 2 (openai>openai): better", proc.stdout)
        self.assertEqual(json.loads(state), ["cohere>openai", "openai>openai"])

    def test_an_unreadable_baseline_is_an_error(self):
        for baseline in (None, "{truncated", "[]"):
            with self.subTest(baseline=baseline):
                proc, state = self.run_tool(baseline, snapshot({"openai": cell(100.0)}))
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("baseline", proc.stderr)
                self.assertNotIn("RELAY", proc.stdout)
                self.assertIsNone(state)

    def test_a_corrupt_state_is_an_error_and_is_left_alone(self):
        for damaged in ('["openai>op', "{}"):
            with self.subTest(state=damaged):
                board = snapshot({"openai": cell(100.0)})
                proc, state = self.run_tool(board, board, damaged)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("state", proc.stderr)
                self.assertEqual(state, damaged)

    def test_a_reported_cell_is_not_reported_again(self):
        board = snapshot({"openai": cell(100.0)})
        proc, _state = self.run_tool(board, board, ["openai>openai"])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("RELAY", proc.stdout)

    def test_a_served_cell_without_the_reading_is_relayed_with_its_reason(self):
        lost = cell(None)
        lost["absences"] = {"perf.frontier.10ms.rps": {"reason": "bound_not_met", "detail": "best p99 was 14ms"}}
        proc, state = self.run_tool(snapshot({"openai": cell(100.0)}),
                                    snapshot({"openai": lost, "cohere": {"served": False}}))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("(openai>openai): unmeasured - RPS@10ms was 100 now n/a (bound_not_met: best p99 was 14ms)",
                      proc.stdout)
        self.assertIn("measured=0 unmeasured=1", proc.stdout)
        self.assertEqual(json.loads(state), ["openai>openai"])


if __name__ == "__main__":
    unittest.main()
