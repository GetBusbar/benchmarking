#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// check-consistency.mjs: STRUCTURAL INVARIANTS on the sealed-envelope bundle + accessors.
//
// Under the sealed envelope (Design E) every metric is EITHER a certified number OR an explicit
// {value:null, suppressed:true}: the raw scalar + its _mock_bound flag are consumed at seal time and
// never re-emitted, so there is nothing for render surfaces to individually agree about. This file
// instead checks invariants on the contract itself, the onthebench 11th-phase ("where are tests
// missing?") test:
//
//   C1  No raw ungated metric field exists in the bundle (only certified-or-suppressed envelopes); NO
//       `*_mock_bound` key survives anywhere.
//   C2  A suppressed metric exposes no recoverable value (value === null, no shadow numeric field).
//   C3  Every displayed caption derives from a source.sweep stamp present in the data; app.js/charts.py
//       carry no hard-coded source-token literal in a per-datum caption renderer (the lint).
//   C4  Single projection path: every projected cell's source.kind is a known origin and its source.sweep
//       is a valid caption key; NO legacy suite object (g.perf/stream/streamcpu/xlate) leaks into the bundle.
//   C5  Every sealed-metric read (app.js AND charts.py) routes through metric()/mval() - never a raw
//       `.value` / `.get("value")` deref outside the accessors (the taint-based accessor-routing lint).
//
// Each lint is a PURE EXPORTED FUNCTION so it can be driven against synthetic source that CONTAINS the
// violation: a lint with no RED-before proof is indistinguishable from a lint that cannot fire, which is
// exactly what C5's predecessor was.
//
// Rigor rules (Design F Part 1): the expected side of any cross-representation assertion is re-derived
// INDEPENDENTLY from the RAW matrix cell on disk (results/matrix/<gw>.json), never via the accessor under
// test (R1). A COVERAGE assertion (R2) fails if any invariant branch is never exercised by the bundle -
// an inert check is itself a failure. Each invariant has a RED-before test in test.mjs (revert the seal on
// one surface -> the class test fails).
//
// Run standalone against an emitted bundle:
//   node site/check-consistency.mjs [site/data.json]

import { readFileSync, existsSync, readdirSync, realpathSync, statSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { createHash } from "node:crypto";
import { createRequire } from "node:module";
import { gunzipSync } from "node:zlib";

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, "..");

// The metric-field vocabulary is IMPORTED from seal.mjs, the SAME list gen-data seals from, so a local
// whitelist here can never lag the producer: one shared list plus a shape rule (any *_rss_mib) means a
// new producer field is checked the day it appears.
import { displayedValue, isMetricField, zeroNoteFor, DEFAULT_BOUND_MS, DOLLAR_LANES } from "./seal.mjs";
import { snapshotCellCoords, isScopedRelativeTo, layerScopedMatrix, isCandidateCheck } from "./snapshots.mjs";
import { loadSuite, assertRegistryMatchesDisk } from "./suites.mjs";
import { isPrimaryPair } from "./suite-registry.mjs";
// The origins a projected cell's source.kind may honestly carry: the single end-state "matrix" path plus
// the LIVE deferred fallbacks (kept until the field run; sealed honestly, never mislabelled as matrix).
const SOURCE_KINDS = new Set(["matrix", "perf-fallback", "xlate-fallback", "stream-fallback"]);

// The disclosed price, stated here a second time on purpose: gen-data computes with its own, and they must agree.
const HOURLY_USD = Number(process.env.GATEWAY_HOURLY_USD || 0.1632);

function isEnvelope(x) { return x != null && typeof x === "object" && typeof x.certified === "boolean"; }

// ---- reading a RAW artifact of either shape -------------------------------------------------------
// upstreamsOf(m): the egress -> {cells} grid of a raw artifact, in ONE shape. A v2 artifact carries it
// under `upstreams`; a v1 artifact carries its single measured egress row as a top-level `cells`, named
// by `upstream_shape` (the same normalization gen-data applies before projecting). Reading only
// `m.upstreams` here meant a v1 artifact produced ZERO oracle comparisons and ZERO re-derived
// selections, and the per-gateway coverage gate then converted that silence into a hard publish
// failure - so an honest legacy republish was blocked by the oracle's inability to READ the artifact
// rather than by anything wrong with the data it contained.
export function upstreamsOf(m) {
  if (!m || typeof m !== "object") return {};
  if (m.upstreams && typeof m.upstreams === "object") return m.upstreams;
  if (m.cells && typeof m.cells === "object") return { [m.upstream_shape || "openai"]: { cells: m.cells } };
  return {};
}
// rawCellAt(m, ingress, egress): the raw cell at one coordinate, in either artifact shape, or null.
export function rawCellAt(m, ingress, egress) {
  const up = upstreamsOf(m)[egress];
  return (up && up.cells && up.cells[ingress]) || null;
}

// ---- C7: peak_rss_mib <= peak_rss_hwm_mib (a second physical-plausibility invariant) ------------
// VmHWM is the KERNEL's own high-water mark, updated on every charge, so it cannot be lower than any
// RSS the sampler ever observed for the same process tree. The shipped data violates it on two
// gateways (one gateway at 165.1 > 164.7, another at 45.0 > 44.7), which is physically impossible for a
// FIXED process tree - and that is the tell. Both readers sum over the tree ENUMERATED AT READ TIME
// (lib/harness.sh _proc_tree_field_mib): the sampled peak sums VmRSS over the tree alive DURING the
// load, while VmHWM is summed AFTER it. A worker that exits in between is counted in the peak and
// absent from the HWM sum, so sum(VmHWM) can legitimately come out BELOW the sampled peak on a
// multi-process gateway. It is a real artefact of transient children, not a fabricated number - so it
// WARNS (so the next run can attribute it) rather than hard-failing an otherwise honest publish. The
// numbers are left exactly as measured; nothing here rewrites data.
export function c7HwmBelowPeak(gwKey, rawMatrix) {
  const warnings = [];
  let checked = 0;
  if (!rawMatrix || typeof rawMatrix !== "object") return { warnings, checked };
  const one = (label, mem) => {
    if (!mem || mem.served !== true) return;
    const peak = mem.peak_rss_mib, hwm = mem.peak_rss_hwm_mib;
    if (typeof peak !== "number" || typeof hwm !== "number" || peak <= 0 || hwm <= 0) return;
    checked += 1;
    if (peak > hwm)
      warnings.push(`${gwKey}.${label}: sampled peak_rss ${peak} MiB > kernel peak_rss_hwm ${hwm} MiB ` +
        `(a ${((peak / hwm - 1) * 100).toFixed(2)}% overshoot - VmHWM cannot be below an observed RSS for a FIXED ` +
        `process tree, so a child process counted in the sampled peak had exited before the VmHWM sum was taken; ` +
        `a transient-worker artefact of summing the tree at two different instants, not a fabricated value)`);
  };
  // PER CELL, because that is where memory lives now. Reading only the top-level block made this check a
  // NO-OP on every artifact the current producer writes - and worse than a no-op: "C7.hwm" is a REQUIRED
  // coverage token whenever a bundle publishes matrix numbers, and a per-cell memory row is itself what
  // makes a gateway a matrix publisher, so an all-new-shape field run would satisfy the requirement and
  // starve the token at the same time, hard-failing the publish gate on 13 freshly measured gateways.
  const ups = rawMatrix.upstreams && typeof rawMatrix.upstreams === "object" ? rawMatrix.upstreams : null;
  if (ups) {
    for (const [egress, up] of Object.entries(ups))
      for (const [ingress, cell] of Object.entries((up && up.cells) || {}))
        one(`${ingress}->${egress}.memory`, cell && cell.memory);
  } else {
    // v1-shape artifact: the top-level `cells` IS the one measured egress row. Only walked when there is
    // no upstreams grid, because v2 shares those cell objects with upstreams and would double-count.
    for (const [ingress, cell] of Object.entries(rawMatrix.cells || {}))
      one(`${ingress}.memory`, cell && cell.memory);
  }
  one("memory", rawMatrix.memory);   // legacy pre-redesign top-level block, still checked where present
  return { warnings, checked };
}

// The gross-inversion ceiling that used to live here is RETIRED. It capped how much window noise could
// excuse a sustained figure sitting above the maximum it was meant to sit under; both of those fields
// are deleted and the frontier makes that inversion unrepresentable (six maxima over sets that only
// grow). bench-audit.py used to parse this file's `export const C6_GROSS_PCT = 5;` to catch drift
// between the two copies - a sound mechanism for a live constant, and pure decoration once the constant
// governed nothing, so it went too. C6 above now checks the frontier's ordering and its disclosure.

// C6: THE FRONTIER MUST NOT INVERT, AND A READING MUST NOT CLAIM MORE THAN IT PROVED.
//
// C6 used to compare `rps_sustained_20ms` against `rps_max_proxy` and fail the build when the
// "sustained" figure exceeded the "maximum" - which happened, on aisix openai-responses>anthropic
// (16,610 vs 16,232) and bifrost openai-responses>openai-responses (5,174 vs 5,113), because the two
// numbers came from two different algorithms over ONE set of windows and the bisection reached rungs
// the plateau search had already quit before.
//
// Both scalars are gone. The frontier makes that inversion UNREPRESENTABLE: a reading is a maximum over
// the rungs qualifying at its bound, and relaxing a bound only adds rungs, so a looser reading cannot be
// smaller. This checks it anyway - an invariant nothing verifies is an invariant nobody notices
// breaking, and the whole point of an independent oracle is that it does not take the producer's word
// for its own guarantees.
export function c6Inversions(gwKey, rawMatrix) {
  const violations = [];
  const warnings = [];
  let cellsChecked = 0;
  for (const [egress, up] of Object.entries(upstreamsOf(rawMatrix))) {
    for (const [ingress, cell] of Object.entries((up && up.cells) || {})) {
      const perf = cell && cell.served === true && cell.perf;
      if (!perf || !Array.isArray(perf.frontier) || !perf.frontier.length) continue;
      cellsChecked += 1;
      const at = `${gwKey}.${ingress}->${egress}`;

      // (1) THE BOUNDS ASCEND, with the unbounded reading last. The published sequence has to read as
      // the tradeoff curve it is, or a reader checking monotonicity by eye is checking the wrong order.
      const bounds = perf.frontier.map((r) => (r.p99_bound_us == null ? Infinity : r.p99_bound_us));
      for (let i = 1; i < bounds.length; i += 1) {
        if (!(bounds[i] > bounds[i - 1])) {
          violations.push(`${at}: the frontier's bounds are not ascending (${bounds.join(", ")}) - the ` +
            `sequence must read as a curve, with the unbounded reading last`);
          break;
        }
      }

      // (2) MONOTONICITY. Relaxing the bound can only widen the set a maximum is taken over.
      let prev = null;
      let prevAt = null;
      for (const r of perf.frontier) {
        const v = typeof r.rps === "number" ? r.rps : null;
        if (v == null) continue;
        const label = r.p99_bound_us == null ? "unbounded" : `${r.p99_bound_us / 1000}ms`;
        if (prev != null && v < prev) {
          violations.push(`${at}: the frontier inverts - ${label} reads ${v} but the tighter ${prevAt} ` +
            `reads ${prev}. Relaxing a tail bound can only ADD rungs to the set the maximum is taken ` +
            `over, so a looser reading cannot be smaller: this cannot happen unless the readings came ` +
            `from different rungs than they claim`);
        }
        prev = v;
        prevAt = label;
      }

      // (3) A READING MUST NOT CLAIM A CEILING IT DID NOT ESTABLISH. `lower_bound` is true exactly when
      // the winning rung is the highest one probed - we stopped because the range ended, not because the
      // gateway did - or when the rig interrupted the sweep, which makes every rate in it a floor, even
      // one with a measured boundary. The engine says so only in the absence of a boundary the sweep never
      // reached, by these opening words (metric.rs interrupted_detail). The retired check tested this as
      // `peakRanOutOfLadder` against the max_proxy sweep and treated it as a violation; it is not a
      // violation, it is a fact that must be DISCLOSED. So what is checked is that the disclosure agrees
      // with the rungs.
      const topProbed = Math.max(
        0,
        ...(Array.isArray(perf.sweep_max_proxy) ? perf.sweep_max_proxy : []).map((p) => Number(p.conc) || 0),
      );
      const interrupted = perf.frontier.some((r) => /^sweep interrupted by the rig at c=/.test(absentEntryOf(cell.absences, "perf",
        `frontier.${r.p99_bound_us == null ? "unbounded" : `${r.p99_bound_us / 1000}ms`}.first_disqualified_conc`)?.detail ?? ""));
      for (const r of perf.frontier) {
        if (typeof r.rps !== "number" || typeof r.concurrency !== "number" || !topProbed) continue;
        const label = r.p99_bound_us == null ? "unbounded" : `${r.p99_bound_us / 1000}ms`;
        const shouldBeLower = interrupted || r.concurrency >= topProbed;
        if (shouldBeLower !== (r.lower_bound === true)) {
          violations.push(`${at}: the ${label} reading won at c=${r.concurrency} of ${topProbed} probed` +
            `${interrupted ? " in a sweep the rig interrupted" : ""} but reports lower_bound=${r.lower_bound === true} - ` +
            `a rate is a floor rather than a ceiling exactly when nothing above it was looked at or the rig ` +
            `interrupted the sweep, and the artifact must say which it is`);
        }
      }
    }
  }
  return { violations, warnings, cellsChecked };
}

