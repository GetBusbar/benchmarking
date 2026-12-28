# One fresh box per cell

Status: built as an OPTION (`run-field.py --placement per-cell`); the default field is still one box
per gateway. Not yet validated by the A/B run below, so a per-cell field is not mixed with
per-gateway fields in one comparison.

## Why

A gateway box walks its cells in sequence, so every cell after the first inherits whatever the
earlier cells left behind: heap growth, connection pools, caches, TIME_WAIT sockets, a restarted
process. A fresh box per cell removes that carry-over, and because each cell is independent the
field finishes in roughly the time of its slowest cell instead of its slowest gateway. Box-hours
stay about the same; elapsed time drops.

## What does not change

- The measurement. A scoped cell runs the same code path as in a full walk
  (`run::run_grid_cells`, tested against the full walk's verdict).
- The instrument. Every box runs the same frozen engine and mock bytes.
- Isolation on the box: gateway cores 0-3, load generator 4-9, mock 10-15.
- Box qualification. Every box qualifies itself against the same calibration before measuring.

## What does change, and must be disclosed

- Cells of one gateway are measured on different machines. Box-to-box variance (August: -3.3% to
  +2.7% against the calibration) now enters comparisons between cells of the same gateway, where
  before it only entered comparisons between gateways.
- Memory figures start from a fresh process for every cell. That is the cleaner reading, but it is not
  the August method, so a per-cell field is a new method label on the board and is not mixed with
  per-gateway fields in one comparison until an A/B run (below) shows the two agree.

## Design

1. Units. The orchestrator expands each gateway's manifest into units:
   - one unit per probed cell (declared `1` in `definition.json` or `inbound.json`, or undeclared), with
     `OTB_CELLS=<ingress>><egress>`;
   - unsupported and untestable cells are never probed, so they ride on the gateway's first unit.
2. Scheduling. `run-field.py --placement per-cell` packs units onto at most `quota_vcpus / 16` concurrent boxes
   (16 for ap-south-1 today), longest-expected cells first (expected time from the previous field's
   per-cell timings). Raising the regional vCPU quota is what turns this into a speed-up.
3. Box job. Unchanged `bench_gateway`, except it passes `OTB_CELLS` and names its snapshot
   `result_<gw>_<cell>_<ts>.json`. Field abort, the stall watchdog and teardown apply per box as today.
4. Merge. The site already layers scoped runs (`site/snapshots.mjs`). Per-cell mode needs one
   addition: when every snapshot of a gateway in the active field is scoped and together they cover
   its whole grid, assemble them into the base instead of requiring one full run. The assembled row
   keeps each cell's own run stamp (`__run`), so provenance stays per cell.
5. Failure. A failed unit fails the field (fail-fast, as now). A `--qualify-retries` attempt in another
   region keeps every batch already measured and buys only the rest; a new invocation starts over.

## Validation before adoption

Run two or three gateways both ways on the same instrument and compare per-cell results. Adopt only if
throughput and latency agree within the box-qualification band and any memory difference is
explained by the removed carry-over.

## Cost

About (supported cells x per-cell time) + (boxes x ~10 min boot, image pull, qualification). For the
208 cells declared `1` today that is roughly 35 extra box-hours of overhead (~$17 at $0.48/hour), traded
for a field that finishes in under an hour once the quota allows ~210 boxes at once.

## As built

```
# schedule only: no AWS call with both assumptions given, otherwise read-only quota/price calls
python3 run-field.py --placement per-cell --dry-run --quota-vcpus 256 --hour-usd 0.48
# a field (all gateways, or name some)
python3 run-field.py --placement per-cell --state-dir <dir> --rig-dir <rig> [gw ...] \
    [--qualify-band-pct 5] [--quota-margin-vcpus 32] [--max-boxes N]
# candidate check: one gateway, named cells, overridden image, same pinned instrument
python3 run-field.py --placement per-cell --state-dir <dir> --rig-dir <rig> busbar \
    --cells 'openai>openai' --candidate-image getbusbar/busbar:1.6.0-rc1   # or docker-archive:<path>
```

- Units (`lib/per_cell.py`): one per probed cell. Declared-`0` and `untestable` cells are never probed
  by the engine, so they ride on the gateway's first box (`OTB_CELLS` lists them beside its measured
  cell) and come back as the engine itself wrote them.
- Batches: concurrent boxes = (Service Quotas L-1216C47A - running on-demand Standard-family vCPUs - margin) / 16,
  re-read before every batch. Gateways are packed first-fit-decreasing, a gateway larger than a batch
  is cut into batch-sized chunks. A batch is one `run-on-ec2.sh` invocation (arguments
  `<gw>@<cells>`); its first failed box job aborts it, and a failed batch aborts the field.
- A kept box is not such a failure. When ssh to a box is lost, or its finished snapshot cannot be pulled, the
  box is left running, because it may hold the only copy; it ends itself. Its batch goes on, and exits 77
  when kept boxes are its only failures. The `KEPT RUNNING` lines name each one and the `harvest` command.
- Each box still qualifies against the instrument-matched calibration; `box.json` beside its snapshot
  records instance id, region, attempt and cells. Pieces land in `results/cells/<run>/<gw>/<cell>/`
  (or `results/candidates/...`), never `results/snapshots/`; `harvest` honours the box's `cell` tag.
