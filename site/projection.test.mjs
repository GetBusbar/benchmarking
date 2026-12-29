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
import worker from "./worker.mjs";
import { fileAssets } from "./serve.mjs";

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
function repo(t, { snapshots = [], active = null, baseline = null, instruments = null, withdrawn = null, archived = [], reviews = null } = {}) {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "site-projection-")));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "site"));
  for (const f of readdirSync(SITE)) if (/\.(mjs|js|json|jsonc|html|css|svg|png)$/.test(f) && f !== "data.json") cpSync(join(SITE, f), join(root, "site", f));
  if (existsSync(join(SITE, "node_modules"))) symlinkSync(join(SITE, "node_modules"), join(root, "site", "node_modules"));
  cpSync(join(REPO, "DATA-LICENSE.md"), join(root, "DATA-LICENSE.md"));
  mkdirSync(join(root, "results", "snapshots"), { recursive: true });
  const shas = {}, files = {};
  for (const snap of snapshots) {
    const dir = join(root, "gateways", archived.includes(snap.gateway) ? "archived" : "", snap.gateway);
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, "definition.json"), JSON.stringify({ name: snap.gateway, display: snap.gateway, lang: "Rust", class: "Gateway", version: "1" }));
    const bytes = JSON.stringify(snap), file = `result_${snap.gateway}_${snap.measured_at.replace(/[:.]/g, "-")}.json`;
    writeFileSync(join(root, "results", "snapshots", file), bytes);
    shas[snap.gateway] = sha256(bytes); files[snap.gateway] = file;
  }
  if (archived.length) writeFileSync(join(root, "gateways", "archived.json"), JSON.stringify({ policy: "Inactive projects.", gateways: archived.map(key => (
    { key, display: key.toUpperCase(), lang: "Rust", repo: `https://example.com/${key}`, version: "1", archived_at: "2026-01-01", reason: "No commits.", snapshot_file: files[key] })) }));
  if (reviews) {
    writeFileSync(join(root, "results", "run-reviews.json"), JSON.stringify(reviews(shas)));
    mkdirSync(join(root, "results", "diagnostics", "refresh-configuration"), { recursive: true });
    writeFileSync(join(root, "results", "diagnostics", "refresh-configuration", "proof.json"), "{}");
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
test("a start time that shuts out a run on the active instrument is refused, whichever attested commit the run names", t => {
  for (const engine of [ENGINE_A, ENGINE_B]) {
    const root = repo(t, { snapshots: [snapshot("early", { at: daysAgo(3), engine }), snapshot("one"), snapshot("other", { at: daysAgo(3), engine: ENGINE_OLD })],
      active: { engine_commit: ENGINE_A }, instruments: [{ id: "otb-same", commits: [ENGINE_A, ENGINE_B], evidence: { otb_release_sha256: { [ENGINE_A]: "1", [ENGINE_B]: "1" } } }] });
    const { status, stderr } = genData(root);
    assert.notEqual(status, 0, engine);
    assert.match(stderr, /excludes runs measured on its own engine: early$/m);
  }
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
test("a re-run whose probe the gateway itself broke replaces the older pass", () => {
  const untestable = text => ({ served: "untestable", reason: text, verdict_note: text, probe_note: "", perf: null });
  const layered = cell => layerScopedMatrix(grid({ openai: { openai: served(), anthropic: served() } }), grid({ openai: { openai: cell } }), { build: "b", measured_at: daysAgo(0), __file: "scoped.json" });
  for (const text of ["the gateway accepted the connection and never answered",
    "the gateway accepted the connection and closed it without answering: connection reset by peer",
    "unparseable response: invalid HTTP version"]) {
    const out = layered(untestable(text));
    assert.equal(out.upstreams.openai.cells.openai.served, "untestable", text);
    assert.deepEqual(out.__layered.cells, ["openai>openai"], text);
  }
  for (const text of ["harness_error", "rig_limited", "the gateway process never started", "could not connect to the gateway: connection refused",
    "the probe quoted \"unparseable response\" from an earlier run", ""]) {
    const out = layered(untestable(text));
    assert.equal(out.upstreams.openai.cells.openai.served, true, text);
    assert.deepEqual(out.__layered.runs[0].kept_base, ["openai>openai"], text);
  }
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
  const kept = page(archives[0]).match(/<p>The rig could not measure[^<]*<\/p>/)?.[0] || "";
  assert.match(kept, /could not measure[^<]*openai → openai/); assert.doesNotMatch(kept, /openai → anthropic|anthropic → openai/);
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

const archivedRow = page => /<tr data-archived-gw="gone">[\s\S]*?<\/tr>/.exec(page)[0];
function archivedBoard(t, cell, over = {}) {
  const root = repo(t, { snapshots: [snapshot("live"), snapshot("gone", { at: daysAgo(40), cells: { openai: { openai: cell, anthropic: served() } }, ...over.snapshot })], archived: ["gone"], ...over });
  const out = join(root, "dist");
  return { root, run: () => genData(root), page: () => { build({ root, out, history: false }); return archivedRow(readFileSync(join(out, "gateways", "archived.html"), "utf8")); }, out };
}
test("an archived gateway whose final run is withdrawn keeps its row and publishes nothing from the run", t => {
  const board = archivedBoard(t, served(), { withdrawn: shas => [shas.gone] });
  const { status, stderr, data } = board.run();
  assert.equal(status, 0, stderr);
  const [row] = data.archived_gateways;
  assert.equal(row.key, "gone"); assert.equal(row.reason, "No commits.");
  assert.deepEqual(row.withdrawn, { reason: "Withdrawn" });
  for (const k of ["openai_to_openai", "served_pairs", "run_id", "sha256", "snapshot_file", "measured_at", "build", "engine_commit", "engine_short"]) assert.equal(row[k], null, k);
  const html = board.page();
  assert.match(html, /No commits\./); assert.match(html, /[Ff]inal run withdrawn[^<]*(<[^>]+>)?[^<]*Withdrawn/);
  assert.doesNotMatch(html, /gateways\/runs\//); assert.doesNotMatch(html, /9,000|12,000|100 µs/);
  assert.doesNotMatch(html, /gone\/history/, "no run is left, so there is no history page to link");
});
test("a run review withholds an archived cell as it does a board cell", t => {
  const reason = "The probe sent the wrong header.";
  const board = archivedBoard(t, served(), { reviews: shas => ({ [shas.gone]: { gateway: "gone", reason, excluded_ingress: ["openai"], reviewed_at: daysAgo(1), evidence: "https://onthebench.ai/api/v1/reviews/proof.json" } }) });
  const { status, stderr, data } = board.run();
  assert.equal(status, 0, stderr);
  const [row] = data.archived_gateways;
  assert.equal(row.served_pairs, 1);
  const { added_latency_p99_us: p99, steady_state_rss_mib: rss, frontier } = row.openai_to_openai;
  for (const env of [p99, rss]) assert.deepEqual([env.value, env.reason, env.detail], [null, "harness_error", reason]);
  assert.deepEqual(frontier, []);
  const html = board.page();
  assert.match(html, new RegExp(reason)); assert.doesNotMatch(html, /9,000|12,000|100 µs|measured before the throughput frontier/);
});
test("an archived gateway's final run must be a finished, published measurement", t => {
  for (const [flag, said] of [[{ complete: false }, /incomplete/i], [{ salvaged: true }, /incomplete/i], [{ aborted: true }, /incomplete/i], [{ candidate: true }, /candidate/i], [{ matrix: null }, /no matrix/i], [{ matrix: { upstreams: {} } }, /no matrix/i]]) {
    const { status, stderr } = archivedBoard(t, served(), { snapshot: flag }).run();
    assert.notEqual(status, 0, JSON.stringify(flag)); assert.match(stderr, said); assert.match(stderr, /archived\.json/);
  }
});
test("an archived row says why a value is absent and marks a floor, as the board does", t => {
  const p = perf(), detail = "every cleanly-served rung had a tail latency at or above 10ms", stop = "sweep interrupted by the rig at c=128";
  Object.assign(p, { added_latency_p50_us: null });
  Object.assign(p.frontier[0], { rps: null, concurrency: null, p99_us: null, first_disqualified_conc: null });
  const mem = { ...memory(), steady_state_rss_mib: null };
  const board = archivedBoard(t, served({ perf: p, memory: mem, absences: { "perf.frontier.10ms.rps": { reason: "bound_not_met", detail }, "perf.frontier.unbounded.first_disqualified_conc": { reason: "rig_limited", detail: stop },
    "perf.added_latency_p50_us": { reason: "below_resolution", detail: "too close to weigh" }, "memory.steady_state_rss_mib": { reason: "search_exhausted", detail: "never settled" } } }));
  const { status, stderr, data } = board.run();
  assert.equal(status, 0, stderr);
  const oo = data.archived_gateways[0].openai_to_openai;
  assert.deepEqual([oo.added_latency_p50_us.reason, oo.steady_state_rss_mib.reason, oo.idle_rss_mib.value], ["below_resolution", "search_exhausted", 10]);
  const at = ms => oo.frontier.find(r => r.bound_ms === ms);
  assert.deepEqual([at(10).rps.reason, at(10).rps.detail, at(null).rps.value, at(null).lower_bound], ["bound_not_met", detail, 12000, true]);
  const html = board.page();
  assert.match(html, /≈0 \/ 200 µs/); assert.match(html, /n\/a \/ ≥ 12,000/); assert.match(html, /no tested concurrency met this bound/);
  assert.match(html, new RegExp(`${stop}`)); assert.match(html, /never settled/);
});

const retained = (root, area, name, snap) => { mkdirSync(join(root, "results", area), { recursive: true }); writeFileSync(join(root, "results", area, name), typeof snap === "string" ? snap : JSON.stringify(snap)); };
test("withdrawing a run withdraws its metadata line in results/history too", t => {
  const old = snapshot("one", { at: daysAgo(9) }), line = at => JSON.stringify({ suite: "matrix", measured_at: at, build: "one:1" });
  const root = repo(t, { snapshots: [old, snapshot("one")] }), out = join(root, "dist"), undocumented = daysAgo(20);
  retained(root, "history", "one.jsonl", [line(old.measured_at), line(undocumented)].join("\n"));
  const listed = () => build({ root, out, history: false }).archives.map(r => [r.measured_at, r.disposition]);
  const before = listed();
  assert.deepEqual(before.filter(([at]) => at === old.measured_at), [[old.measured_at, "recorded"]]);
  withdraw(root, [sha256(JSON.stringify(old))]);
  assert.deepEqual(listed(), before.filter(([at]) => at !== old.measured_at));
  assert.ok(before.some(([at, d]) => at === undocumented && d === "metadata_only"), "a line whose run nobody withdrew stays");
});
// Two of these are comparable: same engine, mock, configuration, qualification and definitions.
const comparable = (days, p99, over = {}) => snapshot("one", { at: daysAgo(days), cells: { openai: { openai: served({ perf: perf(p99) }) } }, config: { files: {} }, definitions: { "perf.added_latency": "added latency" },
  rig: { engine: { commit: ENGINE_A, dirty: false }, mock: { sha256: "m" }, box_qualify: { outcome: "pass" } }, ...over });
test("a run kept as evidence is listed but never stands in for a published reading", async t => {
  const root = repo(t, { snapshots: [comparable(1, 120)] }), out = join(root, "dist");
  for (const [area, days] of [["archive", 6], ["partial", 5], ["invalid", 4], ["evidence", 3], ["diagnostics", 2]]) retained(root, area, `${area}.json`, comparable(days, 100 * days));
  const { archives } = build({ root, out, history: false });
  assert.deepEqual(archives.map(r => r.disposition), ["recorded", "diagnostic", "evidence", "invalid", "partial", "recorded"]);
  // The trend is against the archived run, six days back (600 us), on every surface that computes one.
  const published = archives.at(-1).id, trends = JSON.parse(readFileSync(join(out, "data.json"), "utf8")).gateways[0].history_trends;
  assert.ok(Object.keys(trends).length > 0);
  for (const [key, trend] of Object.entries(trends)) assert.equal(trend.previous_run_id, published, key);
  const html = readFileSync(join(out, "gateways", "one", "history.html"), "utf8");
  assert.match(html, /-80\.0%/); assert.doesNotMatch(html, /-40\.0%/, "compared with the diagnostic run");
  const page = await (await worker.fetch(new Request("https://onthebench.ai/api/v1/history?family=one"), { ASSETS: fileAssets(out) })).json();
  assert.equal(page.points[0].trend.previous_run_id, published);
  assert.equal(page.summary.from.run_id, published);
});
test("an archived gateway's history keeps its name and links only pages that exist", async t => {
  const board = archivedBoard(t, served()); board.page();
  const env = { ASSETS: fileAssets(board.out) }, get = path => worker.fetch(new Request("https://onthebench.ai" + path), env);
  const [run] = JSON.parse(readFileSync(join(board.out, "_publication/runs.json"), "utf8")).filter(r => r.gateway_id === "gone");
  assert.match(await (await get(`/gateways/runs/${run.id}`)).text(), /<h1>[\s\S]{0,120}GONE/);
  assert.match(await (await get("/gateways/runs")).text(), />GONE</);
  for (const query of ["", "?metric=added_latency_p50_us"]) for (const [family, name, linked] of [["gone", "GONE", false], ["live", "live", true]]) {
    const html = await (await get(`/gateways/${family}/history${query}`)).text();
    assert.match(html, new RegExp(`<h1>${name} history</h1>`), family + query);
    assert.equal(html.includes(`/gateways/${family}/evidence`), linked, family + query);
    assert.equal((await get(`/gateways/${family}/evidence`)).status, linked ? 200 : 404);
  }
});
test("a retained field that lost a run states the range and the roster it has left", t => {
  const snapshots = [snapshot("one", { at: daysAgo(5) }), snapshot("two", { at: daysAgo(3) })], root = repo(t, { snapshots }), out = join(root, "dist");
  const { publication } = build({ root, out, history: false });
  const field = () => { build({ root, out, history: false }); const [f] = JSON.parse(readFileSync(join(out, "_publication/history/fields.json"), "utf8")).filter(f => f.name === "old-field"); return JSON.parse(readFileSync(join(out, `_publication/history/fields/${f.field_id}.json`), "utf8")); };
  writeBaseline(root, publication);
  assert.deepEqual([field().measured_range, field().gateways.map(g => g.id)], [publication.measured_range, ["one", "two"]]);
  withdraw(root, [sha256(JSON.stringify(snapshots[0]))]);
  const left = field();
  assert.deepEqual(left.measured_range, { earliest: snapshots[1].measured_at, latest: snapshots[1].measured_at });
  assert.deepEqual(left.gateways.map(g => g.id), ["two"]);
});

// The oracle of a fixture repository, against its own data. `mutate` gets the row and the whole bundle.
async function oracleOf(root) {
  const { status, stderr, data } = genData(root);
  assert.equal(status, 0, stderr);
  const app = createRequire(import.meta.url)(join(root, "site/app.js"));
  const { checkConsistency } = await import(pathToFileURL(join(root, "site/check-consistency.mjs")).href);
  return { data, errorsOf: (mutate, key = "helicone") => { const d = structuredClone(data); mutate(d.gateways.find(g => g.key === key), d); return checkConsistency(d, app).errors; } };
}
const flagged = (errorsOf, key) => (label, mutate, pattern) => {
  const errors = errorsOf(mutate, key);
  assert.ok(errors.some(e => pattern.test(e)), `${label}: ${JSON.stringify(errors.slice(0, 3))}`);
};
// Against published runs: a fixture repository whose snapshots are the smallest committed ones the baseline names.
async function publishedBoard(t, files = null) {
  const root = repo(t);
  const withdrawn = JSON.parse(readFileSync(join(REPO, "results/withdrawn-runs.json"), "utf8")).runs;
  files ??= readdirSync(join(REPO, "results/snapshots")).filter(f => /^result_(litellm-rust|helicone)_2026-08/.test(f) && !withdrawn[sha256(readFileSync(join(REPO, "results/snapshots", f)))]);
  const snaps = files.map(f => [f, JSON.parse(readFileSync(join(REPO, "results/snapshots", f), "utf8"))]);
  // The copies are dated to end yesterday, or the board's age limit would fail these tests by the calendar.
  const shift = Date.parse(daysAgo(1)) - Math.max(...snaps.map(([, s]) => Date.parse(s.measured_at)));
  for (const [f, snap] of snaps) {
    const key = f.split("_")[1];
    const gwDir = existsSync(join(REPO, "gateways", key)) ? join(REPO, "gateways", key) : join(REPO, "gateways/archived", key);
    cpSync(gwDir, join(root, "gateways", key), { recursive: true });
    for (const stamped of [snap, snap.matrix]) stamped.measured_at = new Date(Date.parse(stamped.measured_at) + shift).toISOString();
    writeFileSync(join(root, "results/snapshots", f), JSON.stringify(snap));
  }
  return oracleOf(root);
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
test("the oracle notices a metric, a stamp or a row the bundle lost", async t => {
  const { errorsOf } = await publishedBoard(t);
  const expect = flagged(errorsOf), cell = g => g.matrix.upstreams.openai.cells.openai;
  expect("a deleted cell metric", g => { delete cell(g).perf.added_latency_p99_us; }, /^R1: helicone\.matrix\[openai->openai\]\.added_latency_p99_us/);
  expect("a deleted memory metric", g => { delete cell(g).memory.peak_rss_mib; }, /^R1: helicone\.matrix\[openai->openai\]\.peak_rss_mib/);
  expect("a deleted headline metric", g => { delete g.best_cell.added_latency_p50_us; }, /^R1: helicone\.best_cell\.added_latency_p50_us/);
  expect("a deleted streaming metric", g => { delete g.streaming.streams_sustained; }, /^R1: helicone\.streaming\.streams_sustained/);
  expect("another build", g => { g.matrix.build = "other:1"; }, /^R3: helicone\.matrix\.build/);
  expect("a record stamped with another run", g => { g.best_cell.source.measured_at = daysAgo(9); }, /^R3: helicone\.best_cell\.source\.measured_at/);
  expect("a row dated by nothing on disk", g => { g.measured_at = daysAgo(0); }, /^R3: helicone\.measured_at/);
  expect("a lost row", (g, d) => { d.gateways.splice(d.gateways.indexOf(g), 1); }, /^R3: helicone .*no row/);
});
test("the oracle recomputes the dollar lanes from the raw rate and the disclosed price", async t => {
  const blank = perf(); Object.assign(blank.frontier[1], { rps: null, concurrency: null, p99_us: null, lower_bound: false });
  const absences = { "perf.frontier.unbounded.rps": { reason: "bound_not_met", detail: "nothing held" } };
  const { errorsOf, data } = await oracleOf(repo(t, { snapshots: [snapshot("one", { cells: { openai: { openai: served(), anthropic: served({ perf: blank, absences }) } } })] }));
  assert.deepEqual(errorsOf(() => {}, "one"), []);
  assert.equal(data.gateways[0].matrix.upstreams.openai.cells.anthropic.perf.cost_per_million_usd.reason, "not_applicable");
  const expect = flagged(errorsOf, "one"), at = (g, ingress) => g.matrix.upstreams.openai.cells[ingress].perf;
  expect("a wrong rate per dollar", g => { g.best_cell.rps_per_dollar.value *= 1.01; }, /^R1: one\.best_cell\.rps_per_dollar/);
  expect("a wrong cost", g => { at(g, "openai").cost_per_million_usd.value *= 2; }, /^R1: one\.matrix\[openai->openai\]\.cost_per_million_usd/);
  expect("a lost lane", g => { delete at(g, "openai").cost_per_million_usd; }, /^R1: one\.matrix\[openai->openai\]\.cost_per_million_usd/);
  expect("a free gateway", g => { at(g, "anthropic").cost_per_million_usd = sealMetric(0); }, /^R1: one\.matrix\[anthropic->openai\]\.cost_per_million_usd/);
  expect("another price", g => { g.best_cell.gateway_hourly_usd = 0.01; }, /^R1: one\.best_cell\.gateway_hourly_usd/);
});
test("the oracle checks archived rows against the runs they name", async t => {
  const p = perf(); Object.assign(p.frontier[0], { rps: null, concurrency: null, p99_us: null, first_disqualified_conc: null });
  const cell = served({ perf: p, memory: { ...memory(), steady_state_rss_mib: 15 }, absences: { "perf.frontier.10ms.rps": { reason: "bound_not_met", detail: "too slow" } } });
  const { run, root } = archivedBoard(t, cell), { errorsOf } = await oracleOf(root);
  assert.equal(run().status, 0);
  assert.deepEqual(errorsOf(() => {}, "live"), []);
  const expect = (label, mutate, pattern) => flagged(errorsOf, "live")(label, (g, d) => mutate(d.archived_gateways[0], d), pattern);
  expect("a latency", a => { a.openai_to_openai.added_latency_p99_us.value += 1; }, /^R1: archived_gateways\.gone\.openai_to_openai\.added_latency_p99_us/);
  expect("a memory reading", a => { a.openai_to_openai.steady_state_rss_mib.value += 1; }, /^R1: archived_gateways\.gone\.openai_to_openai\.steady_state_rss_mib/);
  expect("a rate", a => { a.openai_to_openai.frontier.at(-1).rps.value += 1; }, /^R1: archived_gateways\.gone\.openai_to_openai\.frontier\.unbounded/);
  expect("a floor", a => { a.openai_to_openai.frontier.at(-1).lower_bound = false; }, /^R1: archived_gateways\.gone\.openai_to_openai\.frontier\.unbounded/);
  expect("a flattened reason", a => { a.openai_to_openai.frontier[0].rps.reason = "not_measured"; }, /^R1: archived_gateways\.gone\.openai_to_openai\.frontier\.10ms/);
  expect("a lost metric", a => { delete a.openai_to_openai.idle_rss_mib; }, /^R1: archived_gateways\.gone\.openai_to_openai\.idle_rss_mib/);
  expect("the served pairs", a => { a.served_pairs += 1; }, /^R1: archived_gateways\.gone\.served_pairs/);
  expect("the run id", a => { a.run_id = `run-gone-${"0".repeat(64)}`; }, /^R1: archived_gateways\.gone\.run_id/);
  expect("the date", a => { a.measured_at = daysAgo(1); }, /^R1: archived_gateways\.gone\.measured_at/);
  expect("the engine", a => { a.engine_commit = ENGINE_B; }, /^R1: archived_gateways\.gone\.engine_commit/);
  expect("a bare number", a => { a.openai_to_openai.added_latency_p99_us = 200; }, /^C1: data\.archived_gateways/);
  expect("a lost row", (a, d) => { d.archived_gateways = []; }, /^R1: archived_gateways\.gone.*no row/);
  expect("an invented row", (a, d) => { d.archived_gateways.push({ ...a, key: "ghost" }); }, /^R1: archived_gateways\.ghost/);
});
test("the oracle refuses numbers on an archived row whose run is withdrawn", async t => {
  const { root } = archivedBoard(t, served()), before = await oracleOf(root);
  assert.deepEqual(before.errorsOf(() => {}, "live"), []);
  withdraw(root, [before.data.archived_gateways[0].sha256]);
  const errors = before.errorsOf(() => {}, "live");
  for (const k of ["openai_to_openai", "run_id", "sha256", "served_pairs"]) assert.ok(errors.some(e => e.startsWith(`R1: archived_gateways.gone.${k}`) && /withdrawn/.test(e)), `${k}: ${errors.slice(0, 3)}`);
  const after = await oracleOf(root);
  assert.deepEqual(after.errorsOf(() => {}, "live"), []);
  assert.ok(after.errorsOf((g, d) => { d.archived_gateways[0].withdrawn = null; }, "live").some(e => /^R1: archived_gateways\.gone\.withdrawn/.test(e)));
});
test("the oracle checks the rank baseline against the runs it names", async t => {
  const root = repo(t, { snapshots: [snapshot("old", { at: daysAgo(30), engine: ENGINE_OLD }), snapshot("fresh")], active: { engine_commit: ENGINE_A }, baseline: shas => [shas.old] });
  // A later run of the same gateway is on disk too, and is not the one the baseline names.
  writeFileSync(join(root, "results", "snapshots", "result_old_later.json"), JSON.stringify(snapshot("old", { at: daysAgo(20), engine: ENGINE_OLD, cells: { openai: { openai: served({ perf: perf(999) }), anthropic: served() }, anthropic: { openai: served(), anthropic: served() } } })));
  const { errorsOf } = await oracleOf(root);
  assert.deepEqual(errorsOf(() => {}, "fresh"), []);
  const expect = (label, mutate, pattern) => flagged(errorsOf, "fresh")(label, (g, d) => mutate(d.rank_baseline.gateways.old, d), pattern);
  expect("a cell metric", b => { b.matrix.upstreams.openai.cells.anthropic.perf.added_latency_p99_us.value += 1; }, /^R1: rank_baseline\.old\.matrix\[anthropic->openai\]\.added_latency_p99_us/);
  expect("a headline rate", b => { b.best_cell.frontier.at(-1).rps.value += 1; }, /^R1: rank_baseline\.old\.best_cell\.frontier/);
  expect("its date", b => { b.measured_at = daysAgo(20); }, /^R3: rank_baseline\.old\.measured_at/);
  expect("a lost row", (b, d) => { delete d.rank_baseline.gateways.old; }, /^R1: rank_baseline\.old .*no row/);
  expect("an invented row", (b, d) => { d.rank_baseline.gateways.ghost = b; }, /^R1: rank_baseline\.ghost/);
  expect("a lost baseline", (b, d) => { delete d.rank_baseline; }, /^R1: rank_baseline/);
  expect("its range", (b, d) => { d.rank_baseline.measured_range.latest = daysAgo(1); }, /^R1: rank_baseline\.measured_range/);
});
