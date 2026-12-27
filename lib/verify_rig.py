#!/usr/bin/env python3
"""Reject mismatched, incomplete, or non-glibc instrument bundles before paying for EC2."""
import hashlib
from pathlib import Path
import sys

_GLIBC_INTERP = {
    'arm64': 'ld-linux-aarch64.so.1',
    'aarch64': 'ld-linux-aarch64.so.1',
    'x86_64': 'ld-linux-x86-64.so.2',
    'amd64': 'ld-linux-x86-64.so.2',
    'x86': 'ld-linux-x86-64.so.2',
}


def elf_interpreter(data):
    """Return the PT_INTERP string from a 64-bit little-endian ELF, or None if static."""
    if len(data) < 64:
        return None
    e_phoff = int.from_bytes(data[32:40], 'little')
    e_phentsize = int.from_bytes(data[54:56], 'little')
    e_phnum = int.from_bytes(data[56:58], 'little')
    if e_phentsize < 56:
        return None
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        if off + 56 > len(data):
            break
        p_type = int.from_bytes(data[off:off + 4], 'little')
        if p_type == 3:  # PT_INTERP
            p_offset = int.from_bytes(data[off + 8:off + 16], 'little')
            p_filesz = int.from_bytes(data[off + 32:off + 40], 'little')
            if p_offset + p_filesz <= len(data):
                return data[p_offset:p_offset + p_filesz].rstrip(b'\x00').decode('ascii', errors='replace')
    return None


def _expected_pair(root, arch):
    if arch in ('x86', 'amd64', 'x86_64'):
        for suffix in (arch, 'amd64', 'x86', 'x86_64'):
            if (root / f'otb-{suffix}').is_file() and (root / f'mock-{suffix}').is_file():
                return {f'otb-{suffix}', f'mock-{suffix}'}
    return {f'otb-{arch}', f'mock-{arch}'}


def verify(directory, commit, arch):
    root = Path(directory)
    if (root / 'engine-commit').read_text().strip() != commit:
        raise ValueError('Artifact commit differs from ENGINE_PIN')
    expected = _expected_pair(root, arch)
    seen = set()
    for line in (root / 'SHA256SUMS').read_text().splitlines():
        digest, name = line.split()
        name = Path(name).name
        if name not in expected or name in seen:
            raise ValueError('unexpected or duplicate rig file')
        data = (root / name).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError(f'checksum mismatch: {name}')
        machine = {'arm64': 183, 'aarch64': 183, 'x86_64': 62, 'amd64': 62, 'x86': 62}[arch]
        if data[:6] != b'\x7fELF\x02\x01' or int.from_bytes(data[18:20], 'little') != machine:
            raise ValueError(f'wrong executable architecture: {name}')
        interp = elf_interpreter(data)
        expected_interp = _GLIBC_INTERP[arch]
        if not interp or 'musl' in interp.lower() or not interp.endswith('/' + expected_interp):
            raise ValueError(
                f'rig binary must be dynamically linked against glibc ({expected_interp}), '
                f'not musl/static: {name} (interp={interp!r})'
            )
        seen.add(name)
    if seen != expected:
        raise ValueError('incomplete rig bundle')


if __name__ == '__main__':
    verify(*sys.argv[1:])
