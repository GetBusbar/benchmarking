#!/usr/bin/env python3
"""Pre-benchmark median-of-3 box qualification gate and snapshot stamper.

Runs BEFORE any gateway prefetch, container pull, or benchmark sweep so a noisy
AWS instance fails fast in ~3 minutes instead of burning a full 16+ minute
gateway run. Uses the exact same direct mock loadgen command that calibrated
results/calibrations/2026-11-10-d240badd-arm64.json (3 x 8s windows at c=32)
and applies a one-sided degradation floor (>= -band_pct, matching
engine/src/qualify.rs), a generous upper sanity bound (+30%), and an
intra-window spread guard (<= 15%) against the median of the 3 window readings.
"""
import argparse
import json
import math
from pathlib import Path
import re
import statistics
import subprocess
import sys

DEFAULT_CONCURRENCY = 32
DEFAULT_DURATION_S = 8
DEFAULT_WINDOWS = 3
DEFAULT_BAND_PCT = 8.0
DEFAULT_UPPER_SANITY_PCT = 30.0
DEFAULT_MAX_SPREAD_PCT = 15.0
DEFAULT_PATH = '/v1/chat/completions'
BQ_RC_REPLACE = 75

_KV_RE = re.compile(r'([A-Za-z0-9_]+)=([^\s]+)')


def _is_finite_pos(val):
    return isinstance(val, (int, float)) and not isinstance(val, bool) and math.isfinite(val) and val > 0.0


def parse_loadgen_line(output):
    """Parse the final `otb loadgen` stats line into typed numeric fields, or None."""
    if not output:
        return None
    for raw in reversed(output.splitlines()):
        line = raw.strip()
        if not line or 'rps=' not in line or 'fail=' not in line:
            continue
        fields = dict(_KV_RE.findall(line))
        if 'rps' not in fields or 'fail' not in fields:
            continue
        try:
            parsed = {
                'rps': float(fields['rps']),
                'fail': int(fields['fail']),
                'ok': int(fields.get('ok', '0')),
                'p50_ms': float(fields['p50']) if 'p50' in fields else None,
                'p99_ms': float(fields['p99']) if 'p99' in fields else None,
                'rigrefused': int(fields.get('rigrefused', '0')),
                'budgetexceeded': int(fields.get('budgetexceeded', '0')),
                'spawnfailed': int(fields.get('spawnfailed', '0')),
            }
        except ValueError:
            continue
        return parsed
    return None


