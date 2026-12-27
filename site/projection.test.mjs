// SPDX-License-Identifier: Apache-2.0
// The projection pipeline (gen-data -> check-consistency -> build) driven end to end against throwaway repositories.
import test from "node:test";
import assert from "node:assert/strict";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { createHash } from "node:crypto";
import { createRequire } from "node:module";
import { gzipSync } from "node:zlib";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { displayedValue, sealRungs, sealMetric } from "./seal.mjs";
import { METRIC_STATES } from "./states.mjs";
import { layerScopedMatrix } from "./snapshots.mjs";
import { projectMeasurements } from "./public-data.mjs";
import { c6Inversions, resolvedSnapshotOnDisk } from "./check-consistency.mjs";
import { build } from "./build.mjs";

const SITE = dirname(fileURLToPath(import.meta.url)), REPO = join(SITE, "..");
const sha256 = bytes => createHash("sha256").update(bytes).digest("hex");
const daysAgo = d => new Date(Date.now() - d * 86400000).toISOString();
const ENGINE_A = "a".repeat(40), ENGINE_B = "b".repeat(40), ENGINE_OLD = "c".repeat(40);

const window = (conc, rps) => ({ conc, rps, p99_us: 900, ok: 1000, fail: 0 });
const perf = (p99 = 200) => ({
  added_latency_p50_us: 100, added_latency_p99_us: p99,
  frontier: [
    { p99_bound_us: 10000, rps: 9000, concurrency: 32, p99_us: 8000, first_disqualified_conc: 64, lower_bound: false },
    { p99_bound_us: null, rps: 12000, concurrency: 64, p99_us: 40000, first_disqualified_conc: null, lower_bound: true },
  ],
  sweep_max_proxy: [window(32, 9000), window(64, 12000)],
});
const memory = () => ({ served: true, idle_rss_mib: 10, peak_rss_mib: 20, peak_rss_hwm_mib: 21 });
const served = (over = {}) => ({ served: true, perf: perf(), memory: memory(), absences: {}, ...over });
const grid = cells => ({ upstreams: Object.fromEntries(Object.entries(cells).map(([egress, row]) => [egress, { configurable: true, served: true, cells: row }])) });
function snapshot(gateway, { at = daysAgo(1), engine = ENGINE_A, cells = { openai: { openai: served(), anthropic: served() }, anthropic: { openai: served(), anthropic: served() } }, ...over } = {}) {
  const rig = { engine: { commit: engine, dirty: false } };
  return { gateway, build: `${gateway}:1`, measured_at: at, arch: "arm64", hardware: "m7g.4xlarge", rig,
    matrix: { gateway, served: true, measured_at: at, build: `${gateway}:1`, rig, ...grid(cells) }, ...over };
}
// The site scripts find their data files beside themselves, so a fixture repository gets its own copy of them.
function repo(t, { snapshots = [], active = null, baseline = null, instruments = null, withdrawn = null } = {}) {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "site-projection-")));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "site"));
  for (const f of readdirSync(SITE)) if (/\.(mjs|js|json|jsonc|html|css|svg|png)$/.test(f) && f !== "data.json") cpSync(join(SITE, f), join(root, "site", f));
  if (existsSync(join(SITE, "node_modules"))) symlinkSync(join(SITE, "node_modules"), join(root, "site", "node_modules"));
  cpSync(join(REPO, "DATA-LICENSE.md"), join(root, "DATA-LICENSE.md"));
  mkdirSync(join(root, "results", "snapshots"), { recursive: true });
  const shas = {};
  for (const snap of snapshots) {
    mkdirSync(join(root, "gateways", snap.gateway), { recursive: true });
    writeFileSync(join(root, "gateways", snap.gateway, "definition.json"), JSON.stringify({ name: snap.gateway, display: snap.gateway, lang: "Rust", class: "Gateway", version: "1" }));
    const bytes = JSON.stringify(snap), file = `result_${snap.gateway}_${snap.measured_at.replace(/[:.]/g, "-")}.json`;
    writeFileSync(join(root, "results", "snapshots", file), bytes);
    shas[snap.gateway] = sha256(bytes);
  }
  if (active) writeFileSync(join(root, "results", "active-field.json"), JSON.stringify({ id: "field", gateways: [], started_at: daysAgo(2), ...active }));
  if (instruments) writeFileSync(join(root, "site", "instrument-equivalence.json"), JSON.stringify({ instruments }));
  if (baseline) writeBaseline(root, { measurements: baseline(shas).map(sha => ({ run_id: `run-x-${sha}` })) });
  if (withdrawn) withdraw(root, withdrawn(shas));
  return root;
}
function writeBaseline(root, collection) {
  mkdirSync(join(root, "results", "baselines", "old-field"), { recursive: true });
  writeFileSync(join(root, "results", "baselines", "old-field", "collection.json.gz"), gzipSync(JSON.stringify(collection)));
  writeFileSync(join(root, "results", "rank-baseline.json"), JSON.stringify({ label: "Old field", baseline: "old-field" }));
}
function withdraw(root, shas) {
  writeFileSync(join(root, "results", "withdrawn-runs.json"), JSON.stringify({ runs: Object.fromEntries(shas.map(sha => [sha, { gateway: "x", reason: "Withdrawn" }])) }));
}
function genData(root, env = {}) {
  const out = mkdtempSync(join(root, "out-"));
  const run = spawnSync(process.execPath, [join(root, "site", "gen-data.mjs"), root, out], { encoding: "utf8", timeout: 60000, env: { ...process.env, ...env } });
  return { status: run.status, stderr: run.stderr, file: join(out, "data.json"), data: run.status === 0 ? JSON.parse(readFileSync(join(out, "data.json"), "utf8")) : null };
}