- A gateway joins `results/box-qualify/measured-files-<run>.txt` and history as soon as it is merged, so a
  later abort keeps it. Each attempt has its own list.
- Every box fetches one commit, resolved once per run (`BENCH_COMMIT` overrides it). Each batch has its own
  key pair, `gateway-bench-<run>-b<n>`; to `harvest` its boxes by hand set `BENCH_KEY_NAME` to that and
  `BENCH_STATE_DIR` to `<state-dir>/<region>`.
- `--cells` is for candidate checks and is refused without `--candidate-image`, because the merge into
  `results/snapshots/` requires the full grid. To re-measure one published cell use `OTB_CELLS` with
  `run-on-ec2.sh`.
- `--qualify-band-pct X` additionally fails a box whose recorded drift is below -X% or above a fixed
  +30% (`lib/box_band.py`). X is at most 8, the floor `site/publish-results.py` applies.
  The engine's own 20% band is part of the instrument and is unchanged.

### Merge (`lib/merge_cells.py`)

One snapshot per gateway in `results/snapshots/`, a full 48-cell (8x6) grid, so the site reads it as a full
run (the base), with no site change.

| Field | Rule |
|---|---|
| matrix cells | verbatim from the box that measured them; a cell from two boxes is refused |
| `schema_version`, `definitions`, `gateway`, `build`, `arch`, `hardware`, `config`, `gateway_provenance`, every matrix flag, `upstreams.<e>.configurable/egress_config/serve_error`, `rig.arch/engine/mock/ugen/release_url/somaxconn/tcp_max_syn_backlog` | gateway-level: must agree across boxes, else refused. Any field not named here is treated the same way |
| `rig.box_qualify` | `outcome`, `band_pct`, `concurrency`, `baseline_rps`, `baseline_samples` must agree (same calibration); each box's `observed_rps`, `drift_pct`, `attempts` are per-cell, in `cell_runs[].rig` |
| `matrix.served`, `upstreams.<e>.served` | OR over cells, the engine's own rule (`record_upstream_cell`) |
| `measured_at` | newest piece (the grid was complete then) |
| `started_at`, `finished_at`, `duration_s`, `phase_s`, `memory`, `streaming`, `matrix.memory` | per-cell: kept in `cell_runs[]`; on the root only if every box agrees, else null and listed in `placement.per_cell_fields` |
| `placement`, `cell_runs` | added: method label and per-box provenance (file, sha256, box, timings, rig) |

Site changes not made, needed only to *show* per-cell provenance: `public-data.mjs` reads
`qualification` and `measured_at` from the root rig/snapshot, so per-cell qualification and dates
are in the raw JSON (`cell_runs`) but not in the API records; and no page labels the per-cell method.

### Candidate check

Writes `results/candidates/<gw>/<run>/`: the pieces, a merged snapshot stamped `candidate: true` with
`candidate_check` (image ref, id and repo digests as the box saw them, calibration, engine pin), and
`report.md`/`report.json` (`lib/candidate_report.py`) against the newest published snapshot carrying
those cells. The verdict is mechanical: same engine commit, mock sha256, calibration file, protocol
pair and metric-definition section, else it names which differs. `site/gen-data.mjs` reads only
`results/snapshots/` and also ignores any snapshot stamped `candidate: true`.

### Follow-up: heavy-cell metric split (requires next `ENGINE_PIN`)

In the frozen `b4ae8e7d` rig, `otb run` has no metric-subset flag: `run_suite` (`engine/src/suite.rs`)
always passes the full static `crate::metric::METRICS` slice (`throughput`, `memory`, `streaming`,
`added_latency`, `streams_sustained`, `cost` in `engine/src/metric.rs`) to `run_suite_with`. The
heaviest single cells (`est_s > 1200s`, up to ~33 min for `agentgateway openai>anthropic`) therefore
cannot be split across parallel boxes without bumping `ENGINE_PIN` and re-measuring the board.

When the next `ENGINE_PIN` bump is scheduled, the minimal engine addition is:

1. **Engine (`engine/src/metric.rs`, `engine/src/bin/otb.rs`, `engine/src/suite.rs`):**
   Parse an optional `OTB_METRICS` comma-separated list of group names from `METRICS` (unset or blank
   means all six groups; unknown, empty, or duplicate group names exit `2`, matching `OTB_DIALECTS`
   and `OTB_CELLS`), filter `METRICS` in canonical order, and pass that slice to `run_suite_with`
   (which already accepts `&[&dyn Metric]`). Record `rig.metrics_scope` when narrowed so partial-cell
   pieces cannot be mistaken for complete cells.
2. **Placement & merge (`lib/per_cell.py`, `lib/merge_cells.py`):**
   For heavy cells (`est_s > 1200s`), split into two parallel Spot units covering disjoint groups:
   `OTB_METRICS=streams_sustained` on box A and `OTB_METRICS=throughput,memory,streaming,added_latency,cost`
   on box B (zero methodology change: `memory` already cold-restarts the gateway, and `streams_sustained`
   is an independent streaming gate search). Extend `lib/merge_cells.py` to merge two disjoint
   `metrics_scope` pieces for the same cell coordinate only when their metric groups partition all
   six `METRICS` with zero overlap and identical gateway/rig/calibration metadata.