def evaluate_windows(observations, baseline_rps, band_pct=DEFAULT_BAND_PCT,
                     concurrency=DEFAULT_CONCURRENCY, duration_s=DEFAULT_DURATION_S,
                     upper_sanity_pct=DEFAULT_UPPER_SANITY_PCT, max_spread_pct=DEFAULT_MAX_SPREAD_PCT):
    """Evaluate a sequence of qualification window observations using their median."""
    if not isinstance(band_pct, (int, float)) or isinstance(band_pct, bool) or not math.isfinite(band_pct) or not (0.0 < band_pct <= 20.0):
        raise ValueError(f'band_pct must be in (0, 20], got {band_pct!r}')

    window_count = len(observations)
    clean_rpss = []
    windows_rps = []
    bad_reasons = []

    for idx, obs in enumerate(observations, start=1):
        rc = obs.get('rc', 0)
        rps = obs.get('rps')
        fail = obs.get('fail', 0)
        rigrefused = obs.get('rigrefused', 0)
        budgetexceeded = obs.get('budgetexceeded', 0)
        spawnfailed = obs.get('spawnfailed', 0)
        clean = (
            rc == 0
            and _is_finite_pos(rps)
            and fail == 0
            and rigrefused == 0
            and budgetexceeded == 0
            and spawnfailed == 0
        )
        if clean:
            clean_rpss.append(float(rps))
            windows_rps.append(float(rps))
        else:
            windows_rps.append(float(rps) if _is_finite_pos(rps) else None)
            err = obs.get('error')
            if err:
                bad_reasons.append(f'window {idx}: {err}')
            elif rc != 0:
                bad_reasons.append(f'window {idx}: loadgen exited {rc}')
            elif not _is_finite_pos(rps):
                bad_reasons.append(f'window {idx}: missing or non-positive rps')
            else:
                bad_reasons.append(
                    f'window {idx}: unclean counters (fail={fail}, rigrefused={rigrefused}, '
                    f'budgetexceeded={budgetexceeded}, spawnfailed={spawnfailed})'
                )

    base = None
    if baseline_rps is not None:
        if not _is_finite_pos(baseline_rps):
            raise ValueError(f'baseline_rps must be a positive finite number, got {baseline_rps!r}')
        base = float(baseline_rps)

    verdict = {
        'outcome': 'fail',
        'band_pct': float(band_pct),
        'band_mode': 'one_sided_floor',
        'upper_sanity_pct': float(upper_sanity_pct),
        'max_spread_pct': float(max_spread_pct),
        'method': f'median_of_{window_count}',
        'concurrency': int(concurrency),
        'duration_seconds': int(duration_s),
        'window_count': window_count,
        'windows_rps': windows_rps,
        'window_spread_pct': None,
        'observed_rps': None,
        'observed_absent_reason': None,
        'observed_absent_detail': None,
        'baseline_rps': base,
        'drift_pct': None,
        'baseline_samples': 1 if base is not None else 0,
        'observations': observations,
    }

    if window_count == 0 or bad_reasons:
        verdict['outcome'] = 'fail'
        verdict['observed_absent_reason'] = 'not_measured'
        verdict['observed_absent_detail'] = '; '.join(bad_reasons) if bad_reasons else 'no qualification windows ran'
        return verdict

    median_rps = float(statistics.median(clean_rpss))
    verdict['observed_rps'] = median_rps
    spread_pct = ((max(clean_rpss) - min(clean_rpss)) / median_rps * 100.0) if len(clean_rpss) > 1 else 0.0
    verdict['window_spread_pct'] = round(spread_pct, 4)

    if spread_pct > float(max_spread_pct) + 1e-9:
        verdict['outcome'] = 'fail'
        verdict['observed_absent_reason'] = 'unstable_windows'
        verdict['observed_absent_detail'] = f'window spread {spread_pct:.2f}% exceeds {max_spread_pct:g}% ceiling'
        if base is not None:
            verdict['drift_pct'] = (median_rps - base) / base * 100.0
        return verdict

    if base is None:
        verdict['outcome'] = 'seed'
        verdict['drift_pct'] = None
        return verdict

    drift_pct = (median_rps - base) / base * 100.0
    verdict['drift_pct'] = drift_pct
    if -(float(band_pct) + 1e-9) <= drift_pct <= float(upper_sanity_pct) + 1e-9:
        verdict['outcome'] = 'pass'
    else:
        verdict['outcome'] = 'fail'
    return verdict


def _default_runner(cmd):
    p = subprocess.run(cmd, capture_output=True, text=True)
    return p.returncode, (p.stdout or '') + '\n' + (p.stderr or '')


