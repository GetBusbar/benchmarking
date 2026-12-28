#!/usr/bin/env python3
"""Tests for parallel CI support: BENCH_KEY_NAME, BENCH_AMI_ID, shared VPC/subnet, pre-baked AMI fast-path, and 36-cell merge."""
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'lib'))
import merge_cells
import per_cell


def load_run_field():
    spec = importlib.util.spec_from_file_location('run_field', ROOT / 'run-field.py')
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class CiParallelSupportTests(unittest.TestCase):
    def test_run_on_ec2_bash_syntax(self):
        res = subprocess.run(['bash', '-n', str(ROOT / 'run-on-ec2.sh')], capture_output=True, text=True)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_bench_key_name_override_and_validation(self):
        src = (ROOT / 'run-on-ec2.sh').read_text()
        self.assertIn('KEYNAME="${BENCH_KEY_NAME:-gateway-bench-key}"', src)
        self.assertIn('REFUSING: invalid BENCH_KEY_NAME=', src)
        shipped = re.search(r'^KEYNAME="\$\{BENCH_KEY_NAME.*?^esac$', src, re.M | re.S)
        self.assertIsNotNone(shipped, 'the KEYNAME guard is not where this test looks for it')
        guard = shipped.group(0) + '\nprintf "%s" "$KEYNAME"'
        ok = subprocess.run(['bash', '-c', guard], env={**os.environ, 'BENCH_KEY_NAME': 'gateway-bench-42-busbar'}, capture_output=True, text=True)
        self.assertEqual(ok.returncode, 0)
        self.assertEqual(ok.stdout, 'gateway-bench-42-busbar')
        default = subprocess.run(['bash', '-c', guard], env={k: v for k, v in os.environ.items() if k != 'BENCH_KEY_NAME'}, capture_output=True, text=True)
        self.assertEqual(default.returncode, 0)
        self.assertEqual(default.stdout, 'gateway-bench-key')
        bad = subprocess.run(['bash', '-c', guard], env={**os.environ, 'BENCH_KEY_NAME': 'bad key;rm'}, capture_output=True, text=True)
        self.assertEqual(bad.returncode, 2)

    def test_prebaked_ami_fast_path_present_and_fail_closed(self):
        src = (ROOT / 'run-on-ec2.sh').read_text()
        self.assertIn('BENCH_PREBAKED_AMI=', src)
        self.assertIn('pre-baked AMI verified', src)
        self.assertIn('pre-baked AMI check incomplete; falling back to full provisioning', src)

    def test_userdata_provisioning_and_fast_poll(self):
        src = (ROOT / 'run-on-ec2.sh').read_text()
        # EC2 user-data arms shutdown first, then installs minimal Docker base + daemon.json + docker restart
        ud_match = re.search(r'_user_data="\$\(cat <<EOF\n(.*?)\nEOF\n\)"', src, re.S)
        self.assertIsNotNone(ud_match, 'EC2 _user_data heredoc not found in run-on-ec2.sh')
        ud = ud_match.group(1)
        self.assertTrue(ud.startswith('#!/bin/bash\nshutdown -h +${BENCH_MAX_MIN}\n'))
        self.assertIn('NEEDRESTART_MODE=l apt-get', ud)
        self.assertIn('docker.io curl ca-certificates jq python3-psutil${_ud_extra_pkgs}', ud)
        self.assertIn('/etc/docker/daemon.json', ud)
        self.assertIn('1048576', ud)
        self.assertIn('systemctl restart docker', ud)
        # Docker-only boxes must never install python3-pip or pip-install psutil
        code_lines = '\n'.join(l for l in src.splitlines() if not l.lstrip().startswith('#'))
        self.assertNotIn('python3-pip', code_lines)
        self.assertNotIn('pip install', code_lines)
        self.assertNotIn('pip3 install', code_lines)
        # Bare-box user-data verification fast path exists
        self.assertIn('user-data provisioning verified', src)
        # .run-done poll interval is 5s (no 30s sleep in the incremental pull loop)
        poll_loop = re.search(r'# ── incremental pull loop:.*?# FROM HERE UNTIL ITS SNAPSHOT', src, re.S)
        self.assertIsNotNone(poll_loop)
        self.assertIn('sleep 5', poll_loop.group(0))
        self.assertNotIn('sleep 30', poll_loop.group(0))

    def test_higress_prefetch_syntax_and_executable(self):
        prefetch = ROOT / 'gateways' / 'higress' / 'prefetch.sh'
        self.assertTrue(prefetch.is_file())
        self.assertTrue(os.access(prefetch, os.X_OK), 'gateways/higress/prefetch.sh must be executable')
        res = subprocess.run(['bash', '-n', str(prefetch)], capture_output=True, text=True)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_spot_opt_in_flag_default_off_and_on_demand_safe(self):
        src = (ROOT / 'run-on-ec2.sh').read_text()
        self.assertIn('if [ "${BENCH_SPOT:-0}" = 1 ]; then', src)
        self.assertIn('MarketType=spot,SpotOptions={SpotInstanceType=one-time,InstanceInterruptionBehavior=terminate}', src)
        self.assertIn('if [ -n "${BENCH_SG_ID:-}" ]; then', src)
        self.assertIn('REFUSING: invalid BENCH_SG_ID=', src)
        shipped = re.search(r'^  if \[ "\$\{BENCH_SPOT:-0\}" = 1 \]; then\n.*?^  fi$', src, re.M | re.S)
        self.assertIsNotNone(shipped, 'the spot block is not where this test looks for it')
        probe = '_spot_args=()\n' + shipped.group(0) + '\nprintf "%d" "${#_spot_args[@]}"'
        off = subprocess.run(['bash', '-c', probe], env={k: v for k, v in os.environ.items() if k != 'BENCH_SPOT'}, capture_output=True, text=True)
        on = subprocess.run(['bash', '-c', probe], env={**os.environ, 'BENCH_SPOT': '1'}, capture_output=True, text=True)
        self.assertEqual(off.stdout, '0')
        self.assertEqual(on.stdout, '2')

    def test_aws_sdk_parses_instance_market_options_spot(self):
        import aws_sdk
        opts = aws_sdk.parse_options([
            '--image-id', 'ami-123',
            '--instance-type', 'm7g.4xlarge',
            '--instance-market-options', 'MarketType=spot,SpotOptions={SpotInstanceType=one-time,InstanceInterruptionBehavior=terminate}',
        ])
        params = aws_sdk.request('run-instances', opts)
        self.assertEqual(params['InstanceMarketOptions'], {
            'MarketType': 'spot',
            'SpotOptions': {'SpotInstanceType': 'one-time', 'InstanceInterruptionBehavior': 'terminate'},
        })
        opts_json = aws_sdk.parse_options([
            '--image-id', 'ami-123',
            '--instance-market-options', '{"MarketType":"spot","SpotOptions":{"SpotInstanceType":"one-time"}}',
        ])
        params_json = aws_sdk.request('run-instances', opts_json)
        self.assertEqual(params_json['InstanceMarketOptions']['MarketType'], 'spot')
    def test_run_field_launch_region_honors_bench_ami_id(self):
        rf = load_run_field()
        ec2 = mock.Mock()
        ec2.describe_images.return_value = {'Images': [{'Name': 'otb-bench-baked', 'OwnerId': '123456789012'}]}
        ssm = mock.Mock()
        ssm.get_parameter.return_value = {'Parameter': {'Value': 'ami-ssm-default'}}
        sdk = mock.Mock()
        sdk.client.side_effect = lambda svc, region_name=None: ec2 if svc == 'ec2' else ssm

        with mock.patch.dict(os.environ, {'BENCH_AMI_ID': 'ami-0123456789abcdef0'}, clear=False):
            _, img = rf.launch_region(sdk, 'us-west-2')
        self.assertEqual(img['ami_id'], 'ami-0123456789abcdef0')
        ssm.get_parameter.assert_not_called()

        with mock.patch.dict(os.environ, {'BENCH_AMI_ID': ''}, clear=False):
            _, img2 = rf.launch_region(sdk, 'us-west-2')
        self.assertEqual(img2['ami_id'], 'ami-ssm-default')
        ssm.get_parameter.assert_called_once()

    def test_run_field_shared_network(self):
        rf = load_run_field()
        with mock.patch.dict(os.environ, {'BENCH_VPC_ID': '', 'BENCH_SUBNET_ID': ''}, clear=False):
            self.assertIsNone(rf.shared_network('us-west-2a'))
        with mock.patch.dict(os.environ, {'BENCH_VPC_ID': 'vpc-123', 'BENCH_SUBNET_ID': 'subnet-456'}, clear=False):
            net = rf.shared_network('us-west-2a')
            self.assertEqual(net, {'vpc_id': 'vpc-123', 'subnet_id': 'subnet-456', 'zone': 'us-west-2a', 'shared': True})
        with mock.patch.dict(os.environ, {'BENCH_VPC_ID': 'vpc-123', 'BENCH_SUBNET_ID': ''}, clear=False):
            with self.assertRaises(ValueError):
                rf.shared_network('us-west-2a')

    def test_per_cell_expansion_and_merge_36_busbar_boxes(self):
        manifest = per_cell.load_manifest(ROOT, 'busbar')
        units = per_cell.units_for('busbar', manifest)
        self.assertEqual(len(units), 36)
        # Verify total measured units across all 14 active gateways (13 from main + kaeso; 3 archived)
        gws = sorted(p.parent.name for p in (ROOT / 'gateways').glob('*/definition.json'))
        self.assertEqual(len(gws), 14)
        total_units = sum(len(per_cell.units_for(g, per_cell.load_manifest(ROOT, g))) for g in gws)
        self.assertGreaterEqual(total_units, 190)

        # Simulate one snapshot per box and verify merge_cells produces a valid full 8x6 grid
        pieces = []
        for idx, u in enumerate(units):
            upstreams = {}
            for cell in u['cells']:
                ing, egr = cell.split('>')
                up = upstreams.setdefault(egr, {'served': False, 'configurable': True, 'cells': {}})
                if cell == u['cells'][0]:
                    up['served'] = True
                    up['cells'][ing] = {'served': True, 'perf': {'added_latency_p99_us': {'value': 70.0, 'certified': True}}}
                else:
                    up['cells'][ing] = {'served': False}
            snap = {
                'schema_version': 2,
                'gateway': 'busbar',
                'build': 'getbusbar/busbar:1.5.5',
                'measured_at': f'2026-12-21T18:{idx:02d}:00Z',
                'arch': 'arm64',
                'hardware': 'AWS m7g.4xlarge',
                'rig': {
                    'arch': 'arm64',
                    'engine': {'commit': 'd240badd966933fa19eec0606b2d1f3945f18ad2'},
                    'box_qualify': {
                        'outcome': 'pass',
                        'band_pct': 20,
                        'concurrency': 32,
                        'baseline_rps': 96199,
                        'baseline_samples': 5,
                        'observed_rps': 96000 + idx,
                        'drift_pct': 0.1,
                        'attempts': 1,
                    },
                },
                'matrix': {
                    'served': True,
                    'upstreams': upstreams,
                },
            }
            pieces.append((f'result_busbar_{idx}.json', snap, {'instance_id': f'i-{idx:04d}'}, f'{idx:064x}'))
        merged = merge_cells.merge(pieces, merge_cells.full_grid())
        self.assertEqual(merged['gateway'], 'busbar')
        self.assertEqual(merged['placement']['mode'], 'per-cell')
        self.assertEqual(merged['placement']['boxes'], 36)
        self.assertEqual(len(merged['cell_runs']), 36)
        self.assertEqual(set(merge_cells.coords(merged)), set(merge_cells.full_grid()))


if __name__ == '__main__':
    unittest.main()