// ---- C9 WAS HERE, AND IT WAS WRONG ----------------------------------------------------------------
// It failed the build on any published p99 below its own p50. That rule is true of two percentiles OF
// ONE DISTRIBUTION and false of every pair this board actually publishes, because all of them are
// DIFFERENCES:
//
//   added_gap_p50 = P50(gateway gaps) - P50(mock gaps)
//   added_gap_p99 = P99(gateway gaps) - P99(mock gaps)
//
// Two independent differences. If the mock's own jitter grows faster into the tail than the
// gateway's, the difference shrinks, and p99 < p50 is the honest result. plano published
// p50=15us p99=11us against a 20ms pacing interval and this guard called it broken.
//
// The defect C9 was written for was real but different: added_ttft_p50 came from a SINGLE stream
// while added_ttft_p99 came from a hundred samples - two populations wearing one name. No data-level
// check can tell that apart from legitimate shrinkage, because both look identical in the artifact.
// The guard for it is structural and lives where it can work: both percentiles are computed from the
// same sample set in metric.rs, asserted by
// `the_ttft_percentiles_come_from_one_sample_set_so_p99_can_never_sit_below_p50`.
//
// Left as a comment rather than deleted silently: a guard removed without its reasoning is
// indistinguishable from one lost in a refactor.

// ---- C8: ONE ENGINE PER BOARD ---------------------------------------------------------------------
// The board's whole claim is that every gateway was measured by the same instrument, so the only thing
// that differs between two columns is the gateway. That claim is false the moment two snapshots were
// produced by different harness commits, and an instrument change (e.g. a mock rebuild that alters
// which cells are judged served) can otherwise look indistinguishable from simultaneous gateway
// regressions across the whole board.
//
// The engine commit is therefore data, and disagreement is a publish failure rather than something a
// human has to notice. Three ways to fail:
//   - two published gateways carry different engine commits (a mixed board)
//   - a gateway carries `dirty: true` (a modified tree does not identify what actually ran)
//   - a gateway carries no engine stamp at all, while another does (silently pre-stamp data mixed in)
// A board where NO gateway is stamped is left alone: that is entirely pre-stamp data, and failing it
// would only punish history it cannot fix. The moment one stamped run lands, all of them must be.
// Commits the repo ATTESTS are the same instrument, with built-artifact evidence. See
// site/instrument-equivalence.json for the rule an entry has to meet. Returns commit -> instrument
// id; a commit nobody attested maps to itself, so an unreadable or absent file degrades to the
// original commit-equality behaviour rather than to a board that publishes anything.
export function instrumentOf(fileText) {
  const map = new Map();
  let doc;
  try { doc = JSON.parse(fileText); } catch { return map; }
  for (const inst of (doc && doc.instruments) || []) {
    if (!inst || !inst.id || !Array.isArray(inst.commits)) continue;
    // An entry with no artifact evidence is INERT, not trusted: the file's own rule is that identical
    // binaries are what admits an entry, and a rule nothing enforces is a comment.
    const ev = inst.evidence && inst.evidence.otb_release_sha256;
    // EVERY LISTED COMMIT MUST CARRY ITS OWN HASH, and they must all be one hash. Counting the hash
    // VALUES admitted an entry whose evidence was keyed by other commits (or by a typo), so a commit
    // with no recorded build at all could be merged into an instrument.
    const hashes = ev && typeof ev === "object" ? inst.commits.map((c) => ev[c]) : [];
    const proven = hashes.length > 0 && hashes.every((h) => typeof h === "string" && h.length > 0)
      && new Set(hashes).size === 1;
    if (!proven) continue;
    for (const c of inst.commits) map.set(c, inst.id);
  }
  return map;
}

// The default resolver reads EVERY run gen-data publishes cells from (the base plus each layered scoped
// re-run, or the per-suite matrix when that won), not merely the newest snapshot on disk: a scoped re-run
// on another engine splices that engine's cells into a board C8 would otherwise call single-engine.
export function engineAgreement(gwKeys, resolve = (k) => { const r = rawMatrixFor(k); return r ? r.runs : null; }, opts = {}) {
  const errors = [];
  const seen = new Map();   // instrument id -> [gwKey]
  const commitsOf = new Map();  // instrument id -> Set(commit)
  const unstamped = [];
  let checked = 0;
  const equiv = opts.equivalence !== undefined
    ? opts.equivalence
    : instrumentOf(readFileSync(join(ROOT, "site", "instrument-equivalence.json"), "utf8"));
  for (const k of gwKeys) {
    const resolved = resolve(k);
    // A resolver may return one {snap} or every contributing run as an array; each run is judged.
    const runs = Array.isArray(resolved) ? resolved : [resolved];
    let stampedAll = runs.length > 0;
    for (const found of runs) {
      const eng = found && found.snap && found.snap.rig && found.snap.rig.engine;
      if (!eng || !eng.commit) { stampedAll = false; continue; }
      checked += 1;
      if (eng.dirty === true)
        errors.push(`C8: ${k} was measured by a DIRTY harness tree (engine.commit=${eng.commit.slice(0, 12)} with uncommitted edits) - the commit does not identify what ran, so this run is not reproducible and must be re-measured on a clean tree`);
      // The instrument, not the commit. Two commits that build the same binaries measured the same way,
      // and failing that costs a whole field re-run to change nothing.
      const inst = equiv.get(eng.commit) || eng.commit;
      if (!seen.has(inst)) { seen.set(inst, []); commitsOf.set(inst, new Set()); }
      if (!seen.get(inst).includes(k)) seen.get(inst).push(k);
      commitsOf.get(inst).add(eng.commit);
    }
    if (!stampedAll) unstamped.push(k);
  }
  if (checked > 0 && unstamped.length > 0)
    errors.push(`C8: ${unstamped.length} gateway(s) carry a run with no engine stamp (${unstamped.join(", ")}) while ${checked} published run(s) do - the board would be mixing pre-stamp data with stamped data and cannot show they came from the same harness; re-measure the unstamped gateways`);
  if (seen.size > 1) {
    const groups = [...seen.entries()].map(([c, ks]) => `${c.slice(0, 12)}: ${ks.join(", ")}`).join(" | ");
    const msg = `C8: the board mixes ${seen.size} harness engines (${groups}) - columns measured by different instruments are not comparable, so a defect fixed between those commits applies to only part of the field; re-run the lagging gateways on the newest engine`;
    // THE OVERRIDE, for the rare case where the board must ship over C8's objection. It is deliberately
    // awkward: it takes the reason as its value, it cannot be set by accident, and it does not silence
    // anything. The mix is still reported, still counted, and rides along in the returned result so the
    // caller publishes the fact that a human overrode a publish guard. An override nobody can see after
    // the fact is just a disabled check.
    const why = (opts.override !== undefined ? opts.override : process.env.OTB_ALLOW_MIXED_ENGINES) || "";
    if (why.trim().length >= 12) {
      return { errors, checked, commits: [...seen.keys()], overridden: { check: "C8.mix", reason: why.trim(), detail: msg } };
    }
    if (why.trim().length > 0)
      errors.push(`C8: OTB_ALLOW_MIXED_ENGINES was set to ${JSON.stringify(why)}, which is not a reason - the override takes the justification as its value (12 characters or more) so that what gets published records WHY a publish guard was overridden`);
    errors.push(msg);
  }
  return { errors, checked, commits: [...seen.keys()] };
}

// The raw matrix on disk - the INDEPENDENT oracle (Design F R1). Never read through the accessor.
//
// A snapshot IS a raw on-disk artifact, exactly as independent of seal.mjs/metric() as the per-suite
// file. rawMatrixFor() resolves the same artifact gen-data resolved, but by its OWN independent
// re-derivation of the selection rule (newest snapshot by measured_at, taken over the per-suite file
// when at least as new), never by importing gen-data. This must cover every gateway, including a
// snapshot-sourced one: excluding snapshot-sourced rows from the oracle would leave the whole board
// unverified once every row is snapshot-sourced. R3 below then asserts that this independent resolution
// AGREES with the stamp the bundle shipped, so a selection bug is caught rather than silently mirrored.
const SNAP_DIR = join(ROOT, "results", "snapshots");

// Absent is null. A file that exists and does not parse degrades the same way gen-data's does (null-safe
// by design), but is REPORTED: silently swallowing it meant nobody could notice a corrupt artifact.
function readJsonOrNull(p) {
  if (!existsSync(p)) return null;
  try { return JSON.parse(readFileSync(p, "utf8")); } catch (e) {
    console.warn(`check-consistency: WARNING: ${p} exists but is not valid JSON (${e.message}) - skipped as if absent`);
    return null;
  }
}

// The newest snapshot for a gateway, by its own measured_at. Returns {snap, file} or null.
export function newestSnapshotOnDisk(gwKey, dir = SNAP_DIR) {
  if (!existsSync(dir)) return null;
  let best = null, bestFile = null, bestMs = -1;
  for (const f of readdirSync(dir)) {
    if (!f.startsWith(`result_${gwKey}_`) || !f.endsWith(".json")) continue;
    const snap = readJsonOrNull(join(dir, f));
    if (!snap || isCandidateCheck(snap)) continue;
    const ms = snap.measured_at ? Date.parse(snap.measured_at) : 0;
    if (ms > bestMs) { bestMs = ms; best = snap; bestFile = f; }
  }
  return best ? { snap: best, file: bestFile } : null;
}

/* resolvedSnapshotOnDisk(gwKey) -> {snap, file, runs} | null: THE RUN GEN-DATA ACTUALLY PUBLISHES.
   gen-data does not publish the newest snapshot; it publishes the newest FULL run with every strictly-
   scoped newer re-run layered over it (resolvedSnapshot). Resolving only the newest file made the oracle
   verify a 4-cell scoped re-run (or trip R3 on the base's stamp) instead of the 36-cell grid on the board,
   and made C8 read the scoped run's engine while the base run's cells were the ones shown. The SELECTION
   rule is re-derived here independently; the layering itself is the pure, directly-tested snapshots.mjs.
   `runs` lists every snapshot that contributed cells (base first), so C8 can check each one's engine. */
// Independently apply only hash-scoped publication exclusions to the oracle input.
// All unaffected cells still use the original raw measurements.
export function reviewedOracleSnapshot(snapshot, review) {
  if (!review) return snapshot;
  if (review.gateway !== snapshot.gateway || !review.reason || !Array.isArray(review.excluded_ingress))
    throw new Error('Invalid oracle run review');
  const copy = structuredClone(snapshot);
  const rows = [copy.matrix?.cells, ...Object.values(copy.matrix?.upstreams || {}).map(u=>u.cells)];
  for (const row of rows) for (const ingress of review.excluded_ingress) {
    const cell = row?.[ingress];
    if (!cell) continue;
    cell.served = 'untestable'; cell.reason = 'harness_error';
    cell.probe_note = review.reason; cell.verdict_note = review.reason;
    cell.perf = null; cell.stream = null; cell.memory = null;
  }
  for (const annotation of review.absence_notes || []) {
    const cell = copy.matrix?.upstreams?.[annotation.egress]?.cells?.[annotation.ingress]
      || copy.matrix?.cells?.[annotation.ingress];
    if (!cell || !annotation.detail || !Array.isArray(annotation.paths) || !annotation.paths.length)
      throw new Error('Invalid oracle absence review');
    for (const field of annotation.paths) {
      if (!cell.absences?.[field]) throw new Error(`Oracle review targets no recorded absence: ${field}`);
      cell.absences[field].detail = annotation.detail;
    }
  }
  return copy;
}
// `only`, when given, is the set of run hashes a rank baseline field names; no other run is read.
export function resolvedSnapshotOnDisk(gwKey, dir = SNAP_DIR, only = null, root = ROOT, suiteId = "llm") {
  if (!existsSync(dir)) return null;
  const snaps = [];
  const reviews = readJsonOrNull(join(root, "results/run-reviews.json")) || {};
  const withdrawn = readJsonOrNull(join(root, "results/withdrawn-runs.json"))?.runs || {};
  for (const f of readdirSync(dir)) {
    if (!f.startsWith(`result_${gwKey}_`) || !f.endsWith(".json")) continue;
    const digest = createHash("sha256").update(readFileSync(join(dir, f))).digest("hex");
    if (withdrawn[digest] || (only && !only.has(digest))) continue;
    const parsed = readJsonOrNull(join(dir, f));
    if (!parsed || isCandidateCheck(parsed)) continue;
    const snapSuite = parsed.suite || (suiteId === "llm" ? "llm" : suiteId);
    if (snapSuite !== suiteId) continue;
    const snap = reviewedOracleSnapshot(parsed, reviews[digest]);
    const ms = snap.measured_at ? Date.parse(snap.measured_at) : 0;
    snaps.push({ snap, file: f, ms: Number.isFinite(ms) ? ms : 0, coords: snapshotCellCoords(snap.matrix) });
  }
  if (!snaps.length) return null;
  snaps.sort((a, b) => a.ms - b.ms);
  const widest = snaps.reduce((m, x) => (x.coords.size > m.coords.size ? x : m), snaps[0]);
  const fulls = snaps.filter((x) => !isScopedRelativeTo(x.coords, widest.coords));
  const base = fulls[fulls.length - 1];
  const scoped = snaps.filter((x) => isScopedRelativeTo(x.coords, base.coords) && x.ms >= base.ms);
  if (!scoped.length || !base.snap.matrix) return { snap: base.snap, file: base.file, runs: [base] };
  let m = base.snap.matrix;
  for (const x of scoped) if (x.snap.matrix) m = layerScopedMatrix(m, x.snap.matrix, { ...x.snap, __file: x.file });
  return { snap: { ...base.snap, matrix: m }, file: base.file, runs: [base, ...scoped] };
}

