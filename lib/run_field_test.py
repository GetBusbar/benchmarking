#!/usr/bin/env python3
"""run-field.py: argument refusals, child environment, signals, and the per-cell loop with a stubbed launcher."""
import argparse
import contextlib
import datetime
import importlib.util
import io
import os
from pathlib import Path
import re
import signal
import sys
import tempfile
import types
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'lib'))
import bench_network
import bench_placement

spec = importlib.util.spec_from_file_location('run_field', ROOT / 'run-field.py')
run_field = importlib.util.module_from_spec(spec)
spec.loader.exec_module(run_field)

DRY = ['busbar', '--placement', 'per-cell', '--dry-run', '--quota-vcpus', '256', '--hour-usd', '0.5']


class Arguments(unittest.TestCase):
    def call(self, *argv):
        """(exit code, stderr) of run-field.py with these arguments. No case here reaches AWS."""
        err = io.StringIO()
        with mock.patch.object(sys, 'argv', ['run-field.py', *argv]), \
                contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()):
            try:
                return run_field.main(), err.getvalue()
            except SystemExit as exc:
                return exc.code, err.getvalue()

    def test_a_scoped_run_without_a_candidate_is_refused(self):
        code, err = self.call(*DRY, '--cells', 'openai>openai')
        self.assertEqual(code, 2)
        self.assertIn('--cells needs --candidate-image', err)
        code, err = self.call(*DRY, '--cells', 'openai>openai', '--candidate-image', 'x@sha256:0')
        self.assertEqual(code, 0, err)

    def test_retries_are_refused_where_nothing_would_retry(self):
        code, err = self.call('busbar', '--qualify-retries', '2')
        self.assertEqual(code, 2)
        self.assertIn('--qualify-retries needs --placement per-cell', err)
        self.assertEqual(self.call(*DRY, '--qualify-retries', '2')[0], 0)
        for name in ('BENCH_VPC_ID', 'BENCH_AMI_ID'):  # a retry changes region, and these exist in one
            with mock.patch.dict(os.environ, {name: 'x-1'}):
                code, err = self.call(*DRY, '--qualify-retries', '2')
                self.assertEqual(code, 2)
                self.assertIn('moves to another region', err)
                self.assertEqual(self.call(*DRY)[0], 0)

    def test_the_band_stops_at_the_publishers_floor(self):
        floor = float(re.search(r'^QUALIFY_FLOOR_PCT = ([\d.]+)', (ROOT / 'site/publish-results.py').read_text(), re.M)[1])
        self.assertEqual(run_field.DEFAULT_QUALIFY_BAND_PCT, floor)
        self.assertEqual(self.call(*DRY, '--qualify-band-pct', f'{floor:g}')[0], 0)
        self.assertEqual(self.call(*DRY, '--qualify-band-pct', f'{floor + 0.1:g}')[0], 2)


class ChildEnvironment(unittest.TestCase):
    def env(self, **environ):
        args = argparse.Namespace(qualify_band_pct=None, rig_dir=Path('/rig'))
        with mock.patch.dict(os.environ, environ, clear=True):
            return run_field.child_env(args, Path('/state'), 'us-west-2', 'ami-1',
                                       {'vpc_id': 'vpc-1', 'subnet_id': 'subnet-1'}, 'otb-1-b1', 'c' * 40)

    def test_the_commit_is_pinned_and_the_key_pair_belongs_to_this_child(self):
        env = self.env()
        self.assertEqual(env['BENCH_COMMIT'], 'c' * 40)
        self.assertEqual(env['BENCH_KEY_NAME'], 'gateway-bench-otb-1-b1')
        self.assertRegex(env['BENCH_KEY_NAME'], r'^[A-Za-z0-9._-]+$')
        self.assertEqual(self.env(BENCH_KEY_NAME='mine')['BENCH_KEY_NAME'], 'mine')

    def test_an_operators_commit_wins_over_head(self):
        with mock.patch.object(run_field.subprocess, 'check_output', return_value='head\n'):
            with mock.patch.dict(os.environ, {'BENCH_COMMIT': 'pinned'}):
                self.assertEqual(run_field.source_commit(), 'pinned')
            with mock.patch.dict(os.environ, {'BENCH_COMMIT': ''}):
                self.assertEqual(run_field.source_commit(), 'head')