def run_preflight(otb_bin, mock_addr, path=DEFAULT_PATH, concurrency=DEFAULT_CONCURRENCY,
                  duration_s=DEFAULT_DURATION_S, windows=DEFAULT_WINDOWS, load_cores='',
                  baseline_rps=None, band_pct=DEFAULT_BAND_PCT, out_path=None, runner=None):
    """Run N direct loadgen windows against mock, write verdict JSON, return 0 on pass/seed or 75 on fail."""
    if windows < 1:
        raise ValueError(f'windows must be >= 1, got {windows}')
    run_cmd = runner or _default_runner
    base_cmd = []
    if load_cores:
        base_cmd.extend(['taskset', '-c', str(load_cores)])
    base_cmd.extend([str(otb_bin), 'loadgen', str(mock_addr), str(path), str(int(concurrency)), str(int(duration_s))])

    observations = []
    for idx in range(1, int(windows) + 1):
        try:
            rc, output = run_cmd(base_cmd)
        except OSError as exc:
            observations.append({'window': idx, 'rc': 127, 'rps': None, 'fail': 0, 'clean': False, 'error': str(exc)})
            continue
        parsed = parse_loadgen_line(output)
        if parsed is None:
            observations.append({
                'window': idx,
                'rc': rc,
                'rps': None,
                'fail': 0,
                'clean': False,
                'error': f'unparseable loadgen output (rc={rc})',
            })
            continue
        clean = (
            rc == 0
            and _is_finite_pos(parsed['rps'])
            and parsed['fail'] == 0
            and parsed['rigrefused'] == 0
            and parsed['budgetexceeded'] == 0
            and parsed['spawnfailed'] == 0
        )
        observations.append({'window': idx, 'rc': rc, 'clean': clean, **parsed})

    verdict = evaluate_windows(
        observations,
        baseline_rps=baseline_rps,
        band_pct=band_pct,
        concurrency=concurrency,
        duration_s=duration_s,
    )

    if out_path is not None:
        out_p = Path(out_path)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        tmp_p = out_p.with_suffix(out_p.suffix + '.tmp')
        tmp_p.write_text(json.dumps(verdict, indent=2) + '\n', encoding='utf-8')
        tmp_p.replace(out_p)

    win_str = ', '.join(f'{r:.0f}' if r is not None else 'err' for r in verdict['windows_rps'])
    if verdict['outcome'] == 'pass':
        print(
            f"[qualify] PASS: {verdict['method']} observed={verdict['observed_rps']:.0f} rps "
            f"(windows=[{win_str}], spread={verdict.get('window_spread_pct', 0.0):.2f}%) "
            f"vs baseline={verdict['baseline_rps']:.0f} rps "
            f"(drift={verdict['drift_pct']:+.2f}%, floor=-{verdict['band_pct']:g}%, upper=+{verdict.get('upper_sanity_pct', DEFAULT_UPPER_SANITY_PCT):g}%)",
            flush=True,
        )
        return 0, verdict
    if verdict['outcome'] == 'seed':
        print(
            f"[qualify] SEED: {verdict['method']} observed={verdict['observed_rps']:.0f} rps "
            f"(windows=[{win_str}]); no baseline yet",
            flush=True,
        )
        return 0, verdict

    compact = json.dumps({k: v for k, v in verdict.items() if k != 'observations'}, separators=(',', ':'))
    print(f'BOX_QUALIFICATION_FAILED: {compact}', flush=True)
    return BQ_RC_REPLACE, verdict


def build_stamped_box_qualify(existing, verdict):
    """Merge the preflight median-of-3 verdict with the engine's single-window record."""
    existing = existing if isinstance(existing, dict) else {}
    engine_single = None
    if existing:
        engine_single = {
            k: existing[k]
            for k in ('outcome', 'band_pct', 'observed_rps', 'drift_pct', 'attempts')
            if k in existing
        }
    baseline_samples = existing.get('baseline_samples', verdict.get('baseline_samples', 0))
    stamped = {
        'outcome': verdict['outcome'],
        'band_pct': verdict['band_pct'],
        'band_mode': verdict.get('band_mode', 'one_sided_floor'),
        'upper_sanity_pct': verdict.get('upper_sanity_pct', DEFAULT_UPPER_SANITY_PCT),
        'max_spread_pct': verdict.get('max_spread_pct', DEFAULT_MAX_SPREAD_PCT),
        'method': verdict.get('method', f"median_of_{verdict.get('window_count', DEFAULT_WINDOWS)}"),
        'concurrency': verdict.get('concurrency', DEFAULT_CONCURRENCY),
        'duration_seconds': verdict.get('duration_seconds', DEFAULT_DURATION_S),
        'window_count': verdict.get('window_count', len(verdict.get('windows_rps') or ())),
        'windows_rps': verdict.get('windows_rps'),
        'window_spread_pct': verdict.get('window_spread_pct'),
        'observed_rps': verdict.get('observed_rps'),
        'observed_absent_reason': verdict.get('observed_absent_reason'),
        'observed_absent_detail': verdict.get('observed_absent_detail'),
        'baseline_rps': verdict.get('baseline_rps'),
        'baseline_samples': baseline_samples,
        'drift_pct': verdict.get('drift_pct'),
    }
    if engine_single is not None:
        stamped['engine_single_window'] = engine_single
    return stamped