test("the rank baseline still builds once its field is older than the board's age limit", t => {
  const root = repo(t, { snapshots: [snapshot("old", { at: daysAgo(400), engine: ENGINE_OLD }), snapshot("fresh")], active: { engine_commit: ENGINE_A }, baseline: shas => [shas.old] });
  const { status, stderr, data } = genData(root);
  assert.equal(status, 0, stderr);
  assert.deepEqual(Object.keys(data.rank_baseline.gateways), ["old"]);
});
test("a stale board itself is still refused", t => {
  const { status, stderr } = genData(repo(t, { snapshots: [snapshot("old", { at: daysAgo(400) })] }));
  assert.notEqual(status, 0); assert.match(stderr, /stale board/);
});
test("a rank baseline that names no run, or a run that is not on disk, is refused", t => {
  const snapshots = [snapshot("old", { at: daysAgo(30), engine: ENGINE_OLD }), snapshot("fresh")], active = { engine_commit: ENGINE_A };
  // Set directly: with a baseline file present, treating "" as "not baseline mode" nests builds without end.
  const empty = genData(repo(t, { snapshots }), { OTB_BASELINE_RUNS: "" });
  assert.notEqual(empty.status, 0); assert.match(empty.stderr, /names no run/);
  const missing = genData(repo(t, { snapshots, active, baseline: shas => [shas.old, "f".repeat(64)] }));
  assert.notEqual(missing.status, 0); assert.match(missing.stderr, new RegExp("f".repeat(64)));
});
test("a withdrawn run leaves the rank baseline and every retained field, and is not a missing one", t => {
  const snapshots = [snapshot("one", { at: daysAgo(3) }), snapshot("two", { at: daysAgo(3) })];
  const root = repo(t, { snapshots, baseline: shas => [shas.one, shas.two], withdrawn: shas => [shas.two] });
  const rows = () => { const { status, stderr, data } = genData(root); assert.equal(status, 0, stderr); return data.rank_baseline && Object.keys(data.rank_baseline.gateways); };
  assert.deepEqual(rows(), ["one"]);
  const [file] = readdirSync(join(root, "results", "snapshots")).filter(f => f.startsWith("result_two_"));
  const sha = sha256(readFileSync(join(root, "results", "snapshots", file)));

  // The retained field: published complete first, then rebuilt from the same collection after the withdrawal.
  withdraw(root, []);
  rmSync(join(root, "results", "baselines"), { recursive: true }); rmSync(join(root, "results", "rank-baseline.json"));
  const out = join(root, "dist"), first = build({ root, out, history: false }).publication;
  assert.ok(first.measurements.some(m => m.run_id.endsWith(sha)));
  writeBaseline(root, first); withdraw(root, [sha]);
  build({ root, out, history: false });
  const naming = readdirSync(out, { recursive: true, withFileTypes: true }).filter(e => e.isFile() && readFileSync(join(e.parentPath, e.name)).includes(sha)).map(e => e.name);
  assert.deepEqual(naming.filter(f => f !== "withdrawn-runs.json"), []);
  const fields = JSON.parse(readFileSync(join(out, "_publication/history/fields.json"), "utf8")), old = fields.find(f => f.name === "old-field");
  const kept = JSON.parse(readFileSync(join(out, `_publication/history/fields/${old.field_id}.json`), "utf8")).measurements;
  assert.deepEqual([...new Set(kept.map(m => m.gateway_id))], ["one"]);

  // Withdrawn and then deleted is still withdrawn; a baseline with nothing left is no baseline.
  rmSync(join(root, "results", "snapshots", file));
  assert.deepEqual(rows(), ["one"]);
  withdraw(root, first.measurements.map(m => m.run_id.slice(-64)));
  writeFileSync(join(root, "results", "snapshots", "result_one_newer.json"), JSON.stringify(snapshot("one")));
  assert.equal(rows(), undefined);
  build({ root, out, history: false });
  assert.ok(!JSON.parse(readFileSync(join(out, "_publication/history/fields.json"), "utf8")).some(f => f.name === "old-field"));
});
test("runs on commits attested as one instrument share the active field", t => {
  const definitions = { "perf.frontier": "best clean rate under the bound" };
  const root = repo(t, { snapshots: [snapshot("one", { engine: ENGINE_A, definitions }), snapshot("two", { engine: ENGINE_B, definitions }), snapshot("other", { engine: ENGINE_OLD })],
    active: { engine_commit: ENGINE_A }, instruments: [{ id: "otb-same", commits: [ENGINE_A, ENGINE_B], evidence: { otb_release_sha256: { [ENGINE_A]: "1", [ENGINE_B]: "1" } } }] });
  const { status, stderr, data } = genData(root);
  assert.equal(status, 0, stderr);
  const row = Object.fromEntries(data.gateways.map(g => [g.key, g]));
  for (const key of ["one", "two"]) { assert.ok(row[key].best_cell, `${key} keeps its numbers`); assert.equal(row[key].engine.current, true, key); }
  assert.equal(row.other.best_cell ?? null, null);
  assert.equal(row.other.awaiting_engine, ENGINE_A.slice(0, 7));
  assert.equal(data.benchmark_version, ENGINE_A);
  assert.deepEqual(data.definitions, definitions);
});
test("an incomplete run cannot be the row it would be refused as a layer for", t => {
  for (const flag of [{ complete: false }, { salvaged: true }, { aborted: true }]) {
    const { status, stderr } = genData(repo(t, { snapshots: [snapshot("one", flag)] }));
    assert.notEqual(status, 0, JSON.stringify(flag)); assert.match(stderr, /INCOMPLETE\/SALVAGED/);
  }
});
test("dollar lanes exist on every cell the charts can select, and stay out of the measurement records", t => {
  const { status, stderr, data } = genData(repo(t, { snapshots: [snapshot("one")] }));
  assert.equal(status, 0, stderr);
  const [g] = data.gateways;
  for (const [egress, up] of Object.entries(g.matrix.upstreams)) for (const [ingress, cell] of Object.entries(up.cells)) {
    assert.deepEqual(cell.perf.rps_per_dollar, g.best_cell.rps_per_dollar, `${ingress}>${egress}`);
    assert.ok(cell.perf.cost_per_million_usd.value > 0, `${ingress}>${egress}`);
  }
  for (const m of projectMeasurements(g, new Map())) for (const lane of ["rps_per_dollar", "cost_per_million_usd"]) assert.ok(!(lane in m.metrics), lane);
});
test("a rung measured an even number of times publishes the engine's median", () => {
  const rung = rates => sealRungs(rates.map((r, i) => ({ ...window(8, r), p99_us: 100 * (i + 1) })))[0];
  assert.equal(rung([100, 200]).rps.value, 150);
  assert.equal(rung([400, 100, 200, 300]).rps.value, 250);
  assert.equal(rung([100, 200]).p99_us, 150);
  assert.equal(rung([300, 100, 200]).rps.value, 200);
});
test("a scoped re-run the harness failed does not replace a measured cell", () => {
  const base = grid({ openai: { openai: served(), anthropic: served(), gemini: { served: "untestable", reason: "harness_error" } } });
  const lost = { served: "untestable", reason: "harness_error", perf: null };
  const refused = { served: "failed", reason: "failed", perf: null };
  const out = layerScopedMatrix(base, grid({ openai: { openai: lost, anthropic: refused, gemini: lost } }), { build: "b", measured_at: daysAgo(0), __file: "scoped.json" });
  const { cells } = out.upstreams.openai;
  assert.equal(cells.openai.served, true); assert.equal(cells.openai.__run, undefined);
  assert.equal(cells.anthropic.served, "failed", "a gateway failure is a finding and does win");
  assert.equal(cells.gemini.__run.file, "scoped.json");
  assert.deepEqual(out.__layered.cells, ["anthropic>openai", "gemini>openai"]);
  assert.deepEqual(out.__layered.runs[0].kept_base, ["openai>openai"]);
});
test("a served cell the rig measured nothing on does not replace a measured one, and its run page says so", t => {
  const blank = reason => ({ served: true, perf: { added_latency_p99_us: null, frontier: [{ p99_bound_us: null, rps: null, lower_bound: false }], sweep_max_proxy: [] },
    absences: { "perf.added_latency_p99_us": { reason: "harness_error" }, "perf.frontier.unbounded.rps": { reason } } });
  const partly = { ...blank("rig_limited"), memory: memory() };
  const base = { openai: { openai: served(), anthropic: served(), gemini: served() }, anthropic: { openai: served(), anthropic: served(), gemini: served() } };
  // Only a cell whose every absence is the rig's is set aside: one number, or one other reason, is a finding.
  const scoped = { openai: { openai: blank("rig_limited"), anthropic: blank("not_measured"), gemini: partly } };
  const out = layerScopedMatrix(grid(base), grid(scoped), { build: "b", measured_at: daysAgo(0), __file: "scoped.json" });
  assert.deepEqual(out.__layered.runs[0].kept_base, ["openai>openai"]);
  assert.deepEqual(out.__layered.cells, ["anthropic>openai", "gemini>openai"]);

  const root = repo(t, { snapshots: [snapshot("one", { at: daysAgo(3), cells: base }), snapshot("one", { cells: { openai: { openai: blank("rig_limited"), anthropic: served() } }, scoped_rerun: true })] });
  const dist = join(root, "dist"), { archives } = build({ root, out: dist, history: false });
  const page = r => readFileSync(join(dist, "gateways", "runs", `${r.id}.html`), "utf8");
  assert.match(page(archives[0]), /could not measure[^<]*openai → openai/); assert.doesNotMatch(page(archives[0]), /openai → anthropic|anthropic → openai/);
  assert.doesNotMatch(page(archives[1]), /could not measure/);
});
test("the display rule shows an absence exactly as the page does", () => {
  const app = createRequire(import.meta.url)("./app.js");
  for (const reason of METRIC_STATES.filter(s => s !== "valid"))
    assert.equal(displayedValue(null, { absentReason: reason }), app.metric(sealMetric(null, { absent: { reason } })).v, reason);
});
test("the command line works through a symlinked path too, and never passes a bundle it did not check", async t => {
  const root = repo(t, { snapshots: [snapshot("one")] }), { file, data } = genData(root);
  data.gateways[0].best_cell.source = null;
  writeFileSync(file, JSON.stringify(data));
  const link = join(mkdtempSync(join(root, "link-")), "repo");
  symlinkSync(root, link);
  for (const base of [root, link]) {
    const run = spawnSync(process.execPath, [join(base, "site", "check-consistency.mjs"), file], { encoding: "utf8" });
    assert.equal(run.status, 1, base); assert.match(run.stderr, /check-consistency: FAIL/);
  }
  const out = join(root, "dist");
  const run = spawnSync(process.execPath, [join(link, "site", "build.mjs"), root, out, "--no-history"], { encoding: "utf8" });
  assert.equal(run.status, 0, run.stderr); assert.ok(existsSync(join(out, "data.json")), "the build ran");
  const server = spawn(process.execPath, [join(link, "site", "serve.mjs"), out], { env: { ...process.env, PORT: "0" } });
  t.after(() => server.kill());
  const [said] = await Promise.race([once(server.stdout, "data"), once(server, "exit")]);
  assert.match(String(said), /^On the Bench: http/);
});
test("a candidate check copied into the snapshots is neither rendered, verified nor archived", t => {
  const real = snapshot("one", { at: daysAgo(3) }), candidate = snapshot("one", { at: daysAgo(1), candidate: true });
  const root = repo(t, { snapshots: [real, candidate] });
  const { status, stderr, file, data } = genData(root);
  assert.equal(status, 0, stderr);
  assert.equal(data.gateways[0].measured_at, real.measured_at);
  assert.equal(resolvedSnapshotOnDisk("one", join(root, "results", "snapshots")).snap.measured_at, real.measured_at);
  const { archives } = build({ root, out: join(root, "dist"), history: false });
  assert.deepEqual(archives.map(r => r.measured_at), [real.measured_at]);
  assert.ok(existsSync(file));
});
test("a failed build leaves a directory the next build may reuse", t => {
  const root = repo(t, { snapshots: [snapshot("one")], active: { engine_commit: "not-a-commit" } }), out = join(root, "dist");
  assert.throws(() => build({ root, out, history: false }));
  writeFileSync(join(out, "partial.json"), "{}");
  rmSync(join(root, "results", "active-field.json"));
  assert.equal(build({ root, out, history: false }).publication.gateways.length, 1);
  assert.ok(!existsSync(join(out, "partial.json")));
});
test("the Markdown twins carry every metric of their view, and engines read oldest first", t => {
  const cell = served({
    stream: { stream_served: true, added_ttft_p50_us: 10, added_ttft_p99_us: 20, added_gap_p50_us: 1, added_gap_p99_us: 2, streams_sustained: 5, streams_sustained_fps: 50 },
    memory: { ...memory(), growth_rate_mib_per_min: -0.5, time_to_plateau_s: 30 },
  });
  const cells = { openai: { openai: cell } };
  const root = repo(t, { snapshots: [snapshot("one", { at: daysAgo(30), engine: ENGINE_OLD, cells }), snapshot("one", { cells })] });
  const out = join(root, "dist");
  build({ root, out, history: false });
  const twin = view => readFileSync(join(out, "gateways", `${view}.md`), "utf8");
  // Labels are rendered, so each metric is looked for by its recorded key or its label's distinctive words.
  assert.match(twin("streaming"), /gap/i); assert.match(twin("streaming"), /ttft|first token/i);
  assert.match(twin("memory"), /growth/i); assert.match(twin("memory"), /plateau/i);
  assert.doesNotMatch(twin("performance"), /gap|growth|ttft/i);
  const directory = readFileSync(join(out, "gateways", "runs.html"), "utf8");
  assert.ok(directory.indexOf(ENGINE_OLD.slice(0, 7)) > 0);
  assert.ok(directory.indexOf(ENGINE_OLD.slice(0, 7)) < directory.indexOf(ENGINE_A.slice(0, 7)), "engines read old to new");
});
test("every rate of a sweep the rig interrupted is a floor, and publishes as one", t => {
  // Stopped at c=128: the 10 ms boundary below the stop is measured, the unbounded one was never reached.
  const interrupted = () => {
    const p = perf();
    p.sweep_max_proxy.push(window(128, 11000));
    p.frontier.unshift({ p99_bound_us: 1000, rps: null, concurrency: null, p99_us: null, first_disqualified_conc: null, lower_bound: false });
    p.frontier[1].lower_bound = true;
    const stop = "sweep interrupted by the rig at c=128: this host refused 3 of its own connections; c=128 was not completed and nothing above it was tested";
    return served({ perf: p, absences: {
      "perf.frontier.1ms.rps": { reason: "bound_not_met", detail: `every tail was over 1ms; ${stop}` },
      "perf.frontier.1ms.first_disqualified_conc": { reason: "rig_limited", detail: stop },
      "perf.frontier.unbounded.first_disqualified_conc": { reason: "rig_limited", detail: `${stop}, so this rate is a lower bound` },
    } });
  };
  const violations = mutate => { const cell = interrupted(); mutate(cell); return c6Inversions("one", grid({ openai: { openai: cell } })).violations; };
  assert.deepEqual(violations(() => {}), []);
  assert.deepEqual(violations(c => { delete c.absences["perf.frontier.unbounded.first_disqualified_conc"]; }), [], "an absent reading names the stop too");
  for (const [i, at] of [[1, "10ms"], [2, "unbounded"]]) {
    const claimed = violations(c => { c.perf.frontier[i].lower_bound = false; });
    assert.equal(claimed.length, 1, at);
    assert.match(claimed[0], new RegExp(`the ${at} reading .*lower_bound=false`));
  }
  // Without the engine's marker on a boundary the rungs alone decide, as before.
  assert.equal(violations(c => { c.absences = {}; }).length, 2);
  assert.equal(violations(c => { for (const a of Object.values(c.absences)) a.reason = "search_exhausted", a.detail = "the sweep ran out of range"; }).length, 2);
  const root = repo(t, { snapshots: [snapshot("one", { cells: { openai: { openai: interrupted() } } })] });
  assert.equal(build({ root, out: join(root, "dist"), history: false }).publication.gateways.length, 1);
});

