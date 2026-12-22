#!/usr/bin/env python3
"""Unit and integration tests for fail-fast median-of-3 box qualification and cross-region retry."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'lib'))

import bench_placement
import box_band
import box_qualify_preflight as bqp
import merge_cells


def load_run_field():
    spec = importlib.util.spec_from_file_location('run_field', ROOT / 'run-field.py')
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _loadgen_output(rps, fail=0, ok=760000):
    return (
        'loadgen: OTB_LOADGEN_HEADERS is unset or empty\n'
        f'rps={rps} fail={fail} p50=0.33 p99=0.61 p50us=334 p99us=608 '
        f'ok={ok} rigrefused=0 budgetexceeded=0 spawnfailed=0\n'
    )


class BoxQualifyPreflightTests(unittest.TestCase):
    def test_calibration_control_windows_median_passes_at_zero_drift(self):
        # Exact 3x8s readings from results/calibrations/2026-11-10-d240badd-arm64.json
        seq = iter([
            (0, _loadgen_output(96199)),
            (0, _loadgen_output(92075)),
            (0, _loadgen_output(99835)),
        ])
        with tempfile.TemporaryDirectory() as td:
            out_path = Path(td) / 'verdict.json'
            rc, verdict = bqp.run_preflight(
                otb_bin='./otb',
                mock_addr='127.0.0.1:8000',
                baseline_rps=96199,
                band_pct=8.0,
                out_path=out_path,
                runner=lambda cmd: next(seq),
            )
            self.assertEqual(rc, 0)
            self.assertEqual(verdict['outcome'], 'pass')
            self.assertEqual(verdict['method'], 'median_of_3')
            self.assertEqual(verdict['windows_rps'], [96199.0, 92075.0, 99835.0])
            self.assertEqual(verdict['observed_rps'], 96199.0)
            self.assertAlmostEqual(verdict['drift_pct'], 0.0, places=6)
            disk = json.loads(out_path.read_text(encoding='utf-8'))
            self.assertEqual(disk['windows_rps'], [96199.0, 92075.0, 99835.0])

    def test_single_window_outlier_absorbed_by_median_of_3(self):
        # One noisy blip (85k, -11.6%) surrounded by two clean windows (94.5k, 96.5k) -> median 94.5k (-1.77%) passes +-8%
        seq = iter([
            (0, _loadgen_output(85000)),
            (0, _loadgen_output(94500)),
            (0, _loadgen_output(96500)),
        ])
        rc, verdict = bqp.run_preflight(
            otb_bin='./otb',
            mock_addr='127.0.0.1:8000',
            baseline_rps=96199,
            band_pct=8.0,
            runner=lambda cmd: next(seq),
        )
        self.assertEqual(rc, 0)
        self.assertEqual(verdict['outcome'], 'pass')
        self.assertEqual(verdict['observed_rps'], 94500.0)
        self.assertEqual(verdict['windows_rps'], [85000.0, 94500.0, 96500.0])

    def test_out_of_band_slow_box_fails_fast_with_rc_75(self):
        # 86,984 vs 96,199 = -9.58%, outside +-8%
        seq = iter([
            (0, _loadgen_output(86100)),
            (0, _loadgen_output(86984)),
            (0, _loadgen_output(87400)),
        ])
        with tempfile.TemporaryDirectory() as td:
            out_path = Path(td) / 'verdict.json'
            rc, verdict = bqp.run_preflight(
                otb_bin='./otb',
                mock_addr='127.0.0.1:8000',
                baseline_rps=96199,
                band_pct=8.0,
                out_path=out_path,
                runner=lambda cmd: next(seq),
            )
            self.assertEqual(rc, bqp.BQ_RC_REPLACE)
            self.assertEqual(verdict['outcome'], 'fail')
            self.assertEqual(verdict['observed_rps'], 86984.0)
            self.assertAlmostEqual(verdict['drift_pct'], -9.5791, places=3)
            self.assertTrue(out_path.is_file())

    def test_healthy_fast_box_passes_one_sided_floor(self):
        # +11.33% healthy fast box passes one-sided floor (<= +30% sanity bound, low spread)
        seq = iter([
            (0, _loadgen_output(106500)),
            (0, _loadgen_output(107100)),
            (0, _loadgen_output(107900)),
        ])
        rc, verdict = bqp.run_preflight(
            otb_bin='./otb',
            mock_addr='127.0.0.1:8000',
            baseline_rps=96199,
            band_pct=8.0,
            runner=lambda cmd: next(seq),
        )
        self.assertEqual(rc, 0)
        self.assertEqual(verdict['outcome'], 'pass')
        self.assertEqual(verdict['band_mode'], 'one_sided_floor')
        self.assertGreater(verdict['drift_pct'], 11.0)

    def test_implausibly_fast_or_unstable_box_fails_fast_with_rc_75(self):
        # +35% exceeds +30% upper sanity bound
        seq_fast = iter([
            (0, _loadgen_output(129500)),
            (0, _loadgen_output(130000)),
            (0, _loadgen_output(130500)),
        ])
        rc_fast, v_fast = bqp.run_preflight(
            otb_bin='./otb',
            mock_addr='127.0.0.1:8000',
            baseline_rps=96199,
            band_pct=8.0,
            runner=lambda cmd: next(seq_fast),
        )
        self.assertEqual(rc_fast, bqp.BQ_RC_REPLACE)
        self.assertEqual(v_fast['outcome'], 'fail')

        # Erratic box [70k, 96.2k, 125k]: median is 0% drift, but 57% spread fails dispersion check
        seq_erratic = iter([
            (0, _loadgen_output(70000)),
            (0, _loadgen_output(96200)),
            (0, _loadgen_output(125000)),
        ])
        rc_err, v_err = bqp.run_preflight(
            otb_bin='./otb',
            mock_addr='127.0.0.1:8000',
            baseline_rps=96199,
            band_pct=8.0,
            runner=lambda cmd: next(seq_erratic),
        )
        self.assertEqual(rc_err, bqp.BQ_RC_REPLACE)
        self.assertEqual(v_err['outcome'], 'fail')
        self.assertEqual(v_err['observed_absent_reason'], 'unstable_windows')

    def test_unclean_window_fails_closed(self):
        seq = iter([
            (0, _loadgen_output(96199, fail=0)),
            (0, _loadgen_output(96199, fail=3)),
            (0, _loadgen_output(96199, fail=0)),
        ])
        rc, verdict = bqp.run_preflight(
            otb_bin='./otb',
            mock_addr='127.0.0.1:8000',
            baseline_rps=96199,
            band_pct=8.0,
            runner=lambda cmd: next(seq),
        )
        self.assertEqual(rc, bqp.BQ_RC_REPLACE)
        self.assertEqual(verdict['outcome'], 'fail')
        self.assertEqual(verdict['observed_absent_reason'], 'not_measured')

    def test_stamp_records_all_three_windows_and_merges_cleanly(self):
        verdict1 = bqp.evaluate_windows(
            [{'rps': 95000.0, 'fail': 0}, {'rps': 96200.0, 'fail': 0}, {'rps': 97100.0, 'fail': 0}],
            baseline_rps=96199.0,
            band_pct=8.0,
        )
        verdict2 = bqp.evaluate_windows(
            [{'rps': 93100.0, 'fail': 0}, {'rps': 94200.0, 'fail': 0}, {'rps': 95300.0, 'fail': 0}],
            baseline_rps=96199.0,
            band_pct=8.0,
        )
        with tempfile.TemporaryDirectory() as td:
            p1 = Path(td) / 'result_busbar_2026-12-22T01-00-00Z.json'
            p2 = Path(td) / 'result_busbar_2026-12-22T01-01-00Z.json'
            for path, egress, verdict in ((p1, 'openai', verdict1), (p2, 'anthropic', verdict2)):
                raw = {
                    'schema_version': 2,
                    'gateway': 'busbar',
                    'build': 'getbusbar/busbar:1.5.5',
                    'measured_at': '2026-12-22T01:00:00Z' if egress == 'openai' else '2026-12-22T01:01:00Z',
                    'rig': {
                        'engine': {'commit': 'd240badd966933fa19eec0606b2d1f3945f18ad2'},
                        'box_qualify': {
                            'outcome': 'pass',
                            'band_pct': 20.0,
                            'concurrency': 32,
                            'baseline_rps': 96199.0,
                            'baseline_samples': 1,
                            'observed_rps': 98000.0,
                            'drift_pct': 1.87,
                        },
                    },
                    'matrix': {
                        'served': True,
                        'rig': {
                            'engine': {'commit': 'd240badd966933fa19eec0606b2d1f3945f18ad2'},
                            'box_qualify': {'outcome': 'pass', 'band_pct': 20.0},
                        },
                        'upstreams': {
                            egress: {'served': True, 'cells': {'openai': {'served': True}}},
                        },
                    },
                }
                path.write_text(json.dumps(raw), encoding='utf-8')
                bqp.stamp_snapshot(path, verdict)

            s1 = json.loads(p1.read_text(encoding='utf-8'))
            s2 = json.loads(p2.read_text(encoding='utf-8'))
            q1 = s1['rig']['box_qualify']
            self.assertEqual(q1['windows_rps'], [95000.0, 96200.0, 97100.0])
            self.assertEqual(q1['observed_rps'], 96200.0)
            self.assertEqual(q1['band_pct'], 8.0)
            self.assertEqual(q1['method'], 'median_of_3')
            self.assertEqual(q1['engine_single_window']['observed_rps'], 98000.0)
            self.assertEqual(s1['matrix']['rig']['box_qualify'], q1)
            self.assertIsNone(box_band.check(s1, 8.0))

            merged = merge_cells.merge(
                [('p1', s1, {'instance_id': 'i-1'}, 'a' * 64), ('p2', s2, {'instance_id': 'i-2'}, 'b' * 64)],
                expect_cells=['openai>openai', 'openai>anthropic'],
            )
            self.assertEqual(merged['rig']['box_qualify']['band_pct'], 8.0)
            self.assertEqual(merged['rig']['box_qualify']['method'], 'median_of_3')
            self.assertNotIn('windows_rps', merged['rig']['box_qualify'])
            self.assertEqual(merged['cell_runs'][0]['rig']['box_qualify']['windows_rps'], [93100.0, 94200.0, 95300.0])
            self.assertEqual(merged['cell_runs'][1]['rig']['box_qualify']['windows_rps'], [95000.0, 96200.0, 97100.0])


class RemoteFailFastIntegrationTests(unittest.TestCase):
    """Execute the exact preflight -> gateway flow extracted from run-on-ec2.sh with a stub otb."""

    def _run_remote_flow(self, window_rpss):
        src = (ROOT / 'run-on-ec2.sh').read_text(encoding='utf-8')
        start = src.index('# FAIL-FAST BOX QUALIFICATION (BEFORE prefetch, docker pull/load, or gateway benchmark):')
        end = src.index('# A FINISHED BOX MUST NOT BE DESTROYED BY A TIMER SIZED FOR THE WORK.')
        snippet = src[start:end]

        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            (d / 'lib').mkdir()
            (d / 'gateways' / 'busbar').mkdir(parents=True)
            (d / 'results' / 'snapshots').mkdir(parents=True)
            shutil.copy2(ROOT / 'lib' / 'box_qualify_preflight.py', d / 'lib' / 'box_qualify_preflight.py')

            # Track every invocation to prove out-of-band boxes never reach prefetch or otb run
            trace = d / 'trace.log'
            (d / 'gateways' / 'busbar' / 'prefetch.sh').write_text(
                f'echo prefetch >> {trace}\n', encoding='utf-8'
            )
            rpss_file = d / 'rpss.txt'
            rpss_file.write_text('\n'.join(str(x) for x in window_rpss) + '\n', encoding='utf-8')
            otb = d / 'otb'
            otb.write_text(
                f'''#!/usr/bin/env python3
import json, pathlib, sys
trace = pathlib.Path({str(trace)!r})
cmd = sys.argv[1] if len(sys.argv) > 1 else ''
with trace.open('a', encoding='utf-8') as fh:
    fh.write(cmd + '\\n')
if cmd == 'loadgen':
    rf = pathlib.Path({str(rpss_file)!r})
    lines = [x for x in rf.read_text(encoding='utf-8').splitlines() if x.strip()]
    rps = lines.pop(0)
    rf.write_text('\\n'.join(lines) + ('\\n' if lines else ''), encoding='utf-8')
    print(f'rps={{rps}} fail=0 p50=0.33 p99=0.61 ok=760000 rigrefused=0 budgetexceeded=0 spawnfailed=0')
    sys.exit(0)
if cmd == 'validate':
    sys.exit(0)
if cmd == 'run':
    out = pathlib.Path(sys.argv[4]) / 'result_busbar_2026-12-22T02-00-00Z.json'
    snap = {{
        'schema_version': 2,
        'gateway': 'busbar',
        'measured_at': '2026-12-22T02:00:00Z',
        'rig': {{'box_qualify': {{'outcome': 'pass', 'band_pct': 20.0, 'baseline_rps': 96199.0, 'baseline_samples': 1, 'observed_rps': 96000.0, 'drift_pct': -0.2}}}},
        'matrix': {{'served': True, 'rig': {{'box_qualify': {{'outcome': 'pass', 'band_pct': 20.0}}}}, 'upstreams': {{}}}},
    }}
    out.write_text(json.dumps(snap), encoding='utf-8')
    sys.exit(0)
sys.exit(1)
''',
                encoding='utf-8',
            )
            otb.chmod(0o755)

            harness = d / 'run.sh'
            harness.write_text(
                '#!/usr/bin/env bash\n'
                'set -u\n'
                'sudoq() { return 1; }\n'
                'gw=busbar\n'
                'CORES=0-3\n'
                'LOADCORES=""\n'
                'export BENCH_QUALIFY=1\n'
                'export BENCH_QUALIFY_BAND_PCT=8\n'
                'export OTB_QUALIFY_BASELINE=96199\n'
                + snippet,
                encoding='utf-8',
            )
            res = subprocess.run(['bash', str(harness)], cwd=d, capture_output=True, text=True)
            done = (d / '.run-done').read_text(encoding='utf-8').strip() if (d / '.run-done').is_file() else None
            calls = trace.read_text(encoding='utf-8').splitlines() if trace.is_file() else []
            verdict = json.loads((d / 'box-qualify-preflight.json').read_text(encoding='utf-8'))
            snaps = sorted((d / 'results' / 'snapshots').glob('result_busbar_*.json'))
            snap_data = json.loads(snaps[0].read_text(encoding='utf-8')) if snaps else None
            return res, done, calls, verdict, snap_data

    def test_passing_box_proceeds_to_gateway_benchmark_and_stamps_median(self):
        res, done, calls, verdict, snap = self._run_remote_flow([95200, 96400, 98100])
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(done, '0')
        self.assertEqual(calls, ['loadgen', 'loadgen', 'loadgen', 'prefetch', 'validate', 'run'])
        self.assertEqual(verdict['outcome'], 'pass')
        self.assertIsNotNone(snap)
        bq = snap['rig']['box_qualify']
        self.assertEqual(bq['windows_rps'], [95200.0, 96400.0, 98100.0])
        self.assertEqual(bq['observed_rps'], 96400.0)
        self.assertEqual(bq['band_pct'], 8.0)
        self.assertEqual(snap['matrix']['rig']['box_qualify'], bq)

    def test_slow_noisy_box_aborts_before_prefetch_and_gateway_benchmark(self):
        res, done, calls, verdict, snap = self._run_remote_flow([86100, 86984, 87500])
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(done, '75')
        self.assertEqual(calls, ['loadgen', 'loadgen', 'loadgen'])
        self.assertEqual(verdict['outcome'], 'fail')
        self.assertIsNone(snap)
        self.assertIn('BOX_QUALIFICATION_FAILED:', res.stdout)

    def test_healthy_fast_box_proceeds_and_implausibly_fast_box_aborts(self):
        # +11.33% steady fast box proceeds to benchmark under one-sided floor
        res_ok, done_ok, calls_ok, v_ok, snap_ok = self._run_remote_flow([106500, 107100, 107900])
        self.assertEqual(res_ok.returncode, 0, res_ok.stderr)
        self.assertEqual(done_ok, '0')
        self.assertEqual(calls_ok, ['loadgen', 'loadgen', 'loadgen', 'prefetch', 'validate', 'run'])
        self.assertEqual(v_ok['outcome'], 'pass')
        self.assertIsNotNone(snap_ok)

        # +35% implausibly fast box aborts before prefetch
        res, done, calls, verdict, snap = self._run_remote_flow([129500, 130000, 130500])
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(done, '75')
        self.assertEqual(calls, ['loadgen', 'loadgen', 'loadgen'])
        self.assertEqual(verdict['outcome'], 'fail')
        self.assertIsNone(snap)
        self.assertIn('BOX_QUALIFICATION_FAILED:', res.stdout)


class CrossRegionReselectTests(unittest.TestCase):
    def test_pick_next_region_excludes_failed_region_and_rotates(self):
        prices = [
            {'region': 'us-west-2', 'estimated_hour_usd': 0.6528, 'instance_type': 'm7g.4xlarge'},
            {'region': 'us-east-2', 'estimated_hour_usd': 0.6528, 'instance_type': 'm7g.4xlarge'},
            {'region': 'us-east-1', 'estimated_hour_usd': 0.6528, 'instance_type': 'm7g.4xlarge'},
        ]
        caps = {
            'us-west-2': {'slots': 4, 'zone': 'us-west-2a', 'quota_vcpus': 64},
            'us-east-2': {'slots': 4, 'zone': 'us-east-2a', 'quota_vcpus': 64},
            'us-east-1': {'slots': 4, 'zone': 'us-east-1a', 'quota_vcpus': 64},
        }
        r1 = bench_placement.pick_next_region(prices, caps, exclude_regions=[])
        self.assertEqual(r1['region'], 'us-west-2')

        r2 = bench_placement.pick_next_region(prices, caps, exclude_regions=['us-west-2'])
        self.assertEqual(r2['region'], 'us-east-2')
        self.assertNotEqual(r2['region'], r1['region'])

        r3 = bench_placement.pick_next_region(prices, caps, exclude_regions=['us-west-2', 'us-east-2'])
        self.assertEqual(r3['region'], 'us-east-1')

        # Only falls back to an already-tried region when all reachable regions are exhausted
        r4 = bench_placement.pick_next_region(prices, caps, exclude_regions=['us-west-2', 'us-east-2', 'us-east-1'])
        self.assertEqual(r4['region'], 'us-west-2')

    def test_run_field_rotates_region_after_qualify_reject_rc_75(self):
        rf = load_run_field()
        prices = [
            {'region': 'us-west-2', 'estimated_hour_usd': 0.6528, 'instance_type': 'm7g.4xlarge'},
            {'region': 'us-east-2', 'estimated_hour_usd': 0.6528, 'instance_type': 'm7g.4xlarge'},
            {'region': 'us-east-1', 'estimated_hour_usd': 0.6528, 'instance_type': 'm7g.4xlarge'},
        ]
        caps = {
            'us-west-2': {'slots': 4, 'zone': 'us-west-2a', 'quota_vcpus': 64},
            'us-east-2': {'slots': 4, 'zone': 'us-east-2a', 'quota_vcpus': 64},
            'us-east-1': {'slots': 4, 'zone': 'us-east-1a', 'quota_vcpus': 64},
        }
        attempted_regions = []

        def fake_run_per_cell(args, sdk, region, units, max_boxes, cells, gateways, hour):
            attempted_regions.append(region)
            return rf.BQ_RC_REPLACE if len(attempted_regions) == 1 else 0

        fake_args = mock.Mock(
            dry_run=False,
            plan_only=False,
            quota_vcpus=None,
            hour_usd=None,
            region='us-west-2',
            exclude_regions=None,
            quota_margin_vcpus=0,
            max_boxes=1,
            candidate_image=None,
            qualify_band_pct=8.0,
            qualify_retries=3,
        )
        fake_sdk = mock.Mock()
        with mock.patch.object(rf, 'aws', return_value=(
            mock.Mock(return_value=fake_sdk),
            mock.Mock(),
            mock.Mock(return_value=prices),
            mock.Mock(side_effect=lambda sdk, reg, itype: caps[reg]),
            bench_placement.select,
        )), mock.patch.object(rf, 'run_per_cell', side_effect=fake_run_per_cell):
            rc = rf.per_cell_field(fake_args, ['busbar'], ['openai>openai'])

        self.assertEqual(rc, 0)
        self.assertEqual(attempted_regions, ['us-west-2', 'us-east-2'])


if __name__ == '__main__':
    unittest.main()