def stamp_snapshot(snapshot_path, verdict):
    """Stamp median-of-3 box_qualify verdict into both rig.box_qualify and matrix.rig.box_qualify."""
    p = Path(snapshot_path)
    snap = json.loads(p.read_text(encoding='utf-8'))
    rig = snap.get('rig')
    if not isinstance(rig, dict):
        rig = {}
        snap['rig'] = rig
    stamped = build_stamped_box_qualify(rig.get('box_qualify'), verdict)
    rig['box_qualify'] = stamped
    matrix = snap.get('matrix')
    if isinstance(matrix, dict) and isinstance(matrix.get('rig'), dict):
        matrix['rig']['box_qualify'] = dict(stamped)
    tmp = p.with_suffix(p.suffix + '.tmp')
    tmp.write_text(json.dumps(snap, indent=2) + '\n', encoding='utf-8')
    tmp.replace(p)
    return snap


def stamp_dir(snapshots_dir, gateway, verdict):
    """Stamp all snapshot files for `gateway` in `snapshots_dir`."""
    sdir = Path(snapshots_dir)
    targets = sorted(sdir.glob(f'result_{gateway}_*.json'))
    if not targets:
        raise ValueError(f'no result_{gateway}_*.json snapshot found in {sdir}')
    latest_link = sdir / f'{gateway}.json'
    if latest_link.is_file():
        targets.append(latest_link)
    for path in targets:
        stamp_snapshot(path, verdict)
    return targets


def _parse_optional_float(raw):
    if raw is None:
        return None
    text = str(raw).strip()
    if not text:
        return None
    return float(text)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest='cmd', required=True)

    p_run = sub.add_parser('run', help='Run median-of-3 pre-benchmark box qualification')
    p_run.add_argument('--otb', required=True, help='Path to frozen otb binary')
    p_run.add_argument('--mock-addr', default='127.0.0.1:8000')
    p_run.add_argument('--path', default=DEFAULT_PATH)
    p_run.add_argument('--concurrency', type=int, default=DEFAULT_CONCURRENCY)
    p_run.add_argument('--duration', type=int, default=DEFAULT_DURATION_S)
    p_run.add_argument('--windows', type=int, default=DEFAULT_WINDOWS)
    p_run.add_argument('--load-cores', default='')
    p_run.add_argument('--baseline', default='')
    p_run.add_argument('--band-pct', type=float, default=DEFAULT_BAND_PCT)
    p_run.add_argument('--out', required=True, help='Output JSON path for qualification verdict')

    p_stamp = sub.add_parser('stamp', help='Stamp median-of-3 verdict into produced snapshots')
    p_stamp.add_argument('--verdict', required=True, help='Path to box-qualify-preflight.json')
    p_stamp.add_argument('--snapshots-dir', required=True, help='Directory containing result_<gw>_*.json')
    p_stamp.add_argument('--gateway', required=True, help='Gateway name')

    args = ap.parse_args(argv)
    if args.cmd == 'run':
        baseline = _parse_optional_float(args.baseline)
        rc, _ = run_preflight(
            otb_bin=args.otb,
            mock_addr=args.mock_addr,
            path=args.path,
            concurrency=args.concurrency,
            duration_s=args.duration,
            windows=args.windows,
            load_cores=args.load_cores,
            baseline_rps=baseline,
            band_pct=args.band_pct,
            out_path=args.out,
        )
        return rc

    if args.cmd == 'stamp':
        verdict = json.loads(Path(args.verdict).read_text(encoding='utf-8'))
        stamped = stamp_dir(args.snapshots_dir, args.gateway, verdict)
        print(f'[qualify] stamped median-of-{verdict.get("window_count", DEFAULT_WINDOWS)} verdict into {len(stamped)} snapshot file(s)', flush=True)
        return 0

    return 2


if __name__ == '__main__':
    sys.exit(main())
