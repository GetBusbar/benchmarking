#!/usr/bin/env python3
"""One-sided box-qualification floor check applied to a harvested snapshot.

Matches engine/src/qualify.rs: a healthy fast host is not rejected for outperforming
a single-box baseline, while degraded hosts (< -BAND percent) and implausibly fast
anomalous rigs (> +UPPER_SANITY_PCT percent) are refused, cross-checking observed_rps
against baseline_rps when both numbers are present.
"""
import json
import math
from pathlib import Path
import sys

DEFAULT_UPPER_SANITY_PCT = 30.0


def _is_finite_num(val):
    return isinstance(val, (int, float)) and not isinstance(val, bool) and math.isfinite(val)


def check(snapshot, band_pct, upper_sanity_pct=DEFAULT_UPPER_SANITY_PCT):
    """Return None when the box satisfies -band_pct <= drift <= +upper_sanity_pct, else reason."""
    q = ((snapshot.get('rig') or {}).get('box_qualify')) or {}
    drift = q.get('drift_pct')
    if q.get('outcome') not in ('pass', 'seed'):
        return f'engine outcome {q.get("outcome")!r}'
    if not _is_finite_num(drift):
        return f'no drift recorded (outcome {q.get("outcome")!r}); a tighter band cannot judge an absent reading'
    if drift < -(band_pct + 1e-9) or drift > upper_sanity_pct + 1e-9:
        return f'drift {drift:+.2f}% is outside [-{band_pct:g}%, +{upper_sanity_pct:g}%] (observed {q.get("observed_rps")} vs baseline {q.get("baseline_rps")} req/s)'
    obs = q.get('observed_rps')
    base = q.get('baseline_rps')
    if _is_finite_num(obs) and _is_finite_num(base) and base > 0:
        calc = (obs - base) / base * 100.0
        if calc < -(band_pct + 1e-9) or calc > upper_sanity_pct + 1e-9:
            return f'computed drift {calc:+.2f}% is outside [-{band_pct:g}%, +{upper_sanity_pct:g}%] (observed {obs} vs baseline {base} req/s)'
    return None


def main(argv):
    band = float(argv[1])
    failed = 0
    for path in argv[2:]:
        why = check(json.loads(Path(path).read_text()), band)
        if why:
            print(f'BOX OUTSIDE QUALIFICATION BAND: {Path(path).name}: {why}', file=sys.stderr)
            failed = 1
        else:
            print(f'box band: {Path(path).name} within [-{band:g}%, +{DEFAULT_UPPER_SANITY_PCT:g}%]')
    return failed


if __name__ == '__main__':
    sys.exit(main(sys.argv))
