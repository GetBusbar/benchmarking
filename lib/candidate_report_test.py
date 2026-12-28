import copy
import json
from pathlib import Path
import tempfile
import unittest

import candidate_report
from merge_cells import merge
from merge_cells_test import split, BUSBAR

ROOT = Path(__file__).resolve().parent.parent


class CandidateReport(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.published = json.loads(BUSBAR.read_text())
        cls.calibration = candidate_report.calibration_for(ROOT, cls.published)

    def candidate(self, **rig):
        snap = merge(split(self.published, [['openai>openai']]))
        cell = snap['matrix']['upstreams']['openai']['cells']['openai']
        cell['perf']['added_latency_p99_us'] = 110          # published 88
        for k, v in rig.items():
            snap['rig'][k] = v
        snap['candidate'] = True
        snap['candidate_check'] = {'cells': ['openai>openai'], 'calibration': self.calibration,
                                   'image': {'ref': 'getbusbar/busbar:1.6.0-rc1', 'id': 'sha256:abc'}}
        return snap

    def report(self, cand):
        with tempfile.TemporaryDirectory() as d:
            cp = Path(d) / 'cand.json'
            cp.write_text(json.dumps(cand))
            return candidate_report.compare(ROOT, cand, cp, self.published, BUSBAR, ['openai>openai']), cp

    def test_the_published_calibration_is_resolved_by_the_baseline_rule(self):
        self.assertEqual(self.calibration, '2026-11-09-c4965b2b-arm64.json')

    def test_a_fractional_calibration_median_matches_its_rounded_baseline(self):
        snap = {'rig': {'engine': {'commit': 'e'}, 'mock': {'sha256': 'm'}, 'box_qualify': {'baseline_rps': 101.0}}}
        with tempfile.TemporaryDirectory() as d:
            calibrations = Path(d) / 'results/calibrations'
            calibrations.mkdir(parents=True)
            (calibrations / 'c.json').write_text(json.dumps(
                {'engine_commit': 'e', 'mock_sha256': 'm', 'observations': [{'rps': 100.0}, {'rps': 101.5}]}))
            self.assertEqual(candidate_report.calibration_for(d, snap), 'c.json')
            snap['rig']['box_qualify']['baseline_rps'] = 102.0
            self.assertIsNone(candidate_report.calibration_for(d, snap))

    def test_same_instrument_is_comparable_and_differences_are_plain_arithmetic(self):
        report, _ = self.report(self.candidate())
        self.assertTrue(report['verdict']['comparable'], report['verdict'])
        row = next(r for r in report['metrics'] if r['metric'] == 'perf.added_latency_p99_us')
        self.assertEqual((row['published'], row['candidate'], row['abs_diff']), (88, 110, 22))
        self.assertAlmostEqual(row['pct_diff'], 25.0)
        same = next(r for r in report['metrics'] if r['metric'] == 'perf.added_latency_p50_us')
        self.assertEqual(same['abs_diff'], 0)
        self.assertTrue(any(r['metric'].startswith('perf.frontier[') for r in report['metrics']))
        self.assertTrue(any(r['metric'].startswith('memory.') for r in report['metrics']))
        self.assertEqual(report['candidate']['image_digest']['id'], 'sha256:abc')
        self.assertEqual(report['candidate']['boxes'][0]['instance_id'], 'i-00000000000000000')
        self.assertEqual(report['published']['qualification'][0]['observed_rps'], 94702.0)

    def test_a_different_engine_names_exactly_what_differs(self):
        engine = copy.deepcopy(self.published['rig']['engine'])
        engine['commit'] = 'fe27cc5aeae4479ac61efc577014f8cb2c9a759b'
        report, _ = self.report(self.candidate(engine=engine))
        self.assertFalse(report['verdict']['comparable'])
        why = report['verdict']['cells']['openai>openai']['differs']
        self.assertEqual(len(why), 1)
        self.assertIn('engine commit: published c4965b2b', why[0])

    def test_a_changed_definition_makes_only_its_section_incomparable(self):
        cand = self.candidate()
        cand['definitions'] = dict(cand['definitions'], memory='changed')
        report, _ = self.report(cand)
        rows = {r['metric']: r for r in report['metrics']}
        self.assertFalse(rows['memory.idle_rss_mib']['comparable'])
        self.assertTrue(rows['perf.added_latency_p99_us']['comparable'])

    def test_markdown_and_json_are_written(self):
        cand = self.candidate()
        with tempfile.TemporaryDirectory() as d:
            cp = Path(d) / 'cand.json'
            cp.write_text(json.dumps(cand))
            candidate_report.main([str(cp), '--published', str(BUSBAR), '--out', str(Path(d) / 'report')])
            md = (Path(d) / 'report.md').read_text()
            self.assertIn('Verdict: **comparable**', md)
            self.assertIn('| openai>openai | perf.added_latency_p99_us | 88 | 110 | 22 | 25 | yes |', md)
            self.assertTrue(json.loads((Path(d) / 'report.json').read_text())['verdict']['comparable'])

    def test_the_published_side_is_the_run_the_board_takes_the_cell_from(self):
        base, rerun = 'result_busbar_2026-12-01T00-00-00Z.json', 'result_busbar_2026-12-02T00-00-00Z.json'
        def cells(served):
            return {'matrix': {'upstreams': {'openai': {'cells': {'openai': {'served': served}, 'cohere': {'served': True}}}}}}
        with tempfile.TemporaryDirectory() as d:
            (Path(d) / 'results/snapshots').mkdir(parents=True)
            (Path(d) / 'site').mkdir()
            for name, served in ((base, True), (rerun, 'untestable')):
                (Path(d) / 'results/snapshots' / name).write_text(json.dumps(cells(served)))
            def picked(*named):
                return candidate_report.published_for(d, 'busbar', named)[0].name
            # The re-run lost openai>openai to the rig, so the board layered only its cohere>openai cell.
            layered = dict(cells(True), snapshot_file=base)
            layered['matrix']['upstreams']['openai']['cells']['cohere']['__run'] = {'file': rerun}
            (Path(d) / 'site/data.json').write_text(json.dumps({'gateways': [{'key': 'busbar', **layered}]}))
            self.assertEqual(picked('openai>openai'), base)
            self.assertEqual(picked('cohere>openai'), rerun)
            (Path(d) / 'site/data.json').write_text(json.dumps({'gateways': [{'key': 'kong', 'snapshot_file': 'x.json'}]}))
            self.assertEqual(picked('openai>openai'), rerun)

    def test_an_unstamped_snapshot_is_refused(self):
        with tempfile.TemporaryDirectory() as d:
            cp = Path(d) / 'x.json'
            cp.write_text(json.dumps({'gateway': 'busbar'}))
            with self.assertRaises(SystemExit):
                candidate_report.main([str(cp), '--out', str(Path(d) / 'r')])


if __name__ == '__main__':
    unittest.main()