// The oracle against published runs: a fixture repository whose snapshots are the smallest committed ones the baseline names.
async function publishedBoard(t, files = null) {
  const root = repo(t);
  const withdrawn = JSON.parse(readFileSync(join(REPO, "results/withdrawn-runs.json"), "utf8")).runs;
  files ??= readdirSync(join(REPO, "results/snapshots")).filter(f => /^result_(litellm-rust|helicone)_2026-08/.test(f) && !withdrawn[sha256(readFileSync(join(REPO, "results/snapshots", f)))]);
  for (const f of files) {
    const key = f.split("_")[1];
    const gwDir = existsSync(join(REPO, "gateways", key)) ? join(REPO, "gateways", key) : join(REPO, "gateways/archived", key);
    cpSync(gwDir, join(root, "gateways", key), { recursive: true });
    cpSync(join(REPO, "results/snapshots", f), join(root, "results/snapshots", f));
  }
  const { status, stderr, data } = genData(root);
  assert.equal(status, 0, stderr);
  const app = createRequire(import.meta.url)(join(root, "site/app.js"));
  const { checkConsistency } = await import(pathToFileURL(join(root, "site/check-consistency.mjs")).href);
  return { data, errorsOf: (mutate, key = "helicone") => { const d = structuredClone(data); mutate(d.gateways.find(g => g.key === key)); return checkConsistency(d, app).errors; } };
}
test("a real v1.1 run whose rungs miss a bound passes the oracle, reason and all", async t => {
  const { data, errorsOf } = await publishedBoard(t, ["result_one-api_2026-11-09T20-47-53Z.json"]);
  assert.deepEqual(errorsOf(() => {}, "one-api"), []);
  const missed = g => g.matrix.upstreams.openai.cells.openai.perf.frontier.find(r => r.rps.reason === "bound_not_met");
  assert.ok(missed(data.gateways[0]), "the run has a reading no rung met");
  const errors = errorsOf(g => { missed(g).rps.reason = "not_measured"; }, "one-api");
  assert.ok(errors.some(e => /^R1: one-api\.matrix\[openai->openai\]\.frontier/.test(e)), JSON.stringify(errors.slice(0, 2)));
});
test("the oracle compares throughput with the raw artifact and misses nothing it recorded", async t => {
  const { errorsOf } = await publishedBoard(t);
  assert.deepEqual(errorsOf(() => {}), [], "an untouched board is consistent");
  const cell = g => g.matrix.upstreams.openai.cells.openai;
  const reading = rec => rec.frontier.find(r => r.rps.value != null);
  const expect = (label, mutate, pattern) => {
    const errors = errorsOf(mutate);
    assert.ok(errors.some(e => pattern.test(e)), `${label}: ${JSON.stringify(errors.slice(0, 3))}`);
  };
  expect("cell throughput", g => { reading(cell(g).perf).rps.value *= 2; }, /^R1: helicone\.matrix\[openai->openai\]\.frontier/);
  expect("headline throughput", g => { reading(g.best_cell).rps.value *= 2; }, /^R1: helicone\.best_cell\.frontier/);
  expect("reading's concurrency", g => { reading(cell(g).perf).concurrency += 1; }, /^R1: helicone\.matrix\[openai->openai\]\.frontier/);
  expect("floor shown as ceiling", g => { const r = reading(cell(g).perf); r.lower_bound = !r.lower_bound; }, /^R1: helicone\.matrix\[openai->openai\]\.frontier/);
  expect("a lost reading", g => { cell(g).perf.frontier.pop(); }, /^R1: helicone\.matrix\[openai->openai\]\.frontier/);
  expect("a lost curve", g => { delete g.best_cell.frontier; }, /^R1: helicone\.best_cell\.frontier/);
  expect("an invented reading", g => { cell(g).perf.frontier.push({ bound_ms: 7, rps: sealMetric(1) }); }, /^R1: helicone\.matrix\[openai->openai\]\.frontier/);
  expect("a rung rate", g => { cell(g).perf.rungs.find(r => r.rps.value != null).rps.value += 1; }, /^R1: helicone\.matrix\[openai->openai\]\.rungs/);
  expect("a lost cell", g => { delete g.matrix.upstreams.openai.cells.openai; }, /^R1: helicone\.matrix\[openai->openai\].*missing/);
  expect("a lost upstream", g => { delete g.matrix.upstreams.bedrock; }, /^R1: helicone\.matrix\[openai->bedrock\].*missing/);
  expect("a changed serving state", g => { cell(g).served = "not_configurable"; }, /^R1: helicone\.matrix\[openai->openai\].*served/);
  expect("a lost best cell", g => { g.best_cell = null; }, /^R4: helicone\.best_cell/);
  expect("a lost streaming record", g => { g.streaming = null; }, /^R4: helicone\.streaming/);
});
