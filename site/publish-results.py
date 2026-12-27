#!/usr/bin/env python3
"""Publish only completed, qualified refresh snapshots listed by the runner."""
import argparse
from datetime import datetime
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess
import tempfile
import time

QUALIFY_FLOOR_PCT = 8.0
QUALIFY_UPPER_SANITY_PCT = 30.0
QUALIFY_MAX_SPREAD_PCT = 15.0


def _check_qualify_entry(q):
    if not isinstance(q, dict) or q.get('outcome') != 'pass':
        raise ValueError('Snapshot did not qualify')
    drift = q.get('drift_pct')
    if drift is not None:
        if isinstance(drift, bool) or not isinstance(drift, (int, float)) or not math.isfinite(drift):
            raise ValueError('Snapshot has malformed box_qualify drift_pct')
        if drift < -(QUALIFY_FLOOR_PCT + 1e-9) or drift > (QUALIFY_UPPER_SANITY_PCT + 1e-9):
            raise ValueError(f'Snapshot box_qualify drift {drift:+.2f}% outside [-{QUALIFY_FLOOR_PCT:g}%, +{QUALIFY_UPPER_SANITY_PCT:g}%]')
    obs, base = q.get('observed_rps'), q.get('baseline_rps')
    if obs is not None and base is not None:
        if isinstance(obs, bool) or isinstance(base, bool) or not isinstance(obs, (int, float)) or not isinstance(base, (int, float)) or base <= 0:
            raise ValueError('Snapshot has malformed box_qualify rates')
        calc = (obs - base) / base * 100.0
        if calc < -(QUALIFY_FLOOR_PCT + 1e-9) or calc > (QUALIFY_UPPER_SANITY_PCT + 1e-9):
            raise ValueError(f'Snapshot computed box_qualify drift {calc:+.2f}% outside [-{QUALIFY_FLOOR_PCT:g}%, +{QUALIFY_UPPER_SANITY_PCT:g}%]')
    spread = q.get('window_spread_pct')
    if spread is not None:
        if isinstance(spread, bool) or not isinstance(spread, (int, float)) or not math.isfinite(spread) or spread > (QUALIFY_MAX_SPREAD_PCT + 1e-9):
            raise ValueError(f'Snapshot box_qualify window_spread_pct {spread} exceeds {QUALIFY_MAX_SPREAD_PCT:g}%')


def _validate_box_qualify(record):
    crs = record.get('cell_runs')
    if isinstance(crs, list) and crs:
        for cr in crs:
            _check_qualify_entry(((cr or {}).get('rig') or {}).get('box_qualify'))
    else:
        _check_qualify_entry(((record.get('rig') or {}).get('box_qualify')))


def _write_immutable(target, raw_bytes, digest):
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=str(target.parent), prefix=f'.{target.name}.', suffix='.tmp')
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, 'wb') as fh:
            fh.write(raw_bytes)
            fh.flush()
            os.fsync(fh.fileno())
        try:
            os.link(tmp_path, target)
        except FileExistsError:
            if hashlib.sha256(target.read_bytes()).hexdigest() != digest:
                raise ValueError('Immutable snapshot filename collision')
    finally:
        try:
            tmp_path.unlink()
        except FileNotFoundError:
            pass


def collect(source, publication, measured_files):
    active=json.loads((publication/'results/active-field.json').read_text())
    selected=[]
    for listing in measured_files:
        if not listing.exists():continue
        for line in listing.read_text().splitlines():
            path=Path(line).resolve()
            if path.parent != (source/'results/snapshots').resolve():raise ValueError('Completion list points outside the snapshot directory')
            raw_bytes=path.read_bytes()
            digest=hashlib.sha256(raw_bytes).hexdigest()
            record=json.loads(raw_bytes.decode('utf-8'));rig=record.get('rig') or {}
            if (rig.get('engine') or {}).get('commit') != active['engine_commit']:continue
            if datetime.fromisoformat(record['measured_at'].replace('Z','+00:00')) < datetime.fromisoformat(active['started_at'].replace('Z','+00:00')):continue
            if record.get('gateway') not in active['gateways']:raise ValueError('Unexpected entrant')
            _validate_box_qualify(record)
            if not record.get('matrix'):raise ValueError('Completed snapshot has no matrix')
            selected.append((path,digest,raw_bytes))
    dedup={}
    for path,digest,raw_bytes in selected:
        dedup[(path,digest)]=raw_bytes
    return [(path,digest,dedup[(path,digest)]) for path,digest in sorted(dedup)]


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--source',type=Path,required=True)
    p.add_argument('--publication',type=Path,required=True)
    p.add_argument('--state',type=Path,required=True)
    p.add_argument('--measured-files',type=Path,nargs='+',required=True)
    p.add_argument('--additional-source',type=Path,nargs=2,action='append',default=[],metavar=('SOURCE','COMPLETION_LIST'),help='Additional batch to publish through the same serialized queue')
    p.add_argument('--watch',action='store_true')
    p.add_argument('command',nargs=argparse.REMAINDER)
    args=p.parse_args();command=args.command
    if command and command[0]=='--':command=command[1:]
    if not command:p.error('Supply a publication command after --')
    source=args.source.resolve();publication=args.publication.resolve()
    batches=[(source,args.measured_files)]+[(extra.resolve(),[listing]) for extra,listing in args.additional_source]
    # Under --watch a run may not have written its list yet; one shot has nothing to wait for.
    missing=[str(listing) for _,listings in batches for listing in listings if not listing.exists()]
    if missing and not args.watch:p.error('Completion list not found: '+', '.join(missing))
    args.state.parent.mkdir(parents=True,exist_ok=True)
    done=set(json.loads(args.state.read_text())) if args.state.exists() else set()
    while True:
        candidates=[(path,digest,raw_bytes) for source,listings in batches for path,digest,raw_bytes in collect(source,publication,listings) if digest not in done]
        if candidates:
            for path,digest,raw_bytes in candidates:
                target=publication/'results/snapshots'/path.name
                _write_immutable(target,raw_bytes,digest)
            result=subprocess.run(command,cwd=publication)
            if result.returncode:
                # Leave evidence on disk for diagnosis, but never mark it published.
                if not args.watch:return result.returncode
                print('Publication failed; retained snapshots will be retried',flush=True)
            else:
                done.update(digest for _,digest,_ in candidates)
                fd, st_tmp = tempfile.mkstemp(dir=str(args.state.parent), prefix=f'.{args.state.name}.', suffix='.writing')
                with os.fdopen(fd, 'w', encoding='utf-8') as fh:
                    fh.write(json.dumps(sorted(done)) + '\n')
                os.replace(st_tmp, args.state)
                print(f'Published {len(candidates)} new validated snapshots',flush=True)
        if not args.watch:return 0
        time.sleep(30)

if __name__=='__main__':raise SystemExit(main())