// rawMatrixFor(gwKey) -> { matrix, origin, file, runs } | null. `origin` is "snapshot" | "suite".
function rawMatrixFor(gwKey, { root = ROOT, snapDir = SNAP_DIR, suiteId = "llm" } = {}) {
  const suite = suiteId === "llm" ? readJsonOrNull(join(root, "results", "matrix", `${gwKey}.json`)) : null;
  const found = resolvedSnapshotOnDisk(gwKey, snapDir, null, root, suiteId);
  const snapMs = found && found.snap.matrix && found.snap.measured_at ? Date.parse(found.snap.measured_at) : NaN;
  const suiteMs = suite && suite.measured_at ? Date.parse(suite.measured_at) : NaN;
  const s = Number.isFinite(snapMs) ? snapMs : -1;
  const d = Number.isFinite(suiteMs) ? suiteMs : -1;
  if (found && found.snap.matrix && (!suite || s >= d))
    return { matrix: found.snap.matrix, origin: "snapshot", file: found.file, runs: found.runs };
  if (suite) return { matrix: suite, origin: "suite", file: `results/matrix/${gwKey}.json`, runs: [{ snap: suite, file: `results/matrix/${gwKey}.json` }] };
  return null;
}

// hasCellMemory(m): does this matrix carry a per-cell memory window on any served cell? Memory projects
// no per-gateway record, so "is this row publishing memory?" can only be asked of the cells themselves.
// Exported so test.mjs's BOARD_HAS_DATA can reuse this predicate verbatim instead of re-implementing it:
// the guard and its harness must agree on what "this row publishes something" means, or the harness can
// declare a board populated that the guard considers empty (and vice versa).
export function hasCellMemory(m) {
  if (!m || typeof m !== "object") return false;
  for (const cells of [m.cells, ...Object.values(m.upstreams || {}).map((u) => u && u.cells)]) {
    if (!cells || typeof cells !== "object") continue;
    for (const cell of Object.values(cells)) {
      if (cell && cell.served === true && cell.memory && typeof cell.memory === "object") return true;
    }
  }
  return false;
}

// ---- the caption-literal lint (C3) + accessor-routing lint (C5) --------------
// A source token in a per-datum caption literal is the bug class (memory mislabelled "6x6"). The lints
// scan the caption-RENDERING regions of app.js/charts.py - the SWEEP_CAPTION table is the ONE allowed
// home for source tokens. Tab-level methodology prose (the chooser lead lines that describe the run
// design) is explicitly out of scope; the C3 lint targets caption(cell)/pathNote/pill/annot renderers.

function readSrc(rel) {
  const p = join(HERE, rel);
  return existsSync(p) ? readFileSync(p, "utf8") : "";
}

// ---- the lints, as PURE EXPORTED FUNCTIONS (audit #20) -----------------------------------------
// Each lint used to be an inline loop over the repo's own source, which meant it could only ever be
// observed in its GREEN state: there was no way to write a RED-before test proving the lint FIRES on the
// bug it claims to catch (and C5's could not fire at all - see below). Extracted as pure
// source-text -> findings functions, they are unit-testable against synthetic source that CONTAINS the
// violation, so "the lint works" is proven rather than assumed.

// (1) SWEEP-KEY LEAK (C3a): the internal sweep keys are caption VOCABULARY and live ONLY in the caption
// table / the seal. A key appearing as a user-facing string literal anywhere else is caption drift.
// THE TOKEN IN ANY QUOTE, AND AN EXEMPTION NARROW ENOUGH TO MEAN SOMETHING.
//
// Two holes, both in the direction of not firing. (1) Only DOUBLE-quoted tokens were scanned, so a
// single-quoted literal, a template literal or a Python f-string carrying the same token walked past a
// lint whose whole job is to catch that token in prose. (2) The exemption skipped any line matching
// `\bsource\b` or `sweep:` ANYWHERE on it - and a caption renderer is a function that is about a
// datum's source, so the lines most likely to contain the word "source" are precisely the lines this
// lint exists to police. The exemption now covers the one thing it was written for: the token appearing
// as the VALUE of a `sweep` key (provenance DATA assignment), which is checked against the text
// immediately preceding that token rather than against the line as a whole.
export const SWEEP_KEY_TOKENS = ["6x6-diagonal", "6x6-translation", "6x6-memory-window",
  "6x6-memory-diagonal", "6x6-memory-translation", "6x6-stream-diagonal", "6x6-stream-translation",
  "perf-suite", "xlate-suite", "stream-suite",
  "mcp-4x4-primary", "mcp-4x4-bridge", "mcp-4x4-stream-primary", "mcp-4x4-stream-bridge",
  "mcp-4x4-memory-window"];