class Signals(unittest.TestCase):
    def setUp(self):
        for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            self.addCleanup(signal.signal, s, signal.getsignal(s))

    def test_a_hangup_interrupts_like_a_term(self):
        signal.signal(signal.SIGHUP, signal.SIG_DFL)
        run_field.install_interrupt()
        self.assertNotEqual(signal.getsignal(signal.SIGHUP), signal.SIG_DFL)
        with self.assertRaises(KeyboardInterrupt):
            signal.raise_signal(signal.SIGHUP)
        for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            self.assertEqual(signal.getsignal(s), signal.SIG_IGN)

    def test_nohup_stays_in_force(self):
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        run_field.install_interrupt()
        self.assertEqual(signal.getsignal(signal.SIGHUP), signal.SIG_IGN)

    def test_every_child_is_signalled_before_any_is_waited_for(self):
        calls = mock.Mock()
        calls.a.poll.return_value = calls.b.poll.return_value = None
        calls.finished.poll.return_value = 0
        run_field.stop_children([calls.a, calls.finished, calls.b])
        steps = [name for name, _, _ in calls.mock_calls if not name.endswith('poll')]
        self.assertEqual(steps, ['a.send_signal', 'b.send_signal', 'a.wait', 'b.wait'])


class Placement(unittest.TestCase):
    def test_a_region_without_room_for_a_vpc_says_so(self):
        caps = {'full': {'slots': 0, 'reason': 'regional VPC quota exhausted'},
                'ok': {'slots': 4, 'zone': 'ok-a', 'quota_vcpus': 64}}
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            row, *_ = run_field.probe_per_cell_region(None, [{'region': 'full'}, {'region': 'ok'}],
                                                      lambda sdk, region, kind: caps[region], margin_vcpus=0)
        self.assertEqual(row['region'], 'ok')
        self.assertIn('Region full unavailable for placement: regional VPC quota exhausted', err.getvalue())


KEPT_LINE = '[10:00:00] [a] KEPT RUNNING: i-kept (a) may hold the only copy of its finished snapshot.\n'


