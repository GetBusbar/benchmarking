import hashlib
import json
import os
import tempfile
import unittest
from pathlib import Path
from qualification_baseline import MIN_QUALIFY_RPS, median_for, resolve


class BaselineTests(unittest.TestCase):
    def record(self, engine='new', mock='mock', rate=100, outcome='pass'):
        return {'rig': {'engine': {'commit': engine}, 'mock': {'sha256': mock}, 'box_qualify': {'observed_rps': rate, 'outcome': outcome}}}

    def test_old_instrument_and_failed_boxes_cannot_seed_new_baseline(self):
        rows = [self.record(engine='old', rate=500), self.record(mock='old', rate=500), self.record(rate=1, outcome='fail'), self.record(rate=90), self.record(rate=110)]
        self.assertEqual(median_for(rows, 'new', 'mock'), 100)
        self.assertIsNone(median_for(rows, 'unknown', 'mock'))

    def test_absence_is_not_zero_or_a_valid_reference(self):
        self.assertIsNone(median_for([self.record(rate=None), self.record(rate=True), self.record(rate=0)], 'new', 'mock'))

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


if __name__ == '__main__':
    unittest.main()
