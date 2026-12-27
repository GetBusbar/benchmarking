#!/usr/bin/env python3
"""Resolve qualification history only for the exact instrument being launched."""
import hashlib
import json
import os
from pathlib import Path
import statistics
import sys

# Hard direct c=32 box_qualify floor (target 400k-500k on m7g.4xlarge glibc rig).
# Prevents a slow rig rebuild (such as the musl allocator regression) from ever being silently
# re-baselined against itself.
MIN_QUALIFY_RPS = 300_000


def check_floor(value, source, min_rps=MIN_QUALIFY_RPS):
    if value is not None and value < min_rps:
        raise ValueError(
            f'Qualification baseline from {source} is {value:.0f} RPS, below hard direct c=32 '
            f'floor of {min_rps:.0f} RPS (target 400k-500k); refusing to re-baseline a slow rig'
        )
    return value


def median_for(records, engine, mock_sha, instance_type):
    values=[]
    for record in records:
        # run-on-ec2.sh stamps "AWS <instance type> (...)"; every amd64 type runs the same mock binary.
        if not str(record.get('hardware') or '').startswith(f'AWS {instance_type} '):
            continue
        # A merged per-cell snapshot keeps each box's own observation in cell_runs[] (lib/merge_cells.py).
        for box in record.get('cell_runs') or [record]:
            rig=box.get('rig') or {}
            if (rig.get('engine') or {}).get('commit') != engine or (rig.get('mock') or {}).get('sha256') != mock_sha:
                continue
            q=rig.get('box_qualify') or {};value=q.get('observed_rps')
            if q.get('outcome') in ('pass','seed') and isinstance(value,(int,float)) and not isinstance(value,bool) and value>0:
                values.append(value)
    return statistics.median(values) if values else None


def _rig_binary_path(rig_dir, prefix, arch):
    norm = {"aarch64": "arm64", "graviton": "arm64", "x86": "amd64", "x86_64": "amd64", "amd": "amd64", "epyc": "amd64"}.get(arch, arch)
    candidates = [norm]
    if norm == "amd64":
        candidates.extend(["x86", "x86_64"])
    for cand in candidates:
        p = rig_dir / f'{prefix}-{cand}'
        if p.is_file():
            return p
    return rig_dir / f'{prefix}-{norm}'


def calibration_file(root, rig_dir, engine, arch, instance_type):
    """The frozen control calibration matching this exact instrument, or None."""
    mock=hashlib.sha256(_rig_binary_path(rig_dir, 'mock', arch).read_bytes()).hexdigest()
    loadgen=hashlib.sha256(_rig_binary_path(rig_dir, 'otb', arch).read_bytes()).hexdigest()
    for path in sorted((root/'results/calibrations').glob('*.json'), reverse=True):
        c=json.loads(path.read_text())
        if (c.get('engine_commit'),c.get('mock_sha256'),c.get('load_generator_sha256'),c.get('instance_type')) == (engine,mock,loadgen,instance_type):return path
    return None


def resolve(root, rig_dir, engine, arch, instance_type, min_rps=MIN_QUALIFY_RPS):
    mock=hashlib.sha256(_rig_binary_path(rig_dir, 'mock', arch).read_bytes()).hexdigest()
    # A frozen control calibration takes precedence over moving field history.
    path=calibration_file(root,rig_dir,engine,arch,instance_type)
    if path is not None:
        c=json.loads(path.read_text())
        observations=c['observations']
        if not observations or any(o.get('fail') != 0 or not isinstance(o.get('rps'),(int,float)) or o['rps']<=0 for o in observations):raise ValueError('Invalid calibration observations')
        value=statistics.median(o['rps'] for o in observations)
        check_floor(value, path.name, min_rps=min_rps)
        print(f'Qualification calibration: {path.name}; exact engine and binary hashes; {len(observations)} clean control windows',file=sys.stderr)
        return value
    records=[]
    for path in (root/'results/snapshots').glob('result_*.json'):
        try:records.append(json.loads(path.read_text()))
        except (ValueError,OSError):continue
    value=median_for(records,engine,mock,instance_type)
    return check_floor(value, 'snapshot history', min_rps=min_rps)

if __name__=='__main__':
    # run-on-ec2.sh hands the same floor to the engine on the box.
    value=resolve(Path(sys.argv[1]),Path(sys.argv[2]),*sys.argv[3:],min_rps=float(os.environ.get('OTB_QUALIFY_MIN_RPS') or MIN_QUALIFY_RPS))
    if value is not None:print(f'{value:.0f}',end='')