class PerCellLoop(unittest.TestCase):
    """run_per_cell with AWS, run-on-ec2.sh, the merge and history/append.py stubbed; one box per batch."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        base = Path(tmp.name)
        self.root = base / 'repo'
        self.root.mkdir()
        (base / 'rig').mkdir()
        (base / 'rig/engine-commit').write_text('e' * 40)
        self.args = argparse.Namespace(state_dir=base / 'state', rig_dir=base / 'rig', candidate_image=None,
                                       qualify_band_pct=None, quota_margin_vcpus=0, max_boxes=1, source_commit='c' * 40,
                                       merged=[], listings=[], failed=False)
        self.kept, self.logs = set(), []   # units whose box run-on-ec2.sh leaves up, and what each call prints
        start = datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc)
        ticks = (start + datetime.timedelta(seconds=n) for n in range(10_000))
        clock = types.SimpleNamespace(datetime=types.SimpleNamespace(now=lambda tz: next(ticks)),
                                      timezone=datetime.timezone)
        self.image = 'ubuntu-1'
        self.last_vpc_slot = self.network = False
        self.launched, self.finished, self.commits = [], [], set()
        self.history = mock.Mock(return_value=mock.Mock(returncode=0))
        for target, name, new in [
                (run_field, 'ROOT', self.root), (run_field, 'create', self.create), (run_field, 'cleanup', self.cleanup),
                (run_field, 'install_interrupt', mock.Mock()), (run_field, 'finish_gateway', self.finish),
                (run_field, 'launch_region', lambda sdk, region: (mock.Mock(), {'ami_id': 'ami-1', 'name': self.image})),
                (bench_placement, 'capacity', self.capacity), (run_field.subprocess, 'Popen', self.popen),
                (run_field.subprocess, 'run', self.history), (run_field, 'datetime', clock),
                (run_field.subprocess, 'check_output', mock.Mock(return_value='c' * 40))]:
            patcher = mock.patch.object(target, name, new)
            patcher.start()
            self.addCleanup(patcher.stop)
        environ = mock.patch.dict(os.environ, {'BENCH_VPC_ID': '', 'BENCH_SUBNET_ID': ''})
        environ.start()
        self.addCleanup(environ.stop)

    def create(self, client, run_id, zone, journal):
        self.network = True
        return {'vpc_id': 'vpc-1', 'subnet_id': 'subnet-1', 'run_id': 'run'}

    def hold_a_box_in_the_network(self):
        """The real cleanup, over a VPC that still lists one instance."""
        client = mock.Mock()
        client.describe_vpcs.return_value = {'Vpcs': [{'Tags': bench_network.tags('run')}]}
        client.describe_instances.return_value = {'Reservations': [{'Instances': [{'InstanceId': 'i-kept'}]}]}
        for name, new in (('launch_region', lambda sdk, region: (client, {'ami_id': 'ami-1', 'name': self.image})),
                          ('cleanup', bench_network.cleanup)):
            patcher = mock.patch.object(run_field, name, new)
            patcher.start()
            self.addCleanup(patcher.stop)

    def cleanup(self, client, state, journal):
        self.network = False

    def capacity(self, sdk, region, instance_type, needs_vpc=True):
        if needs_vpc and self.last_vpc_slot and self.network:
            return {'slots': 0, 'reason': 'regional VPC quota exhausted'}
        return {'slots': 4, 'zone': region + 'a', 'quota_vcpus': 64}

    def finish(self, gateway, units, *_):
        self.finished.append((gateway, sorted(u['cells'][0] for u in units)))
        return self.root / f'{gateway}.json'

    def popen(self, argv, env, stdout, **_):
        self.launched += argv[2:]
        self.commits.add(env['BENCH_COMMIT'])
        code = self.codes.pop(0)
        stdout.write(self.logs.pop(0) if self.logs else '')
        for unit in set(argv[2:]) - self.kept if code in (0, 77) else ():
            gateway, cells = unit.split('@')
            piece = Path(env['BENCH_CELL_OUT']) / gateway / run_field.per_cell.slug([cells])
            piece.mkdir(parents=True)
            (piece / f'result_{gateway}_x.json').write_text('{}')
        return mock.Mock(wait=mock.Mock(return_value=code), poll=mock.Mock(return_value=code))

    def attempt(self, units, codes, region='us-west-2'):
        self.codes = list(codes)
        self.out, self.err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(self.out), contextlib.redirect_stderr(self.err):
            return run_field.run_per_cell(self.args, mock.Mock(), region, units, 1, None, ['a', 'b'], 0.5)

    def per_gateway(self, codes, logs=(), regions=('us-west-2',)):
        """per_gateway_field over the same stubs, one gateway in each region."""
        assignments = [{'gateway': f'in-{region}', 'region': region, 'zone': region + 'a', 'instance_type': 'm7g.4xlarge',
                        'estimated_hour_usd': 0.5} for region in regions]
        gateways = [a['gateway'] for a in assignments]
        self.codes, self.logs, self.kept = list(codes), list(logs), set(gateways)
        vars(self.args).update(region=None, exclude_regions=None, placement='cheapest', plan_only=False)
        aws = mock.Mock(), mock.Mock(), mock.Mock(return_value=[]), self.capacity, mock.Mock(return_value=assignments)
        self.out, self.err = io.StringIO(), io.StringIO()
        with mock.patch.object(run_field, 'aws', lambda: aws), contextlib.redirect_stdout(self.out), \
                contextlib.redirect_stderr(self.err):
            return run_field.per_gateway_field(self.args, gateways)

    @staticmethod
    def units(*names):
        return [{'gateway': n.split('@')[0], 'cells': [n.split('@')[1]]} for n in names]

    def test_a_merged_gateway_is_recorded_before_a_later_batch_aborts(self):
        self.assertEqual(self.attempt(self.units('a@openai>openai', 'b@openai>openai'), [0, 1]), 1)
        self.assertEqual([c.args[0][-1] for c in self.history.call_args_list], [str(self.root / 'a.json')])
        listing, = (self.root / 'results/box-qualify').glob('measured-files-*.txt')
        self.assertEqual(listing.read_text(), f"{self.root / 'a.json'}\n")

    def test_a_qualification_retry_buys_only_what_is_not_measured(self):
        units = self.units('a@openai>openai', 'b@openai>openai', 'b@cohere>openai')
        self.assertEqual(self.attempt(units, [0, 0, run_field.BQ_RC_REPLACE]), run_field.BQ_RC_REPLACE)
        self.assertEqual(len(self.launched), 3)
        rejected = self.launched[-1]
        self.assertEqual(self.attempt(units, [0], region='us-east-2'), 0)
        self.assertEqual(self.launched[3:], [rejected])
        self.assertEqual(self.finished, [('a', ['openai>openai']), ('b', ['cohere>openai', 'openai>openai'])])
        self.assertEqual(self.commits, {'c' * 40})

    def test_a_retry_does_not_mix_operating_system_images(self):
        units = self.units('a@openai>openai', 'b@openai>openai')
        self.assertEqual(self.attempt(units, [0, run_field.BQ_RC_REPLACE]), run_field.BQ_RC_REPLACE)
        self.image = 'ubuntu-2'
        with self.assertRaisesRegex(ValueError, 'refusing to mix operating systems'):
            self.attempt(units, [0], region='us-east-2')
        self.assertEqual(len(self.launched), 2)

    def test_a_kept_box_costs_its_own_gateway_and_nothing_else(self):
        self.hold_a_box_in_the_network()
        self.args.max_boxes = 2
        self.kept = {'b@openai>openai'}
        units = self.units('b@openai>openai', 'b@cohere>openai', 'b@gemini>openai', 'a@openai>openai', 'c@openai>openai')
        self.assertEqual(self.attempt(units, [77, 0, 0]), 1)
        self.assertEqual(sorted(self.launched), sorted(f"{u['gateway']}@{u['cells'][0]}" for u in units))
        self.assertEqual(self.finished, [('a', ['openai>openai']), ('c', ['openai>openai'])])
        err = self.err.getvalue()
        log = str(self.args.state_dir.resolve() / 'run-us-west-2-b1.log')
        self.assertIn('KEPT BOX: b@openai>openai was not pulled', err)
        self.assertIn(f'the KEPT RUNNING line in {log}', err)
        self.assertNotIn('KEPT BOX: b@cohere>openai', err)
        self.assertIn('NETWORK RETAINED: vpc-1 in us-west-2', err)
        self.assertIn('i-kept', err)
        journal = self.args.state_dir.resolve() / 'network-us-west-2-vpc-1.json'
        self.assertIn(f'lib/bench_network.py {journal}', err)
        self.assertTrue(journal.is_file())

    def test_a_kept_box_survives_a_qualification_retry_and_still_fails_the_run(self):
        self.hold_a_box_in_the_network()
        self.kept = {'a@openai>openai'}
        units = self.units('a@openai>openai', 'b@openai>openai')
        self.assertEqual(self.attempt(units, [77, run_field.BQ_RC_REPLACE]), run_field.BQ_RC_REPLACE)
        with mock.patch.object(run_field, 'cleanup', self.cleanup):
            self.assertEqual(self.attempt(units, [0], region='us-east-2'), 1)
        self.assertEqual(self.launched, ['a@openai>openai', 'b@openai>openai', 'b@openai>openai'])
        self.assertEqual(self.finished, [('b', ['openai>openai'])])
        self.assertIn('NOT MERGED: a, ', self.err.getvalue())

    def test_a_box_kept_in_a_rejected_batch_does_not_hide_the_rejection(self):
        self.hold_a_box_in_the_network()
        self.logs = [KEPT_LINE]
        units = self.units('a@openai>openai')
        self.assertEqual(self.attempt(units, [run_field.BQ_RC_REPLACE]), run_field.BQ_RC_REPLACE)
        self.assertIn('NETWORK RETAINED: vpc-1', self.err.getvalue())

    def test_a_network_left_with_an_unexplained_box_is_an_error(self):
        self.hold_a_box_in_the_network()
        for codes in ([1], [0], [run_field.BQ_RC_REPLACE]):
            with self.assertRaisesRegex(RuntimeError, 'Network cleanup incomplete.*still has instances'):
                self.attempt(self.units('a@openai>openai'), codes)

    def test_a_kept_box_does_not_excuse_another_cleanup_failure(self):
        self.kept = {'a@openai>openai'}
        with mock.patch.object(run_field, 'cleanup', mock.Mock(side_effect=ValueError('access denied'))), \
                self.assertRaisesRegex(RuntimeError, 'access denied'):
            self.attempt(self.units('a@openai>openai'), [77])

    def test_per_gateway_placement_retains_the_network_of_a_kept_box(self):
        self.assertEqual(self.per_gateway([run_field.BQ_RC_REPLACE]), run_field.BQ_RC_REPLACE)
        self.hold_a_box_in_the_network()
        for rc, log in ((1, KEPT_LINE), (77, ''), (run_field.BQ_RC_REPLACE, KEPT_LINE)):
            with self.subTest(rc=rc):
                self.assertEqual(self.per_gateway([rc], [log]), 1)
                self.assertIn('NETWORK RETAINED: vpc-1 in us-west-2', self.err.getvalue())
        with self.assertRaisesRegex(RuntimeError, 'Network cleanup incomplete: us-west-2: Network still has instances'):
            self.per_gateway([1, 1], [KEPT_LINE, ''], ['us-east-2', 'us-west-2'])
        self.assertIn('NETWORK RETAINED: vpc-1 in us-east-2', self.err.getvalue())

    def test_the_summary_covers_every_attempt(self):
        units = self.units('a@openai>openai', 'b@openai>openai')
        self.history.return_value.returncode = 1
        self.assertEqual(self.attempt(units, [0, run_field.BQ_RC_REPLACE]), run_field.BQ_RC_REPLACE)
        self.history.return_value.returncode = 0
        self.assertEqual(self.attempt(units, [0], region='us-east-2'), 1, "the first attempt's history row is lost")
        listings = sorted((self.root / 'results/box-qualify').glob('measured-files-*.txt'))
        self.assertEqual(len(listings), 2)
        self.assertIn(f'merged 2 gateway snapshot(s); completion list {listings[0]}, {listings[1]}', self.out.getvalue())

    def test_an_interrupt_during_the_cleanup_does_not_abandon_it(self):
        finished = []
        def interrupted(*_):
            raise OSError('interrupted')
        def cleanup(*_):
            signal.raise_signal(signal.SIGINT)
            finished.append(True)
        self.addCleanup(signal.signal, signal.SIGINT, signal.signal(signal.SIGINT, interrupted))
        with mock.patch.object(run_field, 'cleanup', cleanup):
            self.assertEqual(self.attempt(self.units('a@openai>openai'), [1]), 1)
        self.assertEqual(finished, [True])
        self.assertIs(signal.getsignal(signal.SIGINT), interrupted)

    def test_the_runs_own_vpc_does_not_make_its_region_look_full(self):
        self.last_vpc_slot = True
        self.assertEqual(self.attempt(self.units('a@openai>openai'), [0]), 0)


class FinishGateway(unittest.TestCase):
    def test_pieces_come_from_the_attempt_that_measured_them(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'results/snapshots').mkdir(parents=True)
            units = []
            for n, cell in enumerate(['openai>openai', 'cohere>openai']):
                piece = root / f'attempt{n}' / 'gw' / run_field.per_cell.slug([cell])
                piece.mkdir(parents=True)
                (piece / 'result_gw_x.json').write_text('{}')
                units.append({'gateway': 'gw', 'cells': [cell], 'out': str(root / f'attempt{n}')})
            with mock.patch.object(run_field, 'ROOT', root), contextlib.redirect_stdout(io.StringIO()), \
                    mock.patch.object(run_field.merge_cells, 'merge', return_value={'gateway': 'gw', 'measured_at': 't'}) as merge:
                run_field.finish_gateway('gw', units, root / 'attempt1', 'run', None, None, 'e' * 40, None)
        self.assertEqual([Path(piece[0]).parts[-4] for piece in merge.call_args.args[0]], ['attempt0', 'attempt1'])


if __name__ == '__main__':
    unittest.main()
