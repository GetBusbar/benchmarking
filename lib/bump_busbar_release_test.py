#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Offline unit tests for lib/bump_busbar_release.py."""
from __future__ import annotations

import json
import shutil
import tempfile
import unittest
from pathlib import Path

import bump_busbar_release as mod

REPO_ROOT = Path(__file__).resolve().parents[1]


class TestBumpBusbarRelease(unittest.TestCase):
    def _seed_copy(self, td: Path) -> Path:
        dst = td / "repo"
        (dst / "gateways" / "busbar").mkdir(parents=True)
        for name in ("definition.json", "inbound.json"):
            shutil.copyfile(REPO_ROOT / "gateways" / "busbar" / name, dst / "gateways" / "busbar" / name)
        return dst

    def test_bumps_definition_and_enables_16_inbound_matrix(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = self._seed_copy(Path(td))
            digest = "sha256:" + "a" * 64
            res = mod.bump_busbar_files(repo, "1.6.0", digest)
            self.assertEqual(res["version"], "1.6.0")
            self.assertEqual(res["image"], f"getbusbar/busbar:1.6.0@{digest}")
            self.assertEqual(
                res["changed"],
                ["gateways/busbar/definition.json", "gateways/busbar/inbound.json"],
            )
            defn = json.loads((repo / "gateways/busbar/definition.json").read_text(encoding="utf-8"))
            self.assertEqual(defn["launch"]["image"], f"getbusbar/busbar:1.6.0@{digest}")
            self.assertIn("Busbar 1.6.0", defn["matrix_note"])
            inbound = json.loads((repo / "gateways/busbar/inbound.json").read_text(encoding="utf-8"))
            self.assertEqual(inbound["matrix"]["ag-ui"], "111111")
            self.assertEqual(inbound["matrix"]["ui-message-stream"], "111111")

            # Second run with same inputs is a clean idempotent no-op
            res2 = mod.bump_busbar_files(repo, "1.6.0", digest)
            self.assertEqual(res2["changed"], [])

    def test_dry_run_does_not_mutate_files(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = self._seed_copy(Path(td))
            before = (repo / "gateways/busbar/definition.json").read_text(encoding="utf-8")
            res = mod.bump_busbar_files(repo, "1.6.1", "b" * 64, dry_run=True)
            self.assertTrue(res["dry_run"])
            self.assertIn("gateways/busbar/definition.json", res["changed"])
            self.assertEqual((repo / "gateways/busbar/definition.json").read_text(encoding="utf-8"), before)

    def test_refuses_rc_downgrade_and_bad_digest(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = self._seed_copy(Path(td))
            good_digest = "sha256:" + "c" * 64
            with self.assertRaises(mod.BumpError):
                mod.bump_busbar_files(repo, "1.6.0-rc.1", good_digest)
            with self.assertRaises(mod.BumpError):
                mod.bump_busbar_files(repo, "1.5.4", good_digest)
            with self.assertRaises(mod.BumpError):
                mod.bump_busbar_files(repo, "1.6.0", "sha256:not-hex")


if __name__ == "__main__":
    unittest.main()
