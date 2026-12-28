import hashlib
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from qualification_baseline import MIN_QUALIFY_RPS, calibration_file, median_for, resolve


class BaselineTests(unittest.TestCase):
    def record(self,engine='new',mock='mock',rate=100,outcome='pass',instance='m7a.4xlarge'):
        return {'hardware':f'AWS {instance} (test)','rig':{'engine':{'commit':engine},'mock':{'sha256':mock},'box_qualify':{'observed_rps':rate,'outcome':outcome}}}
    def test_old_instrument_and_failed_boxes_cannot_seed_new_baseline(self):
        rows=[self.record(engine='old',rate=500),self.record(mock='old',rate=500),self.record(rate=1,outcome='fail'),self.record(rate=90),self.record(rate=110)]
        self.assertEqual(median_for(rows,'new','mock','m7a.4xlarge'),100)
        self.assertIsNone(median_for(rows,'unknown','mock','m7a.4xlarge'))
    def test_another_instance_type_is_not_a_reference(self):
        rows=[self.record(rate=100,instance='m7i.4xlarge'),self.record(rate=400)]
        self.assertEqual(median_for(rows,'new','mock','m7a.4xlarge'),400)
        self.assertEqual(median_for(rows,'new','mock','m7i.4xlarge'),100)
        self.assertIsNone(median_for(rows,'new','mock','m7g.4xlarge'))
    def test_absence_is_not_zero_or_a_valid_reference(self):
        self.assertIsNone(median_for([self.record(rate=None),self.record(rate=True),self.record(rate=0)],'new','mock','m7a.4xlarge'))
    def test_every_box_of_a_per_cell_run_is_an_observation(self):
        boxes=[self.record(rate=90),self.record(rate=110),self.record(rate=500,engine='old'),self.record(rate=1,outcome='fail')]
        merged={**self.record(rate=None),'cell_runs':[{'cells':['openai>openai'],'rig':b['rig']} for b in boxes]}
        self.assertEqual(median_for([merged],'new','mock','m7a.4xlarge'),100)
        self.assertEqual(median_for([merged,self.record(rate=120)],'new','mock','m7a.4xlarge'),110)
        self.assertIsNone(median_for([merged],'new','mock','m7g.4xlarge'))
    def test_calibration_file_prefers_newest_matching_calibration(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as td:
            root = Path(td)
            (root / 'results' / 'calibrations').mkdir(parents=True)
            rig = root / 'rig'
            rig.mkdir()
            (rig / 'mock-arm64').write_bytes(b'm')
            (rig / 'otb-arm64').write_bytes(b'o')
            msha = hashlib.sha256(b'm').hexdigest()
            osha = hashlib.sha256(b'o').hexdigest()
            base = {'engine_commit': 'eng1', 'mock_sha256': msha, 'load_generator_sha256': osha, 'instance_type': 'm7g.4xlarge'}
            (root / 'results' / 'calibrations' / '2026-11-10-eng1-arm64.json').write_text(json.dumps({**base, 'observations': [{'rps': 450000, 'fail': 0}]}))
            (root / 'results' / 'calibrations' / '2026-12-22-eng1-arm64.json').write_text(json.dumps({**base, 'observations': [{'rps': 485000, 'fail': 0}]}))
            picked = calibration_file(root, rig, 'eng1', 'arm64', 'm7g.4xlarge')
            self.assertEqual(picked.name, '2026-12-22-eng1-arm64.json')

    def test_x86_and_m7a_calibration_file_lookup(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as td:
            root = Path(td)
            (root / 'results' / 'calibrations').mkdir(parents=True)
            rig = root / 'rig'
            rig.mkdir()
            (rig / 'mock-x86').write_bytes(b'mx')
            (rig / 'otb-x86').write_bytes(b'ox')
            msha = hashlib.sha256(b'mx').hexdigest()
            osha = hashlib.sha256(b'ox').hexdigest()
            base = {'engine_commit': 'eng1', 'mock_sha256': msha, 'load_generator_sha256': osha, 'instance_type': 'm7a.4xlarge'}
            (root / 'results' / 'calibrations' / '2026-12-26-eng1-m7a.json').write_text(json.dumps({**base, 'observations': [{'rps': 410000, 'fail': 0}]}))
            picked = calibration_file(root, rig, 'eng1', 'x86', 'm7a.4xlarge')
            self.assertEqual(picked.name, '2026-12-26-eng1-m7a.json')

    def test_resolve_rejects_calibration_below_hard_floor(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as tmp:
            root = Path(tmp)
            rig_dir = root / 'rig'
            cal_dir = root / 'results' / 'calibrations'
            rig_dir.mkdir(parents=True)
            cal_dir.mkdir(parents=True)
            mock_bytes = b'mock-bin'
            otb_bytes = b'otb-bin'
            (rig_dir / 'mock-arm64').write_bytes(mock_bytes)
            (rig_dir / 'otb-arm64').write_bytes(otb_bytes)
            cal = {
                'engine_commit': 'a' * 40,
                'mock_sha256': hashlib.sha256(mock_bytes).hexdigest(),
                'load_generator_sha256': hashlib.sha256(otb_bytes).hexdigest(),
                'instance_type': 'm7g.4xlarge',
                'observations': [{'rps': 94_000, 'fail': 0}, {'rps': 95_000, 'fail': 0}],
            }
            (cal_dir / 'slow.json').write_text(json.dumps(cal))
            with self.assertRaisesRegex(ValueError, str(MIN_QUALIFY_RPS)):
                resolve(root, rig_dir, 'a' * 40, 'arm64', 'm7g.4xlarge')

            cal['observations'] = [{'rps': 460_000, 'fail': 0}, {'rps': 480_000, 'fail': 0}]
            (cal_dir / 'slow.json').write_text(json.dumps(cal))
            self.assertEqual(resolve(root, rig_dir, 'a' * 40, 'arm64', 'm7g.4xlarge'), 470_000)

    def test_the_operators_floor_reaches_the_controller(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as tmp:
            root = Path(tmp)
            (root / 'rig').mkdir()
            (root / 'results/calibrations').mkdir(parents=True)
            for name in ('mock-arm64', 'otb-arm64'):
                (root / 'rig' / name).write_bytes(name.encode())
            (root / 'results/calibrations/small.json').write_text(json.dumps({
                'engine_commit': 'eng1', 'mock_sha256': hashlib.sha256(b'mock-arm64').hexdigest(),
                'load_generator_sha256': hashlib.sha256(b'otb-arm64').hexdigest(),
                'instance_type': 'm7g.xlarge', 'observations': [{'rps': 250_000, 'fail': 0}]}))
            def launch(floor):
                return subprocess.run([sys.executable, str(Path(__file__).with_name('qualification_baseline.py')),
                                       str(root), str(root / 'rig'), 'eng1', 'arm64', 'm7g.xlarge'],
                                      env={**os.environ, 'OTB_QUALIFY_MIN_RPS': floor}, capture_output=True, text=True)
            accepted = launch('200000')
            self.assertEqual((accepted.returncode, accepted.stdout), (0, '250000'), accepted.stderr)
            for floor in ('', '300000'):  # run-on-ec2.sh reads an empty value as the default too
                refused = launch(floor)
                self.assertNotEqual(refused.returncode, 0)
                self.assertIn('floor of 300000 RPS', refused.stderr)


if __name__ == '__main__':
    unittest.main()