export const SWEEP_KEY_RE = new RegExp(`(["'\`])(?:${SWEEP_KEY_TOKENS.join("|")})\\1`);
export function lintSweepKeys(src, name, allowRegion) {
  const errors = [];
  let inAllowed = false, sawRegion = false;
  const scan = new RegExp(SWEEP_KEY_RE.source, "g");
  src.split("\n").forEach((line, i) => {
    if (allowRegion.enter.test(line)) { inAllowed = true; sawRegion = true; }
    if (inAllowed) { if (allowRegion.exit.test(line)) inAllowed = false; return; }
    const code = line.replace(/\/\/.*$/, "").replace(/#.*$/, "");
    for (const m of code.matchAll(scan)) {
      // rec.source = {…sweep: "6x6-diagonal"…} / {"sweep": '6x6-diagonal'} is legitimate PROVENANCE
      // DATA assignment, not a caption - judged by what sits immediately before THIS token.
      if (/\bsweep["'`]?\s*[:=]\s*$/.test(code.slice(0, m.index))) continue;
      errors.push(`C3: ${name}:${i + 1} a sweep-key token leaked into a caption literal (keys live only in SWEEP_CAPTION): ${line.trim().slice(0, 80)}`);
      break;
    }
  });
  // COVERAGE means "the scanner actually parsed this file and FOUND its allowed region" - proof the lint
  // is live. The old tag was set by the EXEMPTION path (and by the error path), so a lint that never
  // scanned anything still reported itself covered (audit #20).
  return { errors, scanned: sawRegion };
}

// (2) ACCESSOR ROUTING (C5): every read of a sealed metric's number must go through metric()/mval(). The
// codebase typically binds the envelope to a local first (`const env = p[key]` /
// `const env = p && p.rps_sustained_20ms`) and reads `env.value` on a later line, so this lint is
// TAINT-BASED and whole-file rather than a same-line text match: any identifier handed to an envelope
// predicate or accessor (isEnvelope/metric/mval, or _is_env/mval in Python) IS an envelope, and reading
// its raw `.value` / `.get("value")` outside the accessor definitions themselves bypasses the reader.
const JS_ACCESSOR_DEFS = /^\s*(?:export\s+)?function\s+(?:metric|mval|isEnvelope)\b|^\s*(?:export\s+)?const\s+(?:metric|mval|isEnvelope)\s*=/;
const PY_ACCESSOR_DEFS = /^\s*def\s+(?:mval|mvalid|menote|_is_env)\b/;
// THE FIELD-NAME LINT POLICES THE WHOLE SEALED VOCABULARY, NOT FOUR NAMES OF IT.
//
// The direct-form scan below used to iterate GATED_FIELDS - the four throughput metrics - and nothing
// else, so it covered 4 of the ~20 fields seal.mjs actually seals. Every latency, ttft, gap, growth,
// plateau and RSS envelope could be dereferenced straight to its raw number and the lint reported
// green: `g.best_cell.added_latency_p99_us.value`, `g.best_cell["added_ttft_p99_us"]["value"]` and
// `g.matrix...peak_rss_mib.value` all passed a check whose whole purpose is to forbid exactly that.
// A lint that knows a fifth of its own vocabulary is the inert-check failure in miniature: it fires
// often enough to look alive while the bug class walks past it.
//
// So the direct form is DISCOVERED rather than enumerated. Each raw-deref spelling captures the FIELD
// NAME it dereferences, and seal.mjs's own `isMetricField` decides whether that name is a sealed
// metric - the same predicate gen-data seals by and C1 asserts by. There is no second list to keep in
// step: a field added to seal.mjs's vocabulary is policed here the moment it is added, and the RSS
// family (discovered by regex, never enumerated anywhere) is covered for the first time.
const ID = "[A-Za-z_$][\\w$]*";
// Each entry captures group 1 = the dereferenced field name.
const JS_FIELD_DEREFS = [
  new RegExp(`\\.(${ID})\\s*\\.value\\b`, "g"),                                        // .field.value
  new RegExp(`\\.(${ID})\\s*\\[\\s*["'\`]value["'\`]\\s*\\]`, "g"),                     // .field["value"]
  new RegExp(`\\[\\s*["'\`](${ID})["'\`]\\s*\\]\\s*\\.value\\b`, "g"),                  // ["field"].value
  new RegExp(`\\[\\s*["'\`](${ID})["'\`]\\s*\\]\\s*\\[\\s*["'\`]value["'\`]\\s*\\]`, "g"), // ["field"]["value"]
  new RegExp(`\\{[^}]*\\bvalue\\b[^}]*\\}\\s*=\\s*[^;]*\\.(${ID})\\b`, "g"),            // const { value } = x.field
];
const PY_FIELD_DEREFS = [
  new RegExp(`\\.(${ID})\\b[^\\n]*?\\.get\\(\\s*["']value["']`, "g"),
  new RegExp(`\\.(${ID})\\b[^\\n]*?\\[\\s*["']value["']\\s*\\]`, "g"),
  new RegExp(`\\[\\s*["'](${ID})["']\\s*\\][^\\n]*?\\[\\s*["']value["']\\s*\\]`, "g"),
  new RegExp(`\\[\\s*["'](${ID})["']\\s*\\][^\\n]*?\\.get\\(\\s*["']value["']`, "g"),
];
// A SEALED FIELD BOUND TO A LOCAL IS AN ENVELOPE, whether or not that local ever meets an accessor.
//
//   const rec = g.best_cell.added_latency_p50_us;
//   return rec.value;
//
// routed around BOTH passes below: the binding line carries no `.value`, and `rec` was never handed to
// metric()/mval()/isEnvelope(), so the taint set never learned it was an envelope. Two lines, no lint,
// no error - the exact shape a reader writes when the deref is inconvenient on one line. The field's
// OWN NAME is sufficient evidence of the type, so a binding read off a sealed field taints its target
// exactly as an accessor call does.
const JS_BINDING = new RegExp(`(?:const|let|var)\\s+(${ID})\\s*=\\s*([^;\\n]*)`, "g");
const PY_BINDING = new RegExp(`^\\s*(${ID})\\s*=\\s*([^\\n]*)`, "gm");
const JS_FIELD_IN_EXPR = new RegExp(`\\.(${ID})\\b|\\[\\s*["'\`](${ID})["'\`]\\s*\\]`, "g");
const PY_FIELD_IN_EXPR = new RegExp(`\\.get\\(\\s*["'](${ID})["']|\\[\\s*["'](${ID})["']\\s*\\]|\\.(${ID})\\b`, "g");
export function lintAccessorRouting(src, name, lang = "js") {
  const errors = [];
  const lines = src.split("\n");
  const isPy = lang === "py";
  const accessorDef = isPy ? PY_ACCESSOR_DEFS : JS_ACCESSOR_DEFS;
  const predicate = isPy ? /\b(?:_is_env|mval|mvalid|menote)\(\s*([A-Za-z_$][\w$]*)\s*[),]/g
    : /\b(?:isEnvelope|metric|mval)\(\s*([A-Za-z_$][\w$]*)\s*[),]/g;
  // EVERY SPELLING OF "READ THE RAW NUMBER OFF THE ENVELOPE", not just the dotted one. A lint that
  // catches `env.value` and misses `env["value"]`, `env[key].value` and `const { value } = env` is a
  // lint that a reader routes around by accident, in three keystrokes, and then reports itself green -
  // and the bracket form is the one a reader reaches for FIRST when the field name is a variable.
  const valueReads = (v) => isPy
    ? [new RegExp(`\\b${v}\\.get\\(\\s*["']value["']`),
      new RegExp(`\\b${v}\\s*\\[\\s*["']value["']\\s*\\]`),
      new RegExp(`\\b${v}\\s*\\[[^\\]]*\\]\\s*\\.get\\(\\s*["']value["']`),
      new RegExp(`\\b${v}\\s*\\[[^\\]]*\\]\\s*\\[\\s*["']value["']\\s*\\]`)]
    : [new RegExp(`\\b${v}\\.value\\b`),
      new RegExp(`\\b${v}\\s*\\[\\s*["'\`]value["'\`]\\s*\\]`),
      new RegExp(`\\b${v}\\s*\\[[^\\]]*\\]\\s*\\.value\\b`),
      new RegExp(`\\{[^}]*\\bvalue\\b[^}]*\\}\\s*=\\s*${v}\\b`)];
  // PASS 1 (whole file, so a deref on a LATER line than the binding is still caught): every identifier
  // ever handed to an envelope accessor/predicate is an envelope-typed local.
  const tainted = new Set();
  for (const m of src.matchAll(predicate)) tainted.add(m[1]);
  // PASS 1b: ...and so is every identifier bound DIRECTLY OFF A SEALED FIELD (see JS_BINDING above).
  // The name of the field is the type evidence; no accessor call is needed to know what `rec` is in
  // `const rec = g.best_cell.added_latency_p50_us`.
  {
    const bind = isPy ? PY_BINDING : JS_BINDING;
    const fieldIn = isPy ? PY_FIELD_IN_EXPR : JS_FIELD_IN_EXPR;
    bind.lastIndex = 0;
    for (const m of src.matchAll(bind)) {
      const rhs = m[2] || "";
      fieldIn.lastIndex = 0;
      for (const f of rhs.matchAll(fieldIn)) {
        const nm = f.slice(1).find((x) => x != null);
        if (nm && isMetricField(nm)) { tainted.add(m[1]); break; }
      }
    }
  }
  // PASS 2: mark the line ranges that ARE the accessor definitions - the one place `.value` is legal.
  const inAccessor = new Array(lines.length).fill(false);
  for (let i = 0; i < lines.length; i++) {
    if (!accessorDef.test(lines[i])) continue;
    const indent = (lines[i].match(/^\s*/) || [""])[0].length;
    for (let j = i; j < lines.length; j++) {
      inAccessor[j] = true;
      if (j > i && lines[j].trim() && (lines[j].match(/^\s*/) || [""])[0].length <= indent &&
        !/^\s*[})\]]/.test(lines[j])) break;
      if (j > i && new RegExp(`^\\s{0,${indent}}[}]`).test(lines[j])) break;
    }
  }
  lines.forEach((line, i) => {
    if (inAccessor[i]) return;
    const code = isPy ? line.replace(/#.*$/, "") : line.replace(/\/\/.*$/, "");
    // (a) the direct form: a metric FIELD dereferenced straight to its raw number, in any spelling.
    // The field name is DISCOVERED from the deref and judged by seal.mjs's isMetricField, so this arm
    // covers the whole sealed vocabulary (gated, latency, ttft/gap, memory, and the RSS family that no
    // list anywhere enumerates) instead of the four GATED_FIELDS it used to know about.
    for (const re of (isPy ? PY_FIELD_DEREFS : JS_FIELD_DEREFS)) {
      re.lastIndex = 0;
      for (const m of code.matchAll(re)) {
        const f = m[1];
        if (!f || !isMetricField(f)) continue;
        errors.push(`C5: ${name}:${i + 1} reads .${f}'s raw value directly (must route through metric()/mval()): ${line.trim().slice(0, 80)}`);
      }
    }
    // (b) the form the codebase ACTUALLY uses: an envelope bound to a local, then dereferenced.
    for (const v of tainted) {
      if (valueReads(v).some((re) => re.test(code)))
        errors.push(`C5: ${name}:${i + 1} reads the raw value off envelope-typed \`${v}\` (must route through metric()/mval()): ${line.trim().slice(0, 80)}`);
    }
  });
  return { errors, scanned: lines.length > 1, tainted };
}

// (2b) COVERAGE WIRING (R2): every declared invariant branch has a LIVE call site tagging it.
//
// THE ANTI-INERT GATE WAS ITSELF INERT, AND ON A PARTIAL BOARD IT COULD NOT BE ANYTHING ELSE.
//
// R2's runtime coverage check asks "was every required branch exercised by this bundle". Mid-run that
// question has no honest answer - a branch can be silent because its input has not landed yet - so the
// finding is downgraded to a warning while the board is still filling (see the long note at the R2
// gate below, which is right about the tension it describes). The cost was that on a 5-of-14 board the
// ERROR arm was unreachable, and therefore so was every consequence of switching a check OFF: comment
// out the one line that tags R1.oracle and both `node check-consistency.mjs` and `node test.mjs` still
// exited 0. The independent oracle could be disabled entirely and the publish gate stayed green.
//
// "THIS BRANCH HAD NO INPUT" AND "THIS BRANCH IS NOT WIRED UP" ARE DIFFERENT FACTS, and only the first
// one depends on how full the board is. The second is a property of the SOURCE: a branch that no
// surviving call site tags can never be exercised by any bundle, complete or not, and that is a defect
// today rather than a maybe-tomorrow. So it is checked statically, against this file's own text, and
// it is an ERROR unconditionally - board completeness has nothing to say about whether a line exists.
//
// A commented-out call site is not a call site: a leading `//` on the line is precisely how a check
// gets switched off "temporarily", so any tag whose line has a comment marker before it is ignored.
// The reverse direction is checked too: a call site tagging a branch nobody declared is a token that
// can never be required, which is the same hole approached from the other side (it is how C8.engine
// was tagged-but-undeclared, hard-failing every stamped board).
export function lintCoverageWiring(src, branches) {
  const errors = [];
  const live = new Set();
  src.split("\n").forEach((line) => {
    for (const m of line.matchAll(/covered\(\s*["'`]([^"'`]+)["'`]\s*\)/g)) {
      if (line.slice(0, m.index).includes("//")) continue;   // commented out = switched off, not wired
      live.add(m[1]);
    }
  });
  for (const b of branches)
    if (!live.has(b))
      errors.push(`R2: wiring - declared invariant branch "${b}" has NO live call site tagging it in check-consistency.mjs ` +
        `(the branch cannot be exercised by ANY bundle, so its silence is not "no input yet" - the check is off)`);
  for (const b of live)
    if (!branches.includes(b))
      errors.push(`R2: wiring - branch "${b}" is tagged in check-consistency.mjs but is not declared in CHECK_BRANCHES ` +
        `(an undeclared token can never be REQUIRED of anything, so the branch it names is unguarded)`);
  return { errors, live };
}

// C3b AND C3c ARE GONE WITH THE PIPELINE THEY POLICED.
//
// C3b asserted that each of charts.py's three lanes fed its own `_<lane>_source` stamp to
// `_sweep_label`, so no lane could ship PNGs carrying numbers with no provenance disclosure. C3c
// parsed charts.py's SWEEP_CAPTION key set and compared it to app.js's, so two caption vocabularies
// in two languages could not drift apart.
//
// Both existed because the board had a SECOND renderer, written in another language, publishing the
// same numbers with its own captions. It does not any more: the Charts tab draws from the bundle in
// the browser, so there is one renderer, one caption vocabulary, and nothing to hold in sync. A guard
// that parses a deleted file cannot fail honestly - it fails because the file is absent, which is not
// the defect it was written to catch.

// ---- the INDEPENDENT ORACLE (Design F R1) --------------------------------------------------------
// Re-derive what a metric MUST publish from the RAW artifact, through a path DISJOINT from
// metric()/seal.mjs.
//
// THE ORACLE NO LONGER RE-DERIVES A GATE, because there is no longer a gate: a present number is always
// published (see seal.mjs). What it re-derives now is the two FACTS that ride with the number - the rig
// ceiling the measurement was taken against and the fraction of it reached - because those are published
// and anything published must be verified. An oracle that checked only the value would let a headroom
// fraction attach to the wrong metric, or drift from the ceiling it claims to be a fraction of, and
// report green.
//
// WHICH FIELDS' FACTS A METRIC CARRIES. Almost always its own, with one deliberate exception:
// `streams_sustained_fps` is the rate produced by the SAME bisect that produced `streams_sustained`, so
// it carries no comparison of its own and inherits the count's (gen-data.mjs seals it that way for
// exactly this reason, see AUDIT #11 there). Looking for a name that is never written yields `undefined`
// and the oracle would demand no headroom for a rate the bundle correctly annotates - the shape of the
// bug that blocked the deploy for two days on the retired flag's name.
const STREAM_FACT_OWNER = { streams_sustained_fps: "streams_sustained" };
export function comparisonFactsFor(raw, field) {
  const owner = STREAM_FACT_OWNER[field] || field;
  // The stream metrics' ceiling is DERIVED from the mock's pacing and named `*_mock_ceiling`; the
  // throughput metrics' is MEASURED and named `*_rig_ceiling`. One of the two is present per field.
  const ceiling = raw[`${owner}_mock_ceiling`] ?? raw[`${owner}_rig_ceiling`] ?? null;
  return { headroom: raw[`${owner}_headroom`] ?? null, ceiling };
}

// WHAT THE BOARD SHOULD SHOW FOR ONE RAW VALUE, resolved by the same function the seal uses.
//
// This used to restate the rule. It implemented the capacity branch only, so every PACED field whose
// mock-bound flag was true had the seal publish (correctly - matching a paced target is the gateway
// keeping up, not a mock ceiling) while the oracle demanded null. Twenty-five of those mismatches
// blocked the deploy on every commit for two days, and the board went stale while the numbers it
// should have been showing sat in the repo.
//
// An independent oracle is worth having because it re-derives the answer from the RAW artifact
// instead of trusting the bundle. That independence is about the DATA PATH, not about owning a
// second copy of the display rule: a second copy does not catch drift, it IS the drift.
// How many gateways the repo DECLARES, read from the manifests rather than from the bundle: the
// bundle only knows who has published, which is the very thing being judged.
function declaredGatewayKeys(root = ROOT, suiteId = "llm") {
  try {
    const dir = join(root, "gateways");
    if (!existsSync(dir)) return [];
    return readdirSync(dir).filter((d) => {
      try {
        if (d === "archived" || !statSync(join(dir, d)).isDirectory() || !existsSync(join(dir, d, "definition.json"))) return false;
        if (suiteId === "llm") return true;
        if (existsSync(join(dir, d, "suites", `${suiteId}.json`))) return true;
        const def = readJsonOrNull(join(dir, d, "definition.json"));
        return Boolean(def && def.suites && def.suites[suiteId]);
      } catch { return false; }
    });
  } catch { return []; }
}
export function declaredGatewayCount(root = ROOT, suiteId = "llm") { return declaredGatewayKeys(root, suiteId).length; }

export function oracleExpected(raw, absentReason = null) {
  return displayedValue(raw, { absentReason });
}

// WHAT THE WHOLE ENVELOPE MUST SAY, not only what number it must show.
//
// The oracle compared `.v` and nothing else, which left everything the envelope says ABOUT its number
// unverified: a reason flattened back to "not_measured" (the exact regression the absence-carrying seal
// was written to end), a zero-note swapped so a measured streaming failure published as a missing RPS
// ceiling, a lost `detail` that is the evidence a reader is shown - every one of them preserves the
// number and so every one of them verified green. The reason WAS measured; it is data, and data the
// board renders, so the oracle re-derives it exactly as it re-derives the value.
//   value      - through displayedValue, the one display rule.
//   reason     - the engine's absence token for a hole.
//   note       - a certified 0's meaning, from seal.mjs's zeroNoteFor: the one place that map lives.
//   detail     - the engine's prose for the absence, which must survive the seal.
//   headroom   - the fraction of the rig's own ceiling the measurement reached, and
//   ceiling    - the ceiling that fraction is of. Both null when the engine had no usable reference,
//                which costs the facts and NOT the value.
//
// The `reason: "mock_bound"|"unverifiable"` branch is gone with the suppression that produced it. Nothing
// here can return a null value for a raw number that is present, which is the property C2 asserts from
// the other direction.
export function oracleEnvelope(raw, { absent = null, zeroNote = null, headroom = null, ceiling = null } = {}) {
  const absentReason = absent && absent.reason ? absent.reason : null;
  const v = displayedValue(raw, { absentReason });
  const facts = {
    headroom: Number.isFinite(headroom) ? headroom : null,
    ceiling: Number.isFinite(ceiling) ? ceiling : null,
  };
  const none = { v, reason: null, note: null, detail: null, ...facts };
  if (raw == null)
    return { ...none, reason: absentReason || "not_measured", detail: (absent && absent.detail) || null,
      // An absent metric publishes no comparison: seal.mjs attaches the facts through `withExtras`,
      // which the absent branch returns before reaching.
      headroom: null, ceiling: null };
  if (Number(raw) === 0) return { ...none, v: 0, note: zeroNote };
  return none;
}

// ---- R4: the SELECTION itself, re-derived --------------------------------------------------------
// The oracle above verifies the numbers at the coordinates the BUNDLE CLAIMS. That left the choice of
// coordinates entirely unchecked: a projection that picked the wrong cell publishes correct values
// under the wrong name, and every value comparison agrees with it. So the board could show one
// gateway's second-best diagonal as its headline, or a translation cell the fair tier should have
// outranked, and the independent oracle would report green on every number.
//
// These re-derive WHICH cell each projected record must be, from the raw artifact and the PUBLISHED
// rule (gen-data.mjs bestCell/translationCell). That is a second implementation of a ranking, which is
// what deferred it - but the alternative is a check that verifies the arithmetic of an answer without
// ever asking whether it is the answer to the right question. It is written against the rule as stated
// in gen-data's own comments, so a deliberate rule change fails here loudly and is updated in both
// places, which is the point.
// oracleAddedP99Rank(cell): the rank a candidate sorts by. A measured p99 ranks as itself; a
// below-resolution absence ranks 0 (the best reading the rig can express, not a hole); anything else
// sorts last.
export function oracleAddedP99Rank(cell) {
  const perf = cell && cell.perf;
  if (perf && perf.added_latency_p99_us != null) return perf.added_latency_p99_us;
  const a = absentEntryOf(cell && cell.absences, "perf", "added_latency_p99_us");
  return a && a.reason === "below_resolution" ? 0 : Infinity;
}
// The diagonal best_cell must be projected from: the canonical openai diagonal when it is served, else
// the served diagonal with the lowest p99 rank (first wins a tie, as the reduce does).
export function oracleBestDialect(m) {
  const diag = [];
  for (const [egress, up] of Object.entries(upstreamsOf(m))) {
    const cell = up && up.cells && up.cells[egress];
    if (cell && cell.served === true && cell.perf) diag.push({ dialect: egress, cell });
  }
  if (!diag.length) return null;
  const openai = diag.find((d) => d.dialect === "openai");
  const win = openai || diag.reduce((a, b) => (oracleAddedP99Rank(b.cell) < oracleAddedP99Rank(a.cell) ? b : a));
  return win.dialect;
}
export function oracleRepresentativeCell(m, suite = null) {
  if (!suite || suite.id === "llm") {
    const d = oracleBestDialect(m);
    return d ? { ingress: d, egress: d, dialect: d } : null;
  }
  const ups = upstreamsOf(m);
  for (const coord of suite.representative_priority || []) {
    const [ing, eg] = String(coord).split(">");
    const cell = ups?.[eg]?.cells?.[ing];
    if (cell && cell.served === true && cell.perf) return { ingress: ing, egress: eg, dialect: coord };
  }
  const cands = [];
  for (const [egress, up] of Object.entries(ups)) {
    for (const [ingress, cell] of Object.entries((up && up.cells) || {})) {
      if (cell && cell.served === true && cell.perf) cands.push({ ingress, egress, dialect: `${ingress}>${egress}`, cell });
    }
  }
  if (!cands.length) return null;
  const primary = cands.filter((c) => isPrimaryPair(suite, c.ingress, c.egress));
  const pool = primary.length ? primary : cands;
  const win = pool.reduce((a, b) => (oracleAddedP99Rank(b.cell) < oracleAddedP99Rank(a.cell) ? b : a));
  return { ingress: win.ingress, egress: win.egress, dialect: win.dialect };
}
// The translation/bridge cell that must be projected: the FAIR tier when the matrix measured any,
// else any served cross-protocol cell it did measure; lowest p99 rank wins, first on a tie.
export function oracleTranslationPath(m, suite = null) {
  const fair = [], any = [];
  const defaultIn = suite?.default_pair?.ingress || "openai";
  const defaultOut = suite?.default_pair?.egress || "openai";
  for (const [egress, up] of Object.entries(upstreamsOf(m))) {
    for (const [ingress, cell] of Object.entries((up && up.cells) || {})) {
      if (!suite || suite.id === "llm") {
        if (ingress === egress) continue;
      } else {
        if (isPrimaryPair(suite, ingress, egress)) continue;
      }
      if (!(cell && cell.served === true && cell.perf)) continue;
      if (oracleAddedP99Rank(cell) === Infinity) continue;
      const cand = { ingress, egress, cell };
      if (ingress === defaultIn && egress !== defaultOut) fair.push(cand);
      any.push(cand);
    }
  }
  const cands = fair.length ? fair : any;
  if (!cands.length) return null;
  const w = cands.reduce((a, b) => (oracleAddedP99Rank(b.cell) < oracleAddedP99Rank(a.cell) ? b : a));
  return { ingress: w.ingress, egress: w.egress };
}

// The engine's absence reason for one raw field, read from the raw cell's sibling `absences` map
// (block-prefixed keys: "perf.added_latency_p50_us"). The oracle needs it because some absences
// DISPLAY as 0 (see displayedValue), and an oracle blind to the reason would demand null for
// the very value the seal correctly publishes.
export function absentEntryOf(absences, prefix, k) {
  if (!absences || typeof absences !== "object") return null;
  return absences[`${prefix}.${k}`] || absences[k] || null;
}
/* oracleRungs(sweep) -> Map(conc -> {rps, p99_us}): the median of the windows without failures at each
   concurrency (stats::median), written without seal.mjs's sealRungs. The engine's own readings judge a
   concurrency by all of its windows; this table does not. */
export function oracleRungs(sweep) {
  const median = (xs) => {
    const s = xs.filter(Number.isFinite).sort((a, b) => a - b), n = s.length;
    return !n ? null : n % 2 ? s[(n - 1) / 2] : (s[n / 2 - 1] + s[n / 2]) / 2;
  };
  const byConc = new Map();
  for (const w of Array.isArray(sweep) ? sweep : [])
    if (w && Number.isFinite(w.conc)) byConc.set(w.conc, [...(byConc.get(w.conc) || []), w]);
  return new Map([...byConc].map(([conc, windows]) => {
    const clean = windows.filter((w) => Number.isFinite(w.rps) && w.fail === 0 && (w.ok == null || w.ok > 0));
    return [conc, { rps: median(clean.map((w) => w.rps)), p99_us: median(clean.map((w) => w.p99_us)) }];
  }));
}

export function absentReasonFor(absences, prefix, k) {
  const e = absentEntryOf(absences, prefix, k);
  return e && e.reason ? e.reason : null;
}

// opts.syntheticFixture: this bundle is a HAND-BUILT fixture with no on-disk oracle (an invariant
// unit-test), so the "a matrix-sourced publish must be oracle-verifiable" requirement is waived. AUDIT
// #18: this replaces the old SILENT hatch (`no results/matrix on disk anywhere => the whole oracle layer
// is not required`), which the REAL bundle could fall into - an unverifiable publish would then pass. The
// waiver is now an EXPLICIT caller opt-in that the CLI never passes, so a real bundle can never take it.
export function checkConsistency(data, app, opts = {}) {
  const { syntheticFixture = false } = opts;
  const root = opts.root || ROOT;
  const suiteId = opts.suite || data?.suite || "llm";
  const isLlm = suiteId === "llm";
  const suiteSpec = loadSuite(suiteId, root);
  const suiteSnapDir = join(root, suiteSpec.snapshot_dir || (isLlm ? "results/snapshots" : `results/snapshots/${suiteId}`));
  const suiteDefaultBoundMs = suiteSpec.default_bound_ms !== undefined ? suiteSpec.default_bound_ms : DEFAULT_BOUND_MS;
  const errors = [];
  const warnings = [];
  if (!syntheticFixture && root === ROOT) {
    for (const mismatch of assertRegistryMatchesDisk(root)) errors.push(`C10: ${mismatch}`);
  }
  const cover = new Set();
  const covered = (tag) => cover.add(tag);
  // AUDIT #16: how many independent-oracle comparisons ACTUALLY ran. Coverage is claimed from this
  // counter, never from merely reaching the branch.
  let oracleCompared = 0;
  // AUDIT #21: coverage is now PER-GATEWAY, not a single global counter. The old `oracleCompared > 0`
  // gate was satisfied by ONE oracled row, so twelve completely unoracled gateways still reported the
  // R1.oracle branch as covered. These two sets are reconciled at the end: every gateway that publishes
  // a matrix-sourced number must appear in oracledKeys.
  const matrixPublishers = new Set();
  const oracledKeys = new Set();
  // Gateways where a cell or a whole block could not be compared at all. Oracle credit is per gateway,
  // so a row that lost a block in silence used to keep the credit its OTHER blocks earned; these are
  // subtracted before the reconciliation below, which is what makes "this gateway was oracled" mean
  // "all of it was" rather than "some of it was".
  const unverified = new Set();
  // gateway -> the runs behind its published grid, resolved once per gateway: reading them is the slow part.
  const resolvedRuns = new Map();

  // ---- C1 + C2: envelope integrity across the WHOLE bundle -------------------
  // Walk every object. (C1) a *_mock_bound key must not survive; a gated metric field must be an envelope,
  // never a bare number. (C2) a suppressed envelope has value:null and no other numeric field on it.
  // `timings_s` IS A COST RECORD, NOT A METRIC BLOCK, and its keys collide with metric names.
  //
  // It maps each metric GROUP to the seconds that group spent on this cell, so it legitimately
  // carries keys named `cpu_fps` and `streams_sustained` whose values are DURATIONS. C1 matches on
  // the field NAME, so it read those seconds as unsealed metrics and blocked the deploy the first
  // time a real snapshot carried them - the engine only started serializing timings_s today, so the
  // collision could not appear until a box published. A duration is not a measurement of the
  // gateway and must not be sealed; the subtree is skipped whole, the way rss_series and
  // load_recipe already are by not being metric fields at all.
  const walk = (node, path, inTimings = false) => {
    if (Array.isArray(node)) { node.forEach((v, i) => walk(v, `${path}[${i}]`, inTimings)); return; }
    if (node == null || typeof node !== "object") return;
    if (inTimings) return;
    for (const [k, v] of Object.entries(node)) {
      if (k === "timings_s") { covered("C1.timings"); continue; }
      /* `absences` IS A REASON MAP, NOT A METRIC BLOCK, and it is skipped whole for the same reason
         `timings_s` is: its keys are metric names but its values are {reason, detail} records, which
         are not envelopes and are never supposed to be.

         It only surfaced when memory absences started appearing on refuted cells. The perf and
         stream entries were already there and passed silently because `isMetricField` is false for
         "perf.added_latency_p50_us" and true for "memory.peak_rss_mib" - the memory vocabulary
         registers its prefixed names and the others do not - so C1 was inspecting one third of this
         map and ignoring the rest. Reading a reason record as a partial envelope is a false
         positive whichever third it lands on.

         The map's own contract - every published null carries a reason - is checked by the absence
         invariants and by bench-audit.py, which is where it belongs. */
      if (k === "absences") { covered("C1.absences"); continue; }
      if (k.endsWith("_mock_bound")) {
        errors.push(`C1: ${path}.${k} - a raw *_mock_bound flag survives in the bundle (must be consumed at seal time)`);
        covered("C1.mock_bound");
      }
      if (isMetricField(k)) {
        covered("C1.field");
        // EVERY MALFORMED SHAPE, not just a bare number.
      //
      // This read `!isEnvelope(v) && typeof v === "number"`, so the ONLY thing it could catch was a raw
      // numeric leak. A metric field carrying a bare string, a boolean, an array, or - the dangerous
      // one - a HALF-BUILT envelope like `{value: 20057}` with `certified` dropped or renamed, matched
      // neither branch and sailed through. `isEnvelope` requires `typeof x.certified === "boolean"`, so
      // an under-built envelope is not an envelope, and it was not a number either, so nothing fired.
      // C1's own claim is "no raw ungated metric field exists in the bundle"; for those shapes it was
      // not being checked at all, and this file is the deploy gate.
      // A BARE null IS NOT AN ABSENCE EITHER: seal.mjs's three envelope forms all carry `certified`, and a
      // not-measured value carries its reason. A bare null in a metric field is an unsealed hole with no
      // reason, which this branch used to wave through.
      if (v === null)
        errors.push(`C1: ${path}.${k} is a bare null, not a sealed envelope (an absence must carry its reason)`);
      else if (!isEnvelope(v) && v !== undefined) {
          // The message names WHAT was found, because the fix for a bare number and the fix for a
          // half-built envelope are different, and `${v}` renders an object as "[object Object]".
          const shape = Array.isArray(v) ? "an array"
            : typeof v === "object" ? `a partial envelope missing \`certified\`: ${JSON.stringify(v)}`
            : `a bare ${typeof v}`;
          errors.push(`C1: ${path}.${k} is ${shape}, not a sealed envelope (a raw ungated metric field survives)`);
        } else if (isEnvelope(v)) {
          if (v.suppressed === true) {
            covered("C2.suppressed");
            if (v.value !== null) errors.push(`C2: ${path}.${k} is suppressed but value=${v.value} (a suppressed metric must expose no value)`);
            for (const [sk, sv] of Object.entries(v))
              if (sk !== "value" && typeof sv === "number")
                errors.push(`C2: ${path}.${k} is suppressed but carries a recoverable numeric field ${sk}=${sv}`);
          } else if (v.value != null) {
            covered("C1.certified");
          }
        }
      }
      walk(v, `${path}.${k}`);
    }
  };
  walk({ gateways: data.gateways || [], archived_gateways: data.archived_gateways, rank_baseline: data.rank_baseline }, "data");

  // ---- R1: one row against its raw artifact. `row` is what the errors call it: a gateway, a rank
  // baseline row or an archived row.
  //
  // WHAT THE BUNDLE SHOWS for one sealed metric, as the same tuple oracleEnvelope re-derives: the
  // displayed number AND everything the envelope says about it. The number still comes through
  // app.metric(), the reader every surface uses; the rest is read off the envelope directly,
  // because it IS the envelope's own testimony and that is what is being verified.
  const shownOf = (env) => ({
    v: app.metric(env).v,
    reason: env && env.reason != null ? env.reason : null,
    note: env && env.note != null ? env.note : null,
    detail: env && env.detail != null ? env.detail : null,
    headroom: env && Number.isFinite(env.headroom) ? env.headroom : null,
    ceiling: env && Number.isFinite(env.rig_ceiling) ? env.rig_ceiling : null,
  });
  const say = (e) => `value=${e.v} reason=${e.reason} note=${e.note} headroom=${e.headroom} ceiling=${e.ceiling}` +
    (e.detail != null ? ` detail=${JSON.stringify(e.detail)}` : "");
  const cmp = (row, label, shown, expected) => {
    oracleCompared += 1;
    oracledKeys.add(row);
    for (const f of ["v", "reason", "note", "detail", "headroom", "ceiling"]) {
      if (shown[f] === expected[f]) continue;
      errors.push(`R1: ${row}.${label}: the RAW matrix on disk implies [${say(expected)}] but the sealed ` +
        `envelope carries [${say(shown)}] - they disagree on \`${f}\` (independent-oracle mismatch)`);
      return;
    }
  };
  // The oracle's own view of one raw field, with the comparison's facts resolved from the raw
  // artifact rather than read back off the bundle being judged.
  const expectOf = (rawSub, absences, prefix, k) => oracleEnvelope(rawSub[k], {
    ...comparisonFactsFor(rawSub, k),
    absent: absentEntryOf(absences, prefix, k),
    zeroNote: zeroNoteFor(k),
  });
  // THE FRONTIER AND ITS RUNGS ARE ARRAYS, which the per-field loops never reach. Readings are matched by
  // bound, not by position: every bound the artifact read must be published, with its rate, its absence
  // reason and the evidence beside it, and no bound may appear that the artifact never read.
  const list = (x) => (Array.isArray(x) ? x : []);
  const cmpFrontier = (row, label, sealedSub, rawSub, absences) => {
    const boundOf = (ms) => (ms == null ? "unbounded" : `${ms}ms`);
    const shownAt = new Map(list(sealedSub.frontier).map((r) => [boundOf(r.bound_ms), r]));
    const rawAt = new Map(list(rawSub.frontier).map((r) => [boundOf(r.p99_bound_us == null ? null : Math.round(r.p99_bound_us / 1000)), r]));
    const evidence = (r) => JSON.stringify({
      ...Object.fromEntries(["concurrency", "p99_us", "first_disqualified_conc"].map((k) => [k, Number.isFinite(r[k]) ? r[k] : null])),
      lower_bound: r.lower_bound === true });
    for (const at of new Set([...rawAt.keys(), ...shownAt.keys()])) {
      const s = shownAt.get(at), r = rawAt.get(at);
      if (!s || !r) {
        errors.push(`R1: ${row}.${label}.frontier.${at}: the reading exists only in the ${s ? "published bundle" : "raw artifact"}`);
        unverified.add(row);
        continue;
      }
      cmp(row, `${label}.frontier.${at}.rps`, shownOf(s.rps), oracleEnvelope(r.rps, { absent: absentEntryOf(absences, "perf", `frontier.${at}.rps`) }));
      if (evidence(s) !== evidence(r))
        errors.push(`R1: ${row}.${label}.frontier.${at}: the evidence beside the rate reads ${evidence(s)} but the raw artifact recorded ${evidence(r)}`);
    }
  };
  const cmpRungs = (row, label, sealedSub, rawSub) => {
    const shownRungs = new Map(list(sealedSub.rungs).map((r) => [r.conc, r])), rawRungs = oracleRungs(rawSub.sweep_max_proxy);
    for (const conc of new Set([...rawRungs.keys(), ...shownRungs.keys()])) {
      const s = shownRungs.get(conc), r = rawRungs.get(conc);
      if (s && r && app.metric(s.rps).v === r.rps && s.p99_us === r.p99_us) continue;
      errors.push(`R1: ${row}.${label}.rungs[c=${conc}]: the sweep's clean windows imply ${JSON.stringify(r ?? null)} but the bundle ` +
        `carries ${s ? JSON.stringify({ rps: app.metric(s.rps).v, p99_us: s.p99_us }) : "no such rung"}`);
    }
  };
  // Every metric either side names: a field the bundle dropped is only in the raw block or its absences.
  const metricKeys = (sealedSub, rawSub, absences, prefix) => new Set([...Object.keys(sealedSub), ...Object.keys(rawSub),
    ...Object.keys(absences || {}).filter((k) => k.startsWith(`${prefix}.`)).map((k) => k.slice(prefix.length + 1))].filter(isMetricField));
  // THE DOLLAR LANES, from the raw rate at the default bound and the disclosed price, never through gen-data's
  // costLanes(). A cost at no rate, or at a rate of zero, is undefined: it is never $0.
  const cmpDollars = (row, label, shown, rawSub, absences) => {
    covered("R1.dollars");
    const boundUs = suiteDefaultBoundMs == null ? null : suiteDefaultBoundMs * 1000;
    const rate = list(rawSub.frontier).find((r) => (r.p99_bound_us ?? null) === boundUs)?.rps ?? null;
    const why = absentReasonFor(absences, "perf", `frontier.${boundUs == null ? "unbounded" : `${suiteDefaultBoundMs}ms`}.rps`) || "not_measured";
    const zeroRate = (rate ?? displayedValue(null, { absentReason: why })) === 0;
    const want = {
      rps_per_dollar: rate == null ? { v: zeroRate ? 0 : null, reason: why } : { v: rate / HOURLY_USD, reason: null },
      cost_per_million_usd: rate > 0 ? { v: HOURLY_USD * 1e6 / 3600 / rate, reason: null } : { v: null, reason: zeroRate ? "not_applicable" : why },
    };
    for (const lane of DOLLAR_LANES) {
      const env = shown[lane], v = app.metric(env).v, w = want[lane];
      const near = v === w.v || (v != null && w.v != null && Math.abs(v - w.v) <= w.v * 1e-9);
      if (!isEnvelope(env) || !near || (env.reason ?? null) !== w.reason)
        errors.push(`R1: ${row}.${label}.${lane}: the raw rate ${rate} at $${HOURLY_USD}/hour implies ${JSON.stringify(w)} but the bundle carries ${JSON.stringify(env ?? null)}`);
    }
    for (const [k, w] of [["gateway_hourly_usd", HOURLY_USD], ["priced_at_bound_ms", suiteDefaultBoundMs]])
      if (shown[k] !== w) errors.push(`R1: ${row}.${label}.${k} reads ${JSON.stringify(shown[k])} but the lanes beside it are priced at ${JSON.stringify(w)}`);
  };
  const verifyRow = (g, m, row) => {
    const cellAt = (ingress, egress) => rawCellAt(m, ingress, egress);
    // (a) EVERY sealed matrix cell, perf + stream, gated + ungated. The artifact's own cells are walked
    // first: a cell the projection lost is not in the bundle to be found there.
    for (const [egress, up] of Object.entries(upstreamsOf(m))) {
      for (const [ingress, rawCell] of Object.entries((up && up.cells) || {})) {
        const shown = g.matrix?.upstreams?.[egress]?.cells?.[ingress];
        const at = `matrix[${ingress}->${egress}]`;
        if (!shown) {
          errors.push(`R1: ${row}.${at}: the raw artifact recorded this cell but it is missing from the published bundle`);
          unverified.add(row);
        } else if (JSON.stringify(shown.served) !== JSON.stringify(rawCell.served)) {
          errors.push(`R1: ${row}.${at}: published as served=${JSON.stringify(shown.served)} but the raw artifact recorded served=${JSON.stringify(rawCell.served)}`);
        }
      }
    }
    for (const [egress, up] of Object.entries((g.matrix && g.matrix.upstreams) || {})) {
      for (const [ingress, cell] of Object.entries((up && up.cells) || {})) {
        const at = `matrix[${ingress}->${egress}]`;
        const rawCell = cellAt(ingress, egress);
        // A CELL THE ORACLE CANNOT FIND IS NOT A CELL THE ORACLE CHECKED. Skipping in silence is how
        // a gateway whose cells the oracle never located still counted as an oracled gateway.
        if (!rawCell) {
          errors.push(`R1: ${row}.${at}: the bundle publishes this cell but the raw artifact on disk carries no ` +
            `cell at those coordinates - not one of its numbers can be verified`);
          unverified.add(row);
          continue;
        }
        // cell.memory joins perf/stream here: since memory became a PER-CELL record it is displayed
        // straight off these cells, so leaving it out would mean the board's whole memory lane
        // published unoracled numbers. Its fields are ungated (RSS + growth rate + time to plateau).
        for (const [prefix, sealedSub, rawSub] of [["perf", cell && cell.perf, rawCell.perf],
          ["stream", cell && cell.stream, rawCell.stream], ["memory", cell && cell.memory, rawCell.memory]]) {
          if (!sealedSub && !rawSub) continue;
          // A WHOLE BLOCK MISSING ON ONE SIDE IS THE LOUDEST THING IN THIS FILE, not the quietest.
          // `!sealedSub || !rawSub -> continue` skipped a gateway's entire perf, stream or memory
          // lane without a word, while the gateway still earned its per-gateway oracle credit from
          // whichever block did compare - so a bundle that lost a block wholesale, or invented one
          // the artifact never carried, verified green and reported itself covered.
          if (!sealedSub || !rawSub) {
            errors.push(`R1: ${row}.${at}.${prefix}: the block exists in the ${sealedSub ? "published bundle" : "raw artifact"} ` +
              `but not in the ${sealedSub ? "raw artifact" : "published bundle"} - every metric in it went unverified`);
            unverified.add(row);
            continue;
          }
          for (const k of metricKeys(sealedSub, rawSub, rawCell.absences, prefix))
            cmp(row, `${at}.${k}`, shownOf(sealedSub[k]), expectOf(rawSub, rawCell.absences, prefix, k));
          if (prefix !== "perf") continue;
          cmpFrontier(row, at, sealedSub, rawSub, rawCell.absences);
          cmpRungs(row, at, sealedSub, rawSub);
          cmpDollars(row, at, sealedSub, rawSub, rawCell.absences);
        }
      }
    }
    // (b) the PROJECTED records: best_cell, translation_cell, streaming. (Memory projects none.)
    const pathCoord = (p, preferDialect = false) => {
      if (!p) return null;
      if (preferDialect && isLlm) return p.dialect ? cellAt(p.dialect, p.dialect) : null;
      const ing = p.ingress ?? p.dialect;
      const eg = p.egress ?? p.dialect;
      return ing && eg ? cellAt(ing, eg) : null;
    };
    for (const [name, rec, rawCellSel, prefix] of [
      ["best_cell", g.best_cell, pathCoord(g.best_cell && g.best_cell.path, true), "perf"],
      ["translation_cell", g.translation_cell, pathCoord(g.translation_cell && g.translation_cell.path, false), "perf"],
      ["streaming", g.streaming, pathCoord(g.streaming && g.streaming.path, true), "stream"],
    ]) {
      const raw = rawCellSel && rawCellSel[prefix];
      if (!rec || !rec.source || rec.source.kind !== "matrix") continue;
      if (!raw) {
        errors.push(`R1: ${row}.${name} claims the ${JSON.stringify(rec.path || null)} cell of the matrix, but the raw artifact has no ${prefix} block there - its numbers cannot be verified`);
        unverified.add(row);
        continue;
      }
      for (const k of metricKeys(rec, raw, rawCellSel.absences, prefix))
        cmp(row, `${name}.${k}`, shownOf(rec[k]), expectOf(raw, rawCellSel.absences, prefix, k));
      if (prefix !== "perf") continue;
      cmpFrontier(row, name, rec, raw, rawCellSel.absences);
      cmpRungs(row, name, rec, raw);
      if (name === "best_cell") cmpDollars(row, name, rec, raw, rawCellSel.absences);
    }
    // (c) R4: the SELECTION, re-derived from the raw artifact rather than read off the bundle.
    const bestPath = g.best_cell && g.best_cell.path;
    const bestDialect = bestPath && bestPath.dialect;
    const wantRep = oracleRepresentativeCell(m, suiteSpec);
    const wantBest = wantRep ? wantRep.dialect : null;
    const wantXlate = oracleTranslationPath(m, suiteSpec);
    const fromMatrix = (rec) => !!(rec && rec.source && rec.source.kind === "matrix");
    for (const [name, rec, want] of [["best_cell", g.best_cell, wantBest],
      ["translation_cell", g.translation_cell, wantXlate && `${wantXlate.ingress}->${wantXlate.egress}`],
      ["streaming", g.streaming, wantRep && cellAt(wantRep.ingress, wantRep.egress)?.stream?.stream_served === true ? wantBest : null]])
      if (want && !fromMatrix(rec))
        errors.push(`R4: ${row}.${name} is not published from the matrix, but the raw artifact measured the ${want} cell it should name`);
    if (g.best_cell && g.best_cell.source && g.best_cell.source.kind === "matrix") {
      covered("R4.selection");
      const want = wantBest;
      if (!want)
        errors.push(`R4: ${row}.best_cell is published (the ${bestDialect} cell) but re-deriving the selection from the raw artifact finds no eligible representative cell at all`);
      else if (bestDialect !== want)
        errors.push(`R4: ${row}.best_cell is published as ${bestDialect}, but re-deriving the ` +
          `selection from the raw artifact picks ${want} - the values under that name may all verify while the ` +
          `board still names the wrong cell as this gateway's representative`);
    }
    if (g.translation_cell && g.translation_cell.source && g.translation_cell.source.kind === "matrix") {
      covered("R4.selection");
      const want = wantXlate;
      const p = g.translation_cell.path || {};
      if (!want)
        errors.push(`R4: ${row}.translation_cell is published as ${p.ingress}->${p.egress} but re-deriving the selection from the raw artifact finds no eligible translation cell at all`);
      else if (p.ingress !== want.ingress || p.egress !== want.egress)
        errors.push(`R4: ${row}.translation_cell is published as ${p.ingress}->${p.egress}, but re-deriving the ` +
          `selection from the raw artifact picks ${want.ingress}->${want.egress} - correct numbers under the wrong path`);
    }
    if (g.streaming && g.streaming.source && g.streaming.source.kind === "matrix") {
      covered("R4.selection");
      const sd = g.streaming.path && g.streaming.path.dialect;
      if (bestDialect && sd !== bestDialect)
        errors.push(`R4: ${row}.streaming is published on ${sd} but best_cell is ${bestDialect} ` +
          `- the two headline lanes name different cells, and streaming is projected from the representative cell`);
    }
  };
  // ---- R3: the build, the dates and the file a row names are those of the run behind it.
  const iso = (at) => (Number.isFinite(Date.parse(at)) ? new Date(at).toISOString() : at ?? null);
  const same = (rule, row, what, shown, want, source) => {
    if (JSON.stringify(shown ?? null) !== JSON.stringify(want ?? null))
      errors.push(`${rule}: ${row}.${what} reads ${JSON.stringify(shown ?? null)} but ${source} says ${JSON.stringify(want ?? null)}`);
  };
  const verifyStamps = (g, { matrix: m, origin, file }, row) => {
    same("R3", row, "matrix.build", g.matrix?.build, m.build, file);
    same("R3", row, "measured_at", iso(g.measured_at), iso(m.measured_at), file);
    same("R3", row, "rig.engine.commit", g.rig?.engine?.commit, m.rig?.engine?.commit, file);
    if (origin === "snapshot") same("R3", row, "snapshot_file", g.snapshot_file, file, "the run selected on disk");
    for (const name of ["best_cell", "translation_cell", "streaming"]) {
      const { source, path = {} } = g[name] || {};
      if (source?.kind !== "matrix") continue;
      // A layered cell is stamped with the re-run that measured it.
      const run = rawCellAt(m, path.ingress ?? path.dialect, path.egress ?? path.dialect)?.__run ?? m;
      same("R3", row, `${name}.source.build`, source.build, run.build, file);
      same("R3", row, `${name}.source.measured_at`, iso(source.measured_at), iso(run.measured_at), file);
    }
  };
  // ---- THE ARCHIVED ROWS (gateways/archived.json), each against the one run it names.
  const verifyArchived = () => {
    const spec = readJsonOrNull(join(ROOT, "gateways", "archived.json"))?.gateways || [];
    const reviews = readJsonOrNull(join(ROOT, "results/run-reviews.json")) || {};
    const withdrawnRuns = readJsonOrNull(join(ROOT, "results/withdrawn-runs.json"))?.runs || {};
    for (const r of data.archived_gateways || [])
      if (!spec.some((e) => e.key === r.key)) errors.push(`R1: archived_gateways.${r.key} is published but gateways/archived.json does not list it`);
    for (const { snapshot_file: file, ...entry } of spec) {
      covered("R1.archived");
      const row = `archived_gateways.${entry.key}`, shown = (data.archived_gateways || []).find((r) => r.key === entry.key);
      if (!shown) { errors.push(`R1: ${row} is listed in gateways/archived.json but has no row`); continue; }
      for (const [k, v] of Object.entries(entry)) same("R1", row, k, shown[k], v, "gateways/archived.json");
      const bytes = readFileSync(join(SNAP_DIR, file)), sha256 = createHash("sha256").update(bytes).digest("hex");
      const withdrawn = withdrawnRuns[sha256];
      same("R1", row, "withdrawn", shown.withdrawn, withdrawn && { reason: withdrawn.reason }, "results/withdrawn-runs.json");
      if (withdrawn) {
        for (const [k, v] of Object.entries(shown))
          if (v && k !== "withdrawn" && !(k in entry)) errors.push(`R1: ${row}.${k} is published, but the run it comes from is withdrawn`);
        continue;
      }
      const raw = reviewedOracleSnapshot(JSON.parse(bytes), reviews[sha256]), commit = raw.rig?.engine?.commit ?? null;
      const cells = Object.values(upstreamsOf(raw.matrix)).flatMap((up) => Object.values(up?.cells || {}));
      const served = cells.filter((c) => c?.served === true && c.perf?.egress_reverified !== false).length;
      for (const [k, v] of Object.entries({ snapshot_file: file, sha256, run_id: `run-${entry.key}-${sha256}`, measured_at: raw.measured_at, build: raw.build,
        hardware: raw.hardware, arch: raw.arch, engine_commit: commit, engine_short: commit && commit.slice(0, 7), served_pairs: served })) same("R1", row, k, shown[k], v, file);
      const cell = rawCellAt(raw.matrix, "openai", "openai"), record = shown.openai_to_openai || {}, at = "openai_to_openai";
      for (const [prefix, k] of [["perf", "added_latency_p50_us"], ["perf", "added_latency_p99_us"], ["memory", "steady_state_rss_mib"], ["memory", "idle_rss_mib"]]) {
        if (cell?.[prefix]) cmp(row, `${at}.${k}`, shownOf(record[k]), expectOf(cell[prefix], cell.absences, prefix, k));
        else if (record[k]?.value !== null || !record[k].reason) errors.push(`R1: ${row}.${at}.${k}: the raw artifact has no ${prefix} block to read it from, so it must be an absence with a reason, not ${JSON.stringify(record[k] ?? null)}`);
      }
      cmpFrontier(row, at, record, cell?.perf || {}, cell?.absences);
    }
  };
  // ---- THE RANK BASELINE (results/rank-baseline.json), each row against the runs its field names.
  const verifyRankBaseline = () => {
    const spec = readJsonOrNull(join(ROOT, "results", "rank-baseline.json")), shown = data.rank_baseline;
    if (!spec) { if (shown) errors.push("R1: rank_baseline is published but results/rank-baseline.json names no field"); return; }
    covered("R1.baseline");
    const field = JSON.parse(gunzipSync(readFileSync(join(ROOT, "results", "baselines", spec.baseline, "collection.json.gz"))));
    const named = new Set(field.measurements.map((r) => String(r.run_id).slice(-64)));
    const keys = new Set(readdirSync(SNAP_DIR).map((f) => /^result_([a-z0-9-]+)_/.exec(f)?.[1]).filter(Boolean));
    const dates = [];
    for (const key of new Set([...keys, ...Object.keys(shown?.gateways || {})])) {
      const row = `rank_baseline.${key}`, g = shown?.gateways?.[key], found = resolvedSnapshotOnDisk(key, SNAP_DIR, named);
      if (!found && !g) continue;
      if (!found || !g) { errors.push(found ? `R1: ${row} has no row, but the field it belongs to measured it (${found.file})` : `R1: ${row} is published, but its field names no such run`); continue; }
      dates.push(iso(found.snap.matrix.measured_at));
      verifyRow(g, found.snap.matrix, row);
      verifyStamps(g, { matrix: found.snap.matrix, origin: "snapshot", file: found.file }, row);
    }
    if (!shown) return;
    dates.sort();
    for (const [k, v] of Object.entries({ label: spec.label, field: spec.baseline, note: spec.note })) same("R1", "rank_baseline", k, shown[k], v, "results/rank-baseline.json");
    for (const [k, v] of [["earliest", dates[0]], ["latest", dates.at(-1)]]) same("R1", "rank_baseline", `measured_range.${k}`, iso(shown.measured_range?.[k]), v, "its field");
  };

  // ---- C4: single path + no legacy leak --------------------------------------
  // ---- C9: a row suppressed for engine mismatch must be suppressed COMPLETELY -------------------
  //
  // OTB_SINGLE_ENGINE keeps the board single-instrument by blanking rows an older harness measured,
  // rather than mixing them in or overriding C8. That is honest only if "blank" means blank: a row
  // that kept ONE stale measurement while the rest went n/a would put another instrument's number on
  // the board with nothing marking it, which is worse than the mix C8 refuses, because the mix at
  // least declares itself.
  //
  // So suppression is VERIFIED here, not trusted, and the list is the bundle's own published claim -
  // an exemption a bundle can grant itself is not a check. A key on that list must carry no
  // measurement of any kind, and must say what it is waiting for.
  const suppressedKeys = new Set(
    Array.isArray(data.suppressed_for_engine) ? data.suppressed_for_engine : []);
  for (const g of data.gateways || []) {
    if (suppressedKeys.has(g.key)) {
      covered("C9.suppressed");
      const leaked = ["matrix", "best_cell", "translation_cell", "streaming", "memory",
                      "snapshot_file", "rig", "measured_at", "lane_measured_at"]
        .filter((k) => g[k] != null);
      if (leaked.length)
        errors.push(`C9: ${g.key} is listed in suppressed_for_engine (n/a pending re-measurement) but still publishes ${leaked.join(", ")} - a partly-suppressed row puts another engine's number on the board with nothing marking it`);
      if (!g.awaiting_engine)
        errors.push(`C9: ${g.key} is suppressed but carries no awaiting_engine - a blank row must say whether it is blank because nothing was measured or because the board moved to a harness it has not been re-measured on`);
      if (g.engine && g.engine.current === true)
        errors.push(`C9: ${g.key} is suppressed as not-current but its own engine stamp claims current - suppression and the stamp disagree about the same fact`);
      // Nothing below applies: the row publishes no numbers, so there is nothing to oracle, no
      // provenance to agree about, and no envelope to seal.
      continue;
    }
    // No raw legacy suite object may survive in the emitted bundle (they are the stale reservoir).
    for (const suite of ["perf", "stream", "streamcpu", "xlate"]) {
      if (g[suite] != null) { errors.push(`C4: ${g.key}.${suite} - a raw legacy suite object leaked into the bundle`); covered("C4.leak"); }
    }
    // Memory is NOT in this list: it projects no per-gateway record any more (it is measured per cell and
    // read per cell), so it has no top-level source stamp to check. Its per-cell windows are stamped at
    // render time by app.js stampChosen, and C3's caption vocabulary covers those keys.
    for (const [name, cell] of [["best_cell", g.best_cell], ["translation_cell", g.translation_cell], ["streaming", g.streaming]]) {
      if (!cell) continue;
      covered("C4.cell");
      const src = cell.source;
      if (!src || !SOURCE_KINDS.has(src.kind))
        errors.push(`C4: ${g.key}.${name}.source.kind=${JSON.stringify(src && src.kind)} is not a known origin (${[...SOURCE_KINDS].join("|")})`);
      // C3 (data side): the caption stamp must be renderable through the ONE caption table.
      if (!src || !app.SWEEP_CAPTION[src.sweep])
        errors.push(`C3: ${g.key}.${name}.source.sweep=${JSON.stringify(src && src.sweep)} has no SWEEP_CAPTION renderer`);
      else covered("C3.stamp");
    }

    const resolved = rawMatrixFor(g.key, { root, snapDir: suiteSnapDir, suiteId });
    if (resolved) resolvedRuns.set(g.key, resolved.runs);
    const m = resolved ? resolved.matrix : null;
    if (!syntheticFixture && g.tier1a_features && typeof g.tier1a_features === "object") {
      covered("C10.pin");
      const def = readJsonOrNull(join(root, "gateways", g.key, "definition.json"));
      if (!def) {
        errors.push(`C10: ${g.key} publishes tier1a_features for suite ${suiteId} without a canonical gateways/${g.key}/definition.json`);
      }
      for (const [fid, entry] of Object.entries(g.tier1a_features)) {
        if (!entry || entry.tier !== "1a" || entry.suite !== suiteId) {
          errors.push(`C10: ${g.key}.tier1a_features.${fid} must carry {tier:"1a", suite:${JSON.stringify(suiteId)}}`);
        }
      }
    }
    // ---- C6: every raw frontier must read as a curve ------------------------------------------------
    // Bounds ascend, a looser bound never reads less than a tighter one, and `lower_bound` is set exactly
    // when nothing above the winning rung was probed or the rig interrupted the sweep. All readings come off
    // ONE sweep, so there is no noise margin to allow for: a violation is an error and blocks the publish.
    const c6 = c6Inversions(g.key, m);
    if (c6.cellsChecked > 0) covered("C6.cell");
    errors.push(...c6.violations);
    warnings.push(...(c6.warnings || []));
    const c7 = c7HwmBelowPeak(g.key, m);
    if (c7.checked > 0) covered("C7.hwm");
    warnings.push(...c7.warnings);
    // ---- R1 independent oracle -------------------------------------------------------------------
    // Coverage is claimed ONLY when a comparison ACTUALLY HAPPENED (oracleCompared increments in cmp()
    // below), never merely from reaching this branch. The oracle independently re-derives EVERY sealed
    // matrix cell (all perf + stream metrics), the translation cell, the streaming record and the memory
    // block, resolved from the artifact the bundle ACTUALLY projected from (snapshot or per-suite file),
    // re-derived here independently rather than trusting the bundle's own claim.
    // A gateway that publishes matrix-sourced numbers MUST be oracle-checkable: with no raw artifact on
    // disk at all, the oracle layer would silently become "not required" and an unverifiable publish
    // would pass. A row publishing ONLY per-cell memory off its matrix is just as matrix-sourced as one
    // publishing a best_cell, and must be just as oracle-checkable.
    const matrixSourced = [g.best_cell, g.translation_cell, g.streaming]
      .some((r) => r && r.source && r.source.kind === "matrix") || hasCellMemory(g.matrix);
    if (matrixSourced) matrixPublishers.add(g.key);
    if (matrixSourced && !m && !syntheticFixture)
      errors.push(`R2: ${g.key} publishes matrix-sourced numbers but no raw matrix artifact (snapshot or results/matrix/${g.key}.json) is on disk - the independent oracle cannot verify a single one of them (an unverifiable publish is a failure, not an exemption)`);
    // ---- R3: the oracle must be reading the SAME run the bundle published --------------------------
    // The oracle is only meaningful if its independently-resolved artifact is the one gen-data projected
    // from. Compare the two measured_at stamps: a mismatch means the selection rules diverged (e.g. an
    // older snapshot shadowing a newer run), which would otherwise make the oracle verify the wrong file
    // and report green. Also asserts the bundle's own "from snapshot" claim matches what is on disk.
    if (m && !syntheticFixture) {
      const shownAt = g.matrix && g.matrix.measured_at ? Date.parse(g.matrix.measured_at) : NaN;
      const rawAt = m.measured_at ? Date.parse(m.measured_at) : NaN;
      covered("R3.selection");
      // An undatable stamp on EITHER side means the selection cannot be confirmed; it is not a pass.
      if (!Number.isFinite(shownAt) || !Number.isFinite(rawAt))
        errors.push(`R3: ${g.key}: cannot confirm the bundle renders the run on disk - measured_at is unparseable or missing (bundle ${JSON.stringify(g.matrix && g.matrix.measured_at)}, artifact ${resolved.file} ${JSON.stringify(m.measured_at)})`);
      else if (shownAt !== rawAt)
        errors.push(`R3: ${g.key}: the bundle published matrix measured_at=${g.matrix.measured_at} but the newest raw artifact on disk (${resolved.origin}: ${resolved.file}) is measured_at=${m.measured_at} - the board is rendering from a stale/mis-selected run`);
      const claimsSnapshot = g.matrix_from_snapshot === true;
      if (claimsSnapshot !== (resolved.origin === "snapshot"))
        errors.push(`R3: ${g.key}: the bundle claims matrix_from_snapshot=${claimsSnapshot} but the independently-resolved newest artifact is a ${resolved.origin} (${resolved.file}) - provenance disagreement`);
    }
    if (m) {
      verifyRow(g, m, g.key);
      if (!syntheticFixture) verifyStamps(g, resolved, g.key);
      if (oracleCompared > 0) covered("R1.oracle");
    }
  }
  // A row the projection lost is not in the bundle to be found there, so the manifests are asked.
  if (!syntheticFixture) {
    for (const key of declaredGatewayKeys(root, suiteId)) {
      const lost = (data.gateways || []).some((g) => g.key === key) ? null : rawMatrixFor(key, { root, snapDir: suiteSnapDir, suiteId });
      if (lost) errors.push(`R3: ${key} has a run on disk (${lost.file}) but no row on the board`);
    }
    if (isLlm) {
      verifyArchived();
      verifyRankBaseline();
    }
  }

  // ---- C3 lint: per-datum provenance captions ROUTE through the one renderer -------------------------
  // The bug class is a caption that hard-codes a source token for a datum it does not describe (memory
  // mislabelled "6x6"). Since every per-datum provenance label now renders through caption(cell) /
  // _sweep_label(source) keyed by source.sweep, the lint's job is to (a) forbid the internal sweep-KEY
  // tokens (6x6-diagonal, …) from appearing as a user-facing string literal outside SWEEP_CAPTION/seal
  // (a key leaking into prose is the drift), and (b) assert the LANES pathNotes route through caption().
  const appSrc = readSrc("app.js");
  // (a) the SWEEP-KEY tokens must not appear as a bare string literal in a caption renderer. They live
  // ONLY in SWEEP_CAPTION (app.js) and seal.mjs (data). charts.py was the second renderer and is gone.
  for (const [src, name, region] of [
    [appSrc, "app.js", { enter: /const SWEEP_CAPTION\s*=/, exit: /^\};\s*$/m }],
  ]) {
    const r = lintSweepKeys(src, name, region);
    errors.push(...r.errors);
    if (r.scanned) covered("C3.lint");   // the SCANNER ran and found its region - not the exemption path
  }
  // (b) the LANES pathNotes + COL_TESTED provenance + charts annot must route through the vocabulary.
  if (!/pathNote:\s*\(j\)\s*=>\s*j && j\.source \? caption\(j\)/.test(appSrc.replace(/\s+/g, " ")))
    errors.push(`C3: app.js LANES pathNotes must route provenance through caption(j) (found a pathNote not using caption())`);
  else covered("C3.route");

  // ---- C5 lint: every sealed-metric read routes through metric()/mval() ----
  // Taint-based and whole-file, applied to both app.js and charts.py.
  // ONE RENDERER, so one file to lint. charts.py was the second and is deleted.
  for (const [src, name, lang] of [[appSrc, "app.js", "js"]]) {
    const r = lintAccessorRouting(src, name, lang);
    errors.push(...r.errors);
    if (r.scanned) covered("C5.lint");
  }
  if (/\bmetric\(|\bmval\(/.test(appSrc)) covered("C5.route");

  // A gateway with an unverifiable cell or block is not an oracled gateway (see `unverified`).
  for (const k of unverified) oracledKeys.delete(k);

  // ---- R2 coverage: every declared invariant branch must be exercised --------
  const CHECK_BRANCHES = [
    "C1.field", "C1.certified", "C1.mock_bound", "C2.suppressed",
    "C3.stamp", "C3.lint", "C3.route", "C4.cell", "C4.leak", "C6.cell", "R1.oracle",
    "R3.selection", "R4.selection", "C7.hwm", "C5.route", "C5.lint", "C8.engine", "C1.timings", "C1.absences",
    // Driven by the files on disk, not by the bundle, so a bundle cannot leave them out.
    "R1.dollars", "R1.archived", "R1.baseline",
    // Not REQUIRED: a board where every row is on the current engine suppresses nothing, and that is
    // the normal, healthy state. Declared so the branch is guarded when it does fire.
    "C9.suppressed",
    // C10: pin-drift and Tier 1A feature derivation check (fires on suites/gateways emitting tier1a_features).
    "C10.pin",
  ];
  // WIRING FIRST, COVERAGE SECOND. Whether each declared branch still HAS a call site is a question
  // about this file, answerable without a single gateway, and it is never downgraded by how full the
  // board is - see lintCoverageWiring. This is what makes "switch a check off" a failing state on a
  // 5-of-14 board, where the coverage gate below can only warn.
  errors.push(...lintCoverageWiring(readSrc("check-consistency.mjs"), CHECK_BRANCHES).errors);
  // C8.engine was tagged by the branch below but never DECLARED here, so R2's own
  // "every covered branch is a declared branch" assertion (test.mjs) hard-failed on any bundle whose
  // gateways carry engine stamps - i.e. on every post-stamp real board, while passing on the synthetic
  // fixtures that skip C8 entirely. Declaring it is not a relaxation: the branch already runs and its
  // errors already fire. It stays OUT of REQUIRED because eng.checked is 0 on a legitimately
  // all-unstamped (pre-stamp) board, and C8 already errors on the dishonest case - a MIX of stamped
  // and unstamped rows - so requiring coverage here would fail the one board C8 deliberately permits.
  // R4.selection is declared but not REQUIRED for the same reason: a gateway can be a matrix publisher
  // on its per-cell memory alone (no best_cell, no translation_cell, no streaming), and that row has no
  // projected selection to re-derive. It is required of nothing and fires on everything that has one.
  // C1.mock_bound / C2.suppressed / C4.leak are ERROR-only branches: they fire only on a violation, so
  // they are NOT required to be covered by a healthy bundle (their absence is the GOOD state). REQUIRED =
  // the branches a healthy bundle with projected cells MUST exercise. C3.lint and C5.lint are tagged when
  // the SCANNER ran, not when it found a violation or took an exemption, so an inert (never-scanning)
  // lint is itself a coverage failure.
  // REQUIRED_ALWAYS = the branches required of ANY bundle, including a pure-fallback or synthetic one.
  // It is not the whole requirement: a bundle that publishes matrix numbers owes four more (see
  // REQUIRED below). The two used to be a constant and an unexported local respectively, and only the
  // constant was returned - so test.mjs, which iterates the returned REQUIRED directly, asserted
  // coverage of nine branches and knew nothing about C6.cell, C7.hwm, R1.oracle or R3.selection. The
  // oracle's own coverage token was outside the set the test walked, which is why deleting the line
  // that tags it failed nothing. The returned REQUIRED is now what this bundle is ACTUALLY required to
  // cover, and the unconditional floor is returned beside it under its own name.
  // C3.parity is gone: it compared charts.py's caption vocabulary to app.js's, and there is only
  // one renderer now, so there is no second vocabulary that could drift from it.
  const REQUIRED_ALWAYS = ["C1.field", "C1.certified", "C3.stamp", "C3.route",
    "C3.lint", "C5.lint", "C4.cell", "C5.route"];
  // The oracle branches are required whenever the bundle publishes ANY matrix-sourced number; a gateway
  // that publishes matrix numbers with no on-disk matrix is already an error above (its numbers are
  // unverifiable). A bundle with NO matrix-sourced cells at all (a pure-fallback or synthetic fixture)
  // legitimately has nothing to oracle, and only that exempts these branches.
  const publishesMatrix = matrixPublishers.size > 0;
  // PER-GATEWAY oracle reconciliation: every gateway that publishes a matrix-sourced number must have
  // been independently oracled, by name, not merely "at least one comparison happened anywhere".
  if (publishesMatrix && !syntheticFixture) {
    const unoracled = [...matrixPublishers].filter((k) => !oracledKeys.has(k)).sort();
    if (unoracled.length)
      errors.push(`R2: coverage - ${unoracled.length} gateway(s) publish matrix-sourced numbers that the independent oracle never verified: ${unoracled.join(", ")} ` +
        `(a per-gateway bypass is exactly the inert-check failure R2 exists to catch)`);
  }
  // C8: one engine per board. Same guard as the oracle - a hand-built fixture has no snapshots on
  // disk to stamp, so there is nothing to agree about.
  if (publishesMatrix && !syntheticFixture) {
    const eng = engineAgreement([...matrixPublishers].sort(), (k) => resolvedRuns.get(k) ?? null);
    if (eng.checked > 0) covered("C8.engine");
    errors.push(...eng.errors);
  }
  const REQUIRED = publishesMatrix && !syntheticFixture
    ? [...REQUIRED_ALWAYS, "C6.cell", "C7.hwm", "R1.oracle", "R3.selection"] : REQUIRED_ALWAYS;
  const missing = REQUIRED.filter((b) => !cover.has(b));
  if (missing.length) {
    // A BRANCH WITH NO INPUT IS NOT AN INERT CHECK.
    //
    // This gate exists because a check that stops firing is worse than no check: it converts "nobody
    // looked" into "it passed". That reasoning holds for a COMPLETE board, where every branch has
    // something to bite on and silence really does mean the check went dead.
    //
    // It does not hold mid-run. A 14-gateway field is measured over hours, one box per gateway, and
    // the board publishes each result as it lands - so between the first gateway and the last it is
    // legitimately partial, and branches like C3.stamp and C4.cell simply have no cell of the right
    // shape yet. Treating that as an inert check made the FIRST gateway of a run unpublishable and
    // kept the whole site frozen behind the slowest box, which is the opposite of publishing as
    // results arrive. The check has not gone quiet; it has nothing to say yet.
    //
    // So the gate keeps its teeth exactly where they mean something - a board carrying every gateway
    // the repo declares - and reports the same gap as a warning while the board is still filling.
    //
    // A BUNDLE WITH NO ROWS AT ALL IS NOT A BOARD THAT IS STILL FILLING - IT IS A BROKEN PROJECTION.
    //
    // "Partial" was `publishers < declared`, which is also true of a bundle carrying NO GATEWAYS
    // WHATSOEVER - so the one input on which every single required branch is unexercised took the
    // gentle arm and produced no error at all. That is precisely the failure path R2 exists for, and it
    // was the one input that could not reach it. The suite's own test of it
    // (`checkConsistency({gateways: []})` must error) had to be marked skipped to stay green, which is
    // how a skip came to conceal a failing assertion.
    //
    // The mid-run argument is about a board that HAS ROWS: fourteen gateways are on it, some have
    // published and the rest are still on their boxes, and the branches their cells would exercise have
    // no input yet. A bundle with zero rows is not that. The repo declares gateways, so a projection
    // that emitted none of them lost every row it was given - nothing about board timing explains that,
    // and there is nothing to publish either way, so the gate keeps its teeth.
    //
    // NOTE the deliberately different quantity on each side: rows ON THE BOARD decides whether this is
    // a board at all, and matrix PUBLISHERS decides whether it has finished filling. A fresh checkout
    // (fourteen rows, none benchmarked yet - gen-data emits exactly that, see its "empty is not
    // undatable" note) is a real board at the start of its life and warns; it does not block a deploy.
    // And "a check was switched off" no longer depends on any of this: that is caught statically and
    // unconditionally by lintCoverageWiring, which is the whole point of separating the two facts.
    const declared = declaredGatewayCount(root, suiteId);
    const rowsOnBoard = (data.gateways || []).length;
    const partial = declared > 0 && rowsOnBoard > 0 && matrixPublishers.size < declared;
    const msg = `R2: coverage - required invariant branch(es) never exercised by this bundle: ${missing.join(", ")}`;
    if (partial) {
      warnings.push(`${msg} - the board carries ${matrixPublishers.size} of ${declared} declared gateways, ` +
        `so these branches have no input yet rather than having gone inert; they are required again once the board is complete`);
    } else {
      errors.push(`${msg} (an inert check is itself a failure)`);
    }
  }

  return { errors, warnings, cover, CHECK_BRANCHES, REQUIRED, REQUIRED_ALWAYS };
}

/* CLI: node site/check-consistency.mjs [--suite <id>] [--root <dir>] [data.json] */
// Real paths on both sides: through a symlink the two differ, and the check would exit 0 having checked nothing.
if (existsSync(process.argv[1] ?? "") && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))) {
  const argv = process.argv.slice(2);
  let suite = null, root = ROOT;
  const positional = [];
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === "--suite" && argv[i + 1]) suite = argv[++i];
    else if (argv[i].startsWith("--suite=")) suite = argv[i].slice("--suite=".length);
    else if (argv[i] === "--root" && argv[i + 1]) root = argv[++i];
    else if (argv[i].startsWith("--root=")) root = argv[i].slice("--root=".length);
    else positional.push(argv[i]);
  }
  const bundle = positional[0] || join(HERE, suite && suite !== "llm" ? join("data", `${suite}.json`) : "data.json");
  const data = JSON.parse(readFileSync(bundle, "utf8"));
  const app = createRequire(import.meta.url)(join(HERE, "app.js"));
  const { errors, warnings } = checkConsistency(data, app, { suite: suite || data.suite || "llm", root });
  for (const w of warnings) console.warn(`check-consistency: WARNING: ${w}`);
  if (errors.length) {
    for (const e of errors) console.error(`check-consistency: FAIL: ${e}`);
    console.error(`check-consistency: ${errors.length} structural-invariant violation(s); the build must not ship.`);
    process.exit(1);
  }
  console.log(`check-consistency: ${data.gateways.length} gateways (${suite || data.suite || "llm"}) - invariants C1-C10 and oracle checks R1-R4 hold (${warnings.length} warning(s))`);
}
