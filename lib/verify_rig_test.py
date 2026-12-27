import hashlib
import os
import tempfile
import unittest
from pathlib import Path
from verify_rig import verify
from aws_sdk import request, parse_options


def _make_elf64(machine=183, interp=b'/lib/ld-linux-aarch64.so.1\x00'):
    hdr = bytearray(64)
    hdr[0:6] = b'\x7fELF\x02\x01'
    hdr[18:20] = machine.to_bytes(2, 'little')
    if interp is None:
        return bytes(hdr)
    phoff = 64
    phentsize = 56
    phnum = 1
    hdr[32:40] = phoff.to_bytes(8, 'little')
    hdr[54:56] = phentsize.to_bytes(2, 'little')
    hdr[56:58] = phnum.to_bytes(2, 'little')
    phdr = bytearray(phentsize)
    phdr[0:4] = (3).to_bytes(4, 'little')  # PT_INTERP
    interp_off = phoff + phentsize
    phdr[8:16] = interp_off.to_bytes(8, 'little')
    phdr[32:40] = len(interp).to_bytes(8, 'little')
    return bytes(hdr) + bytes(phdr) + interp


class RigTests(unittest.TestCase):
    def _write_bundle(self, root, binary, commit='a' * 40):
        (root / 'engine-commit').write_text(commit)
        for name in ['otb-arm64', 'mock-arm64']:
            (root / name).write_bytes(binary)
        (root / 'SHA256SUMS').write_text(
            ''.join(f'{hashlib.sha256(binary).hexdigest()}  rig/{name}\n' for name in ['otb-arm64', 'mock-arm64'])
        )

    def test_bundle_rejects_tampering_and_wrong_commit(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as tmp:
            root = Path(tmp)
            binary = _make_elf64()
            self._write_bundle(root, binary)
            verify(root, 'a' * 40, 'arm64')
            with self.assertRaises(ValueError):
                verify(root, 'b' * 40, 'arm64')
            (root / 'mock-arm64').write_bytes(binary + b'bad')
            with self.assertRaises(ValueError):
                verify(root, 'a' * 40, 'arm64')

    def test_bundle_rejects_static_and_musl_binaries(self):
        for label, binary in [
            ('static', _make_elf64(interp=None)),
            ('musl', _make_elf64(interp=b'/lib/ld-musl-aarch64.so.1\x00')),
        ]:
            with self.subTest(label=label):
                with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as tmp:
                    root = Path(tmp)
                    self._write_bundle(root, binary)
                    with self.assertRaisesRegex(ValueError, 'glibc'):
                        verify(root, 'a' * 40, 'arm64')

    def test_sdk_launch_has_imdsv2_and_one_instance(self):
        r=request('run-instances',parse_options(['--image-id','ami-test','--instance-type','m7g.4xlarge']))
        self.assertEqual(r['MaxCount'],1)
        self.assertEqual(r['MetadataOptions']['HttpTokens'],'required')
    def test_security_group_tagged_on_create(self):
        r=request('create-security-group',parse_options(['--group-name','gateway-bench-test']))
        self.assertIn({'Key':'purpose','Value':'gateway-bench'},r['TagSpecifications'][0]['Tags'])
        self.assertIn({'Key':'managed-by','Value':'gateway-bench'},r['TagSpecifications'][0]['Tags'])
    def test_unknown_options_fail_closed(self):
        with self.assertRaises(ValueError): request('run-instances',parse_options(['--profile','other']))
    def test_x86_and_amd64_rig_bundle_and_m7a_instance(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as tmp:
            root = Path(tmp)
            (root / 'engine-commit').write_text('a' * 40)
            binary = _make_elf64(machine=62, interp=b'/lib64/ld-linux-x86-64.so.2\x00')
            for name in ['otb-amd64', 'mock-amd64']:
                (root / name).write_bytes(binary)
            (root / 'SHA256SUMS').write_text(
                ''.join(f'{hashlib.sha256(binary).hexdigest()}  rig/{name}\n' for name in ['otb-amd64', 'mock-amd64'])
            )
            verify(root, 'a' * 40, 'x86')
            verify(root, 'a' * 40, 'amd64')
        r_m7a = request('run-instances', parse_options(['--image-id', 'ami-test', '--instance-type', 'm7a.4xlarge']))
        self.assertEqual(r_m7a['InstanceType'], 'm7a.4xlarge')
        self.assertEqual(r_m7a['MetadataOptions']['HttpTokens'], 'required')
        script = (Path(__file__).resolve().parents[1] / 'run-on-ec2.sh').read_text()
        self.assertIn('m7g.4xlarge|m7i.4xlarge|m7a.4xlarge', script)
        self.assertIn('CPU_LABEL="AMD EPYC (Genoa)"', script)

    def test_sdk_spot_instance_market_options(self):
        j = '{"MarketType":"spot","SpotOptions":{"SpotInstanceType":"one-time","InstanceInterruptionBehavior":"terminate"}}'
        r1 = request('run-instances', parse_options(['--image-id', 'ami-test', '--instance-type', 'm7g.4xlarge', '--instance-market-options', j]))
        r2 = request('run-instances', parse_options(['--image-id', 'ami-test', '--instance-type', 'm7g.4xlarge', '--instance-market-options', 'MarketType=spot,SpotOptions={SpotInstanceType=one-time,InstanceInterruptionBehavior=terminate}']))
        self.assertEqual(r1['InstanceMarketOptions'], r2['InstanceMarketOptions'])
        self.assertEqual(r1['InstanceMarketOptions']['MarketType'], 'spot')
        with self.assertRaises(ValueError):
            request('run-instances', parse_options(['--instance-market-options', '{"MarketType":"capacity-block"}']))
        script = (Path(__file__).resolve().parent.parent / 'run-on-ec2.sh').read_text()
        self.assertIn('"Encrypted":true', script)
        self.assertIn('--instance-market-options', script)

if __name__=='__main__': unittest.main()
