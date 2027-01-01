#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// One checked input bundle, one deployable directory. Never upload source/tests.
import { readFileSync, writeFileSync, appendFileSync, mkdirSync, readdirSync, copyFileSync, existsSync, realpathSync, rmSync } from "node:fs";
import { resolve, relative, join, dirname, basename, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { gzipSync, gunzipSync } from "node:zlib";
import { renderDashboard, renderArticle, archivedRowsHtml, htmlToMarkdown, esc, datasetMetadata, shellViews, timeHtml, formatTimestamp, proseHtml, mdSpan } from "./render.mjs";
import { projectMeasurements, measurementsCsv, compareMeasurements, DISCLOSURE, POLICY, ORIGIN, freshness, compactSummary, compactRecords, INGRESS_PROTOCOLS, PROTOCOLS } from "./public-data.mjs";
import { measurementTable, gatewayArticle, comparisonArticle, dataArticle, schemaIndex, measurementSchema, openapi, disclosureHtml, buildHtml, factsHtml } from "./evidence.mjs";

import { expandHistorical, historicalMeasurements, historyPoints, currentTrends, historyArticle, historySummary, fieldRankings, rankChanges, metricDirection, PROJECTOR } from "./history.mjs";
import { semanticGuide, retrievalGuide, compactCsv, DATA_LICENSE, gatewayFamily } from "./retrieval.mjs";
import { isCandidateCheck } from "./snapshots.mjs";
import { canonicalCellState } from "./states.mjs";

function runProofSectionsHtml(snapshot) {
  const ups = snapshot?.matrix?.upstreams || {};
  const servedPairs = [];
  const streamPairs = [];
  const respInPairs = [];
  const respOutPairs = [];
  const xlatePairs = [];
  const byEgress = new Map();
  for (const [egress, u] of Object.entries(ups)) {
    for (const [ingress, cell] of Object.entries((u && u.cells) || {})) {
      if (canonicalCellState(cell) !== "served") continue;
      const pair = `${ingress} → ${egress}`;
      servedPairs.push({ ingress, egress, pair, cell });
      if (!byEgress.has(egress)) byEgress.set(egress, []);
      byEgress.get(egress).push(ingress);
      if (cell.stream && cell.stream.stream_served === true) {
        const ttft = Number.isFinite(cell.stream.added_ttft_p99_us) ? `${Math.round(cell.stream.added_ttft_p99_us)} µs` : "—";
        const sus = Number.isFinite(cell.stream.streams_sustained) ? String(cell.stream.streams_sustained) : "—";
        streamPairs.push({ pair, ttft, sus });
      }
      if (ingress === "openai-responses") respInPairs.push(pair);
      if (egress === "openai-responses") respOutPairs.push(pair);
      if (ingress !== egress && cell.xlate_passthrough !== true) xlatePairs.push(pair);
    }
  }
  const egressList = [...byEgress.keys()].sort();
  const pairList = (arr) => arr.length ? `<ul>${arr.map(p => `<li><code>${esc(p)}</code></li>`).join("")}</ul>` : "";
  const streamSection = `<section id="sec-streaming" class="run-proof-sec"><h2>SSE Streaming (Tier 1A Proof)</h2>` +
    (streamPairs.length
      ? `<p>Verified SSE streaming on <strong>${streamPairs.length}</strong> of ${servedPairs.length} served protocol cells in this run.</p>` +
        `<div class="table-scroll"><table><thead><tr><th>Protocol pair</th><th>Added TTFT p99</th><th>Sustained streams</th></tr></thead><tbody>` +
        streamPairs.map(r => `<tr><td><code>${esc(r.pair)}</code></td><td>${esc(r.ttft)}</td><td>${esc(r.sus)}</td></tr>`).join("") +
        `</tbody></table></div>`
      : `<p>No served cell framed SSE streaming across ${servedPairs.length} served cells in this run.</p>`) +
    `</section>`;
  const responsesSection = `<section id="sec-protocols" class="run-proof-sec"><h2>OpenAI Responses API (/v1/responses) (Tier 1A Proof)</h2>` +
    (respInPairs.length || respOutPairs.length
      ? `<p>Verified <code>/v1/responses</code> on <strong>${respInPairs.length}</strong> ingress cell(s) and <strong>${respOutPairs.length}</strong> egress cell(s).</p>` +
        pairList([...new Set([...respInPairs, ...respOutPairs])])
      : `<p>No <code>/v1/responses</code> ingress or egress cell was served in this run.</p>`) +
    `</section>`;
  const xlateSection = `<section id="sec-translation" class="run-proof-sec"><h2>Cross-Provider Translation (Tier 1A Proof)</h2>` +
    (xlatePairs.length
      ? `<p>Verified non-passthrough cross-provider translation on <strong>${xlatePairs.length}</strong> off-diagonal cell(s) in this run.</p>${pairList(xlatePairs)}`
      : `<p>No cross-provider off-diagonal translation cell was verified in this run.</p>`) +
    `</section>`;
  const matrixSection = `<section id="sec-matrix" class="run-proof-sec"><h2>Multi-Provider Egress &amp; Protocol Matrix (Tier 1A Proof)</h2>` +
    (egressList.length
      ? `<p>Verified <strong>${egressList.length}</strong> distinct upstream dialect(s) across ${servedPairs.length} served cell(s): ${egressList.map(e => `<code>${esc(e)}</code>`).join(", ")}.</p>` +
        `<div class="table-scroll"><table><thead><tr><th>Upstream dialect (egress)</th><th>Served ingress dialects</th></tr></thead><tbody>` +
        egressList.map(e => `<tr><td><code>${esc(e)}</code></td><td>${byEgress.get(e).sort().map(i => `<code>${esc(i)}</code>`).join(", ")}</td></tr>`).join("") +
        `</tbody></table></div>`
      : `<p>No served upstream protocol dialects were recorded in this run.</p>`) +
    `</section>`;
  return streamSection + responsesSection + xlateSection + matrixSection;
}

const HERE = dirname(fileURLToPath(import.meta.url));
const hash = bytes => createHash("sha256").update(bytes).digest("hex");
function git(root, args) { return execFileSync("git", ["-C", root, ...args], { maxBuffer: 256 * 1024 * 1024 }); }

export function build({ root = resolve(HERE, ".."), out = join(HERE, "dist"), generate = true, history = true, publishedAt = null } = {}) {
  root = resolve(root); out = resolve(out);
  if (out === root || out === join(root, "site")) throw new Error("Build output must be a separate artifact directory");
  if (existsSync(join(out, ".onthebench-build"))) rmSync(out, { recursive: true });
  else if (existsSync(out) && readdirSync(out).length) throw new Error("Use an empty output directory; source and previous unrelated files are never overwritten");
  mkdirSync(out, { recursive: true });
  // First, so a build that fails below leaves a directory the next build may replace.
  writeFileSync(join(out, ".onthebench-build"), "generated artifact\n");
  // OUT is explicit so local checks can keep all generated files under task tmp.
  if (generate) {
    execFileSync(process.execPath, [join(root, "site/gen-data.mjs"), root, out], { stdio: "inherit", env: { ...process.env, OTB_SINGLE_ENGINE: "1" } });
    execFileSync(process.execPath, [join(root, "site/check-consistency.mjs"), join(out, "data.json")], { stdio: "inherit" });
  }
  const data = JSON.parse(readFileSync(join(out, "data.json"), "utf8"));
  const template = readFileSync(join(root, "site/index.html"), "utf8");
  const routes = [];
  const write = (path, body) => { const dest = join(out, path.replace(/^\//, "")); mkdirSync(dirname(dest), { recursive: true }); writeFileSync(dest, body); };
  const json = (path, value) => write(path, JSON.stringify(value) + "\n");
  const page = (path, html) => {
    const file = path === "/" ? "/index.html" : `${path}.html`;
    write(file, html);
    const md = path === "/" ? "/index.md" : path === "/gateways" ? "/gateways/index.md" : `${path}.md`;
    let markdown = htmlToMarkdown(html);
    if (["/gateways/performance", "/gateways/memory", "/gateways/frontier", "/gateways/streaming", "/gateways/charts"].includes(path)) {
      const view = path.split("/").at(-1);
      const records = publication.measurements.filter(m => m.test.ingress_protocol === "openai" && m.test.upstream_protocol === "openai");
      const body = (data.active_field ? data.gateways.filter(g => !records.some(m => m.gateway_id === g.key)).map(g => `<h2>${esc(g.key)}</h2><p>n/a — not measured in the current refresh. <a href="/gateways/${esc(g.key)}/history">Previous runs</a>.</p>`).join("") : "") + records.map(m => {
        const metrics = Object.fromEntries(Object.entries(m.metrics).filter(([key, metric]) => view === "memory" ? metric.section === "memory" : view === "streaming" ? metric.section === "stream" : /latency/.test(key)));
        return `<h2>${esc(m.gateway_id)}</h2><p>Build: ${esc(m.gateway_build)}. Measured: ${esc(m.measured_at)}. Published: ${esc(publication.published_at ?? "not recorded")}. ${esc(freshness(m.measured_at, publication.generated_at).age)}.</p>${measurementTable([{ ...m, metrics, frontier: view === "frontier" || view === "performance" ? m.frontier : [] }])}<p><a href="${esc(m.provenance.run_url)}">Run evidence and recorded definitions</a> · <a href="${esc(m.provenance.raw_result_url)}">Raw record</a></p>`;
      }).join("");
      markdown = htmlToMarkdown(`<html><body><main><h1>${esc(view)} — OpenAI → OpenAI</h1><p>Independent historical runs against a local mock. Compare only compatible configurations. Use the API for other protocol pairs.</p>${body}<p><a href="${ORIGIN}/gateways/method">Methodology</a> · <a href="${ORIGIN}/api/v1/definitions">Metric definitions</a></p></main></body></html>`);
    }
    write(md, markdown);
    write(md.replace(/\.md$/, ".txt"), markdown);
    routes.push({ path, file, markdown: md });
  };
  for (const name of ["app.js", "style.css", "favicon.svg", "article.js", "social-card.png"]) copyFileSync(join(root, "site", name), join(out, name));
  // Private build inputs are fetched only through the ASSETS binding. The Worker
  // denies public /_publication requests.
  write("/_publication/template.html", template);
  json("/ui-shell.json", shellViews(template));
  const projector = `${PROJECTOR}-${hash(['history.mjs','seal-matrix.mjs','seal.mjs','public-data.mjs','states.mjs','run-reviews.mjs'].map(file=>readFileSync(join(root,'site',file),'utf8')).join('\n') + (existsSync(join(root,'results/run-reviews.json')) ? readFileSync(join(root,'results/run-reviews.json'),'utf8') : ''))}`;
  const deferredHistoryPages = [], placements = new Map();
  // Stream the upload manifest: serializing all retained evidence at once doubles
  // its memory cost and can kill the CI runner before publication.
  const retentionPath = join(out, "_publication/retention.json");
  writeFileSync(retentionPath, "[");
  let retained = 0;
  const retain = (key, value, base64 = false) => {
    const entry = { key, value: typeof value === "string" ? value : JSON.stringify(value), ...(base64 ? { base64: true } : {}) };
    appendFileSync(retentionPath, `${retained++ ? "," : ""}${JSON.stringify(entry)}`);
  };
  const selectedFiles = new Set(data.gateways.flatMap(g => [g.snapshot_file,
    ...Object.values(g.matrix?.upstreams || {}).flatMap(u => Object.values(u.cells || {}).map(c => c.__run?.file))]).filter(Boolean));
  // A gateway whose definition launches a build step runs a binary compiled from source; its snapshot records that binary path as the build.
  const builtFromSource = key => {
    for (const p of [join(root, "gateways", key, "definition.json"), join(root, "gateways", "archived", key, "definition.json")]) {
      try { if (existsSync(p)) return Boolean(JSON.parse(readFileSync(p, "utf8")).launch?.build); } catch {}
    }
    return false;
  };
  const families = JSON.parse(readFileSync(join(root, "site/gateway-families.json"), "utf8"));
  const familyOf = id => Object.entries(families).find(([, aliases]) => aliases.includes(id))?.[0] || id;
  const withdrawnPath = join(root, 'results/withdrawn-runs.json');
  const withdrawn = existsSync(withdrawnPath) ? JSON.parse(readFileSync(withdrawnPath, 'utf8')).runs : {};
  const reviewPath = join(root, 'results/run-reviews.json');
  const runReviews = existsSync(reviewPath) ? JSON.parse(readFileSync(reviewPath, 'utf8')) : {};
  // A review of a withdrawn run is withdrawn with it: it names the run and would publish its evidence.
  const publishedReviews = Object.fromEntries(Object.entries(runReviews).filter(([sha]) => !withdrawn[sha]));
  json('/api/v1/run-reviews.json', publishedReviews);
  const reviewNames = [];
  for (const review of Object.values(publishedReviews)) {
    const name = basename(new URL(review.evidence).pathname);
    const diagnosticRoot = resolve(root, 'results/diagnostics');
    const proof = resolve(diagnosticRoot, review.evidence_file || join('refresh-configuration', name));
    if (!proof.startsWith(diagnosticRoot + sep) || !existsSync(proof))
      throw new Error(`Missing or invalid review evidence: ${name}`);
    json(`/api/v1/reviews/${name}`, JSON.parse(readFileSync(proof, 'utf8')));
    reviewNames.push(name);
  }
  json('/_publication/withdrawn-runs.json', withdrawn);
  // A gateway that left the board keeps the name the board gave it.
  const named = [...data.gateways, ...(data.archived_gateways || [])];
  const familyName = family => named.find(g => familyOf(g.key) === family)?.display || family;
  // What a run is kept as, by the results/ directory it was found in; everything else was published.
  const KEPT_AS = { partial: 'partial', invalid: 'invalid', mutants: 'experimental', evidence: 'evidence', diagnostics: 'diagnostic' };
  const withdrawnFiles = new Set(), withdrawnReadings = new Set();
  const reading = (gateway, measured, build) => JSON.stringify([gateway, measured, build ?? null]);
  const archives = [], byFile = new Map(), byHash = new Map();
  function archive(file, bytes, current = false) {
    const snapshot = JSON.parse(bytes.toString("utf8"));
    if (!snapshot.gateway || !snapshot.matrix || isCandidateCheck(snapshot)) return;
    if (!/^[a-z0-9][a-z0-9-]*$/.test(snapshot.gateway)) throw new Error(`Unsafe gateway ID in ${file}`);
    const sha256 = hash(bytes), id = `run-${snapshot.gateway}-${sha256}`;
    // A withdrawn run is withdrawn in every byte version: earlier revisions of the same file come back
    // through Git history with different hashes, so the file name is withdrawn along with the hash.
    if (withdrawn[sha256]) { withdrawnFiles.add(basename(file)); withdrawnReadings.add(reading(snapshot.gateway, snapshot.measured_at, snapshot.build)); return; }
    if (withdrawnFiles.has(basename(file))) return;
    let item = byHash.get(sha256);
    if (!item) {
      item = { id, sha256, gateway_id: snapshot.gateway, measured_at: snapshot.measured_at ?? null, build: snapshot.build ?? null, ...(runReviews[sha256] ? { review: runReviews[sha256] } : {}) };
      const compressed = gzipSync(bytes, { level: 9 });
      write(`/api/v1/runs/${id}/raw.json.gz`, compressed);
      retain(`raw/${id}`, compressed.toString("base64"), true);
      const summary = { schema_version: "1.0", ...item, raw_result_url: `${ORIGIN}/api/v1/runs/${id}/raw.json`, source_url: `${ORIGIN}/gateways/runs/${id}`, disclosure: DISCLOSURE };
      json(`/api/v1/benchmarks/${id}.json`, summary);
      const keptBase = data.gateways.find(g => g.key === snapshot.gateway)?.matrix?.__layered?.runs?.find(r => r.from?.file === basename(file))?.kept_base;
      page(`/gateways/runs/${id}`, renderArticle(template, {
        path: `/gateways/runs/${id}`, title: `${snapshot.gateway} — ${snapshot.measured_at || "undated run"}`,
        structured: { "@context": "https://schema.org", "@type": "Dataset", license: DATA_LICENSE, name: `${snapshot.gateway} benchmark run`, description: `Immutable raw evidence for one ${snapshot.gateway} benchmark run measured ${snapshot.measured_at || "at an unrecorded time"} against a local mock upstream.`, creator: { "@type": "Organization", name: DISCLOSURE.operator, "@id": `${ORIGIN}/#organization` }, url: summary.source_url, distribution: { "@type": "DataDownload", encodingFormat: "application/json", contentUrl: summary.raw_result_url } },
        body: `<h1>${mdSpan(esc(named.find(g => g.key === snapshot.gateway)?.display || snapshot.gateway), snapshot.gateway)} benchmark run</h1>${disclosureHtml}<dl class="record-facts"><dt>Measured</dt><dd>${timeHtml(snapshot.measured_at)}</dd><dt>Recorded build</dt><dd>${buildHtml(snapshot.build, { fromSource: builtFromSource(snapshot.gateway) })}</dd><dt>Hardware</dt><dd>${esc(snapshot.hardware ?? "Not recorded")}</dd><dt>Architecture</dt><dd>${esc(snapshot.arch ?? "Not recorded")}</dd></dl>${keptBase ? `<p>The rig could not measure these cells in this run, so the board keeps the earlier run's readings: ${esc(keptBase.map(c => c.replace(">", " → ")).join(", "))}.</p>` : ""}<p>SHA-256 of exact raw JSON bytes: <code>${sha256}</code>.</p><p><a href="${summary.raw_result_url}">Full immutable raw result, all protocol cells and samples</a> · <a href="/api/v1/benchmarks/${id}">Run metadata JSON</a> · <a href="/gateways/${snapshot.gateway}">Current gateway evidence</a></p>${item.review ? `<h2>Publication correction</h2><p>${esc(item.review.reason)}</p><p><a href="${esc(item.review.evidence)}">Validation evidence</a></p>` : ""}${runProofSectionsHtml(snapshot)}<h2>Recorded metric definitions</h2><dl class="recorded-definitions">${Object.entries(snapshot.definitions || {}).map(([k,v]) => `<dt><code>${esc(k)}</code></dt><dd>${proseHtml(v)}</dd>`).join("")}</dl><h2>Instrument provenance</h2>${factsHtml(snapshot.rig ?? null)}${"gateway_provenance" in snapshot ? `<h2>Gateway build receipt</h2><p>Copied verbatim by the engine from the source build's receipt.</p>${factsHtml(snapshot.gateway_provenance)}` : ""}<p>The exact recorded JSON is in the <a href="${summary.raw_result_url}">full immutable raw result</a>.</p>`,
      }));
      item.gateway_family = familyOf(snapshot.gateway);
      item.engine = snapshot.rig?.engine?.commit ?? null;
      item.projector = projector;
      item.configuration_sha256 = snapshot.config ? hash(JSON.stringify(snapshot.config)) : null;
      item.disposition = KEPT_AS[/^results\/([^/]+)\//.exec(relative(root, resolve(root, file)))?.[1]] ?? 'recorded';
      item.evidence_available = true;
      const records = historicalMeasurements(snapshot, item);
      item.available_metrics = [...new Set(records.flatMap(m => Object.keys(m.metrics)))].sort();
      item.measurements_url = `${ORIGIN}/api/v1/runs/${id}/measurements`;
      item.source_url = summary.source_url; item.raw_result_url = summary.raw_result_url;
      const bundle = compactRecords(records);
      json(`/_publication/history/runs/${id}.json`, bundle);
      retain(`history/${projector}/runs/${id}`, bundle);
      archives.push(item); byHash.set(sha256, item);
    }
    if (current && selectedFiles.has(basename(file))) byFile.set(basename(file), { ...item, snapshot });
  }
  const dir = join(root, "results/snapshots");
  if (existsSync(dir)) for (const file of readdirSync(dir).filter(f => f.endsWith(".json")).sort()) archive(file, readFileSync(join(dir, file)), true);
  // Preserve earlier bytes even when a timestamped file was corrected or removed.
  // CI fetches full history. A source archive without .git can still build its
  // supplied snapshots, but cannot pretend to have a historical inventory.
  if (history) {
    const shallow = git(root, ["rev-parse", "--is-shallow-repository"]).toString().trim();
    if (shallow === "true") throw new Error("Fetch full Git history before publishing immutable runs");
    const objects = git(root, ["rev-list", "--objects", "HEAD", "--", "results/snapshots", "results/partial", "results/invalid", "results/evidence", "results/diagnostics"]).toString().split("\n");
    for (const line of objects) {
      const [oid, ...parts] = line.split(" "); const path = parts.join(" ");
      if (/^results\/(snapshots|partial|invalid|evidence|diagnostics)\/.+\.json$/.test(path)) { const bytes = git(root, ["cat-file", "blob", oid]); try { archive(path, bytes); } catch (e) { if (!(e instanceof SyntaxError)) throw e; } }
    }
  }
  // Archive every retained raw matrix, including partial/invalid evidence, recursively.
  function inventory(directory) {
    if (!existsSync(directory)) return;
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      const file = join(directory, entry.name);
      if (entry.isDirectory()) inventory(file);
      else if (entry.name.endsWith('.json')) {
        const bytes = readFileSync(file);
        try { archive(file, bytes); } catch (e) { if (!(e instanceof SyntaxError)) throw e; }
      }
    }
  }
  for (const area of ['archive', 'partial', 'invalid', 'evidence', 'diagnostics', 'mutants']) inventory(join(root, 'results', area));
  const historyDir = join(root, 'results/history');
  if (existsSync(historyDir)) for (const file of readdirSync(historyDir).filter(f => f.endsWith('.jsonl'))) {
    for (const line of readFileSync(join(historyDir,file),'utf8').split('\n').filter(Boolean)) {
      // A metadata-only line is withdrawn by the SHA-256 of its exact bytes, the same way a raw run is.
      if (withdrawn[hash(line)]) continue;
      const record = JSON.parse(line), gateway = record.gateway || file.replace(/\.jsonl$/, '');
      const measured = record.measured_at || record.timestamp || record.at || null;
      if (archives.some(r => r.gateway_id === gateway && measured && r.measured_at === measured && r.build === (record.build ?? null))) continue;
      // Its run was withdrawn, so its metadata is too, though nothing lists the line itself.
      if (measured && withdrawnReadings.has(reading(gateway, measured, record.build))) continue;
      const id = `record-${hash(line)}`;
      if (archives.some(r => r.id === id)) continue;
      json(`/api/v1/history-records/${id}.json`, record);
      archives.push({ id, gateway_id: gateway, gateway_family: familyOf(gateway), measured_at: measured, build: record.build ?? null, engine: null, evidence_available: false, disposition: 'metadata_only', available_metrics: [], source_url: `${ORIGIN}/api/v1/history-records/${id}.json` });
    }
  }
  archives.sort((a,b) => (b.measured_at || "").localeCompare(a.measured_at || "") || a.id.localeCompare(b.id));
  // An archived gateway whose every run is withdrawn has no history page to link.
  for (const g of data.archived_gateways || []) if (!archives.some(r => r.gateway_family === familyOf(g.key))) g.has_history = false;
  const catalogId = `catalog-${hash(JSON.stringify({storage_version:2,archives, selection:data.gateways.map(g=>({key:g.key,snapshot_file:g.snapshot_file,matrix:g.matrix}))}))}`;
  const catalog = { catalog_id: catalogId, projector, runs: archives, shards: {} };
  const retainShard = (key,value) => {
    const content=JSON.stringify(value), storageKey=`history/shards/${hash(content)}`;
    catalog.shards[key]=storageKey; retain(storageKey,content);
  };
  for (const family of new Set(archives.map(r => r.gateway_family))) {
    const records = archives.filter(r => r.gateway_family === family).flatMap(r => r.evidence_available ? expandHistorical(JSON.parse(readFileSync(join(out, `_publication/history/runs/${r.id}.json`), "utf8"))) : []);
    for (const gateway of data.gateways.filter(g => familyOf(g.key) === family)) {
      gateway.history_family = family;
      gateway.history_trends = currentTrends(records, projectMeasurements(gateway, byFile).map(m => records.find(r => r.measurement_id === m.measurement_id) || m), archives);
    }
    const q={ingress:'openai',egress:'openai',metric:'added_latency_p99_us'};
    const familyRuns=archives.filter(r=>r.gateway_family===family);
    const readings=new Map(historyPoints(records,q,familyRuns).map(p=>[p.run_id,p]));
    const historyPage={catalog_id:catalogId,total:familyRuns.length,metrics:[...new Set(['throughput_rps',...records.flatMap(m=>Object.keys(m.metrics))])].sort(),points:familyRuns.slice(0,20).map(r=>({...readings.get(r.id),run_id:r.id,gateway_id:r.gateway_id,gateway_build:r.build,measured_at:r.measured_at,engine:r.engine,value:readings.get(r.id)?.value ?? null,state:readings.get(r.id)?.state || (r.evidence_available?'not_measured':'evidence_unavailable'),provenance:readings.get(r.id)?.provenance || {run_url:r.source_url}})),next:familyRuns.length>20?`${ORIGIN}/gateways/${family}/history?offset=20&catalog=${catalogId}`:null};
    deferredHistoryPages.push(() => {
      const entries=placements.get(`${family}/openai--openai`) || [];
      historyPage.points=historyPage.points.map(p=>({...p,placements:entries.filter(e=>e.run_id===p.run_id && e.metric===q.metric)}));
      historyPage.summary=historySummary(records,familyRuns,entries);
      const display=familyName(family);
      page(`/gateways/${family}/history`,renderArticle(template,{path:`/gateways/${family}/history`,title:`${display} benchmark history`,body:historyArticle(family,historyPage,q,[],display,data.gateways.some(g=>g.key===family))}));
    });
    for (const ingress of INGRESS_PROTOCOLS) for (const egress of PROTOCOLS) {
      const bundle=compactRecords(records.filter(m=>m.test.ingress_protocol===ingress && m.test.upstream_protocol===egress));
      const key=`families/${family}/${ingress}--${egress}`;
      json(`/_publication/history/${key}.json`,bundle);
      if (bundle.measurements.length) retainShard(key,bundle);
    }
  }
  let measurements = data.gateways.flatMap(g => projectMeasurements(g, byFile));
  const dates = measurements.map(m => m.measured_at).filter(Boolean).sort();
  const evidence = { active_field: data.active_field ?? null, schema_version: "1.0", collection_kind: "independent_gateway_runs", measurements, disclosure: DISCLOSURE, comparison_policy: POLICY };
  const datasetId = `dataset-${hash(JSON.stringify(evidence))}`;
  measurements = measurements.map(m => ({ ...m, ...freshness(m.measured_at, data.generated_at, publishedAt) }));
  const publication = {
    ...evidence, measurements, dataset_id: datasetId, generated_at: data.generated_at, published_at: publishedAt,
    measured_range: { earliest: dates[0] || null, latest: dates.at(-1) || null },
    metadata_as_of: data.gateways.map(g => g.stars_as_of).filter(Boolean).sort().at(-1) || null,
    license: DATA_LICENSE, publication_time_scope: "Release timestamp recorded when publishing begins; not the first historical publication of these measurements.", archive_history_included: history,
    source_url: `${ORIGIN}/gateways`, immutable_url: `${ORIGIN}/api/v1/benchmarks/${datasetId}`,
    gateways: data.gateways.map(g => ({ id: g.key, name: g.display, url: `${ORIGIN}/gateways/${g.key}`, json_url: `${ORIGIN}/api/v1/gateways/${g.key}`, current_metadata: { stars: g.stars ?? null, stars_as_of: g.stars_as_of ?? null, first_commit: g.first_commit ?? null } })),
    metrics: [...new Set(["throughput_rps", ...measurements.flatMap(m => Object.keys(m.metrics))])].sort(),
  };
  json(`/api/v1/benchmarks/${datasetId}.json`, { ...evidence, dataset_id: datasetId });
  json("/api/v1/benchmarks/latest.json", publication);
  json("/_publication/records.json", publication);
  const definitionCatalog = { schema_version: "1.0", dataset_id: datasetId, definitions: compactRecords(measurements).definitions };
  json("/api/v1/definitions.json", definitionCatalog);
  json(`/api/v1/definitions/${datasetId}.json`, definitionCatalog);
  json("/_publication/runs.json", archives.map(r => ({ ...r, gateway_family: r.gateway_family, raw_result_url: r.raw_result_url ?? null, source_url: r.source_url })));
  const fields = [];
  function retainField(collection, name, published) {
    // A short reader-facing name for placements: the month(s) the field was measured, or "Current field".
    const months = [collection.measured_range?.earliest, collection.measured_range?.latest].filter(Boolean).map(iso => formatTimestamp(String(iso).slice(0, 10))?.replace(/^\d+ /, '')).filter(Boolean);
    const fieldLabel = name === 'Current field' ? 'Current field' : months.length ? `${[...new Set(months)].join('–')} field` : name;
    const selected = collection.measurements.map(m => ({ gateway_id: m.gateway_id, measurement_id: m.measurement_id, run_id: m.run_id, ingress: m.test.ingress_protocol, egress: m.test.upstream_protocol }));
    const manifest = { schema_version: '1.0', dataset_id: collection.dataset_id, roster: [...new Set(collection.gateways?.map(g=>g.id) || collection.measurements.map(m=>m.gateway_id))].sort(), selected_measurements: selected, comparison_policy: collection.comparison_policy, measured_range: collection.measured_range ?? null };
    const id = `field-${hash(JSON.stringify(manifest))}`;
    json(`/api/v1/fields/${id}.json`, { ...manifest, field_id: id });
    retain(`fields/${id}`,{ ...manifest, field_id: id });
    retain(`field-evidence/${id}`, { dataset_id: collection.dataset_id, gateways: collection.gateways ?? null, measurements: collection.measurements.map(m => {
      const {generated_at,published_at,age,age_days,age_as_of,...record}=m; return record;
    }) });
    const metrics=[...new Set(['throughput_rps',...collection.measurements.flatMap(m=>Object.keys(m.metrics))])].filter(metricDirection);
    for (const ingress of INGRESS_PROTOCOLS) for (const egress of PROTOCOLS) for (const metric of metrics) {
      for (const bound of metric==='throughput_rps' ? ['1','5','10','50','100','none'] : [undefined]) {
        const ranking=fieldRankings(collection,{ingress,egress,metric,bound});
        for (const group of ranking.groups) for (const row of group.rankings) {
          const key=`${familyOf(row.gateway_id)}/${ingress}--${egress}`;
          if(!placements.has(key)) placements.set(key,[]);
          placements.get(key).push({...row,metric,bound:bound??null,field_id:id,field_name:name,field_label:fieldLabel,eligible:group.eligible,rostered:ranking.rostered,group:group.group});
        }
      }
    }
    const fieldLink={field_id:id,dataset_id:collection.dataset_id,name,published_at:published,url:`${ORIGIN}/api/v1/fields/${id}`};
    retain(`field-index/${id}`, fieldLink);
    if (published) {
      const releaseId=`release-${hash(JSON.stringify(fieldLink))}`;
      retain(`releases/${published}/${releaseId}`,{...fieldLink,release_id:releaseId});
    }
    json(`/_publication/history/fields/${id}.json`, collection);
    if (!fields.some(f => f.field_id === id)) fields.push({ field_id: id, dataset_id: collection.dataset_id, name, published_at: published, url: `${ORIGIN}/api/v1/fields/${id}` });
  }
  const baselines = join(root, 'results/baselines');
  if (existsSync(baselines)) for (const name of readdirSync(baselines)) {
    const file = join(baselines,name,'collection.json.gz');
    if (existsSync(file)) {
      const old = JSON.parse(gunzipSync(readFileSync(file)));
      // The field id is a hash of what is left, so a field that lost a run is a new field; the store refuses the old one.
      const all = old.measurements, measuredBy = rows => new Set(rows.map(m => m.gateway_id));
      old.measurements = all.filter(m => !withdrawn[String(m.run_id).slice(-64)]);
      if (!old.measurements.length) continue;
      if (old.measurements.length < all.length) {
        const had = measuredBy(all), has = measuredBy(old.measurements), at = old.measurements.map(m => m.measured_at).filter(Boolean).sort();
        old.gateways = old.gateways?.filter(g => has.has(g.id) || !had.has(g.id));
        old.measured_range = { earliest: at[0] ?? null, latest: at.at(-1) ?? null };
      }
      retainField(old,name,old.published_at);
      for (const gateway of data.gateways) for (const trend of Object.values(gateway.history_trends || {})) {
        const movement = rankChanges(old,publication,{ingress:trend.ingress,egress:trend.egress,metric:trend.metric,bound:trend.bound})[gateway.key];
        if (movement?.previous_run_id === trend.previous_run_id) trend.rank_change = movement;
      }
    }
  }
  retainField(publication, 'Current field', publishedAt);
  for (const family of new Set(archives.map(r=>r.gateway_family))) for (const ingress of INGRESS_PROTOCOLS) for (const egress of PROTOCOLS) {
    const key=`${family}/${ingress}--${egress}`, rows=placements.get(key)||[];
    json(`/_publication/history/placements/${key}.json`,rows);
    if (rows.length) retainShard(`placements/${key}`,rows);
  }
  json('/_publication/history/catalog.json', catalog);
  retain(`history/catalogs/${catalogId}`,catalog);
  for (const render of deferredHistoryPages) render();
  json('/_publication/history/fields.json', fields);
  json('/api/v1/releases.json', { schema_version: '1.0', releases: fields });
  json("/api/v1/summary.json", compactSummary(publication));
  json("/api/v1/gateways.json", { schema_version: "1.0", gateways: publication.gateways, disclosure: DISCLOSURE });
  const featuresApi = {
    schema_version: "1.0",
    generated_at: data.generated_at,
    catalog: data.features_catalog ?? null,
    gateways: data.gateways.map(g => ({
      id: g.key,
      name: g.display,
      lang: g.lang,
      version: g.version ?? null,
      verified_version: g.features?.verified_version ?? g.version ?? null,
      verified_pin: g.features?.verified_pin ?? null,
      org: g.org ?? null,
      capabilities: g.capabilities ?? {},
      features_file: g.features?.file_path ? `https://github.com/GetBusbar/benchmarking/blob/main/${g.features.file_path}` : null,
    })),
    archived_gateways: (data.archived_gateways || []).map(g => ({
      id: g.key,
      name: g.display,
      lang: g.lang,
      version: g.version ?? null,
      archived_at: g.archived_at ?? null,
      reason: g.reason ?? null,
      engine_commit: g.engine_commit ?? null,
      verified_version: g.features?.verified_version ?? g.version ?? null,
      verified_pin: g.features?.verified_pin ?? null,
      org: g.org ?? null,
      capabilities: g.capabilities ?? {},
      features_file: g.features?.file_path ? `https://github.com/GetBusbar/benchmarking/blob/main/${g.features.file_path}` : null,
    })),
    disclosure: DISCLOSURE,
  };
  json("/api/v1/features.json", featuresApi);
  json("/api/v1/index.json", { schema_version: "1.0", retrieval: retrievalGuide(Buffer.byteLength(JSON.stringify(publication) + "\n")), links: { features: `${ORIGIN}/api/v1/features`, history: `${ORIGIN}/api/v1/history?family=busbar`, fields: `${ORIGIN}/api/v1/fields`, releases: `${ORIGIN}/api/v1/releases`, runs: `${ORIGIN}/api/v1/runs`, definitions: `${ORIGIN}/api/v1/definitions`, summary: `${ORIGIN}/api/v1/summary`, gateways: `${ORIGIN}/api/v1/gateways`, latest: publication.source_url.replace("/gateways", "/api/v1/benchmarks/latest"), measurements: `${ORIGIN}/api/v1/measurements`, comparisons: `${ORIGIN}/api/v1/compare`, methodology: `${ORIGIN}/api/v1/methodology`, schema: `${ORIGIN}/api/v1/schema`, openapi: `${ORIGIN}/openapi.json` }, comparison_policy: POLICY, disclosure: DISCLOSURE });
  json("/api/v1/schema/index.json", schemaIndex());
  json("/api/v1/schema/measurement.json", measurementSchema());
  json("/openapi.json", openapi({ field: fields[0]?.field_id, run: archives.find(r => r.gateway_id === "busbar")?.id || archives[0]?.id, dataset: datasetId, review: reviewNames[0]?.replace(/\.json$/, "") }));
  json("/data.json", data);
  const dashboardRoutes = [
    "/",
    "/gateways",
    "/features",
    "/method",
    "/llm/throughput",
    "/llm/frontier",
    "/llm/streaming",
    "/llm/memory",
    "/llm/protocols",
    "/llm/charts",
    ...["features", "memory", "performance", "frontier", "streaming", "matrix", "charts", "method"].map(v => `/gateways/${v}`),
  ];
  for (const path of dashboardRoutes) page(path, renderDashboard(template, data, path, publication));
  // Rich machine-readable Markdown twin for /features.md (and /gateways/features.md) with full
  // version-pinned capability matrix, org presence, and evidence links (zero JS required).
  if (data.features_catalog) {
    const flatFeats = data.features_catalog.groups.flatMap(gr => gr.features.map(f => ({ ...f, group: gr.label })));
    const statusMd = (s) => (s === "yes" ? "OSS yes" : s === "ee" ? "Paid/EE" : s === "no" ? "No" : "?");
    const matrixRows = (list) => list.map(g => {
      const cells = g.capabilities || {};
      const cols = flatFeats.map(f => statusMd(cells[f.id]?.status));
      return `| ${g.display} | \`${g.features?.verified_version || g.version || "n/a"}\` | ${g.org?.name || "n/a"} | ${cols.join(" | ")} |`;
    }).join("\n");
    const orgRows = [...data.gateways, ...(data.archived_gateways || [])].map(g =>
      `| ${g.display} | ${g.org?.name || "n/a"} | \`${g.features?.verified_pin || g.version || "n/a"}\` | ${g.org?.website || "n/a"} | ${g.repo || "n/a"} | ${g.org?.linkedin || "n/a"} |`
    ).join("\n");
    const featuresMd = [
      `# On the Bench: AI Gateway Capability Matrix & Organization Presence`,
      ``,
      `> Generated ${data.generated_at}. Machine-readable JSON: ${ORIGIN}/api/v1/features and ${ORIGIN}/data.json`,
      ``,
      `Legend: **OSS yes** = verified in tested OSS image/binary; **Paid/EE** = absent in OSS image, available in paid/Enterprise tier; **No** = absent in tested build; **?** = unverified.`,
      ``,
      `## Active Gateways (${data.gateways.length})`,
      ``,
      `| Gateway | Pinned Version | Backing Org | ${flatFeats.map(f => f.short || f.label).join(" | ")} |`,
      `| --- | --- | --- | ${flatFeats.map(() => "---").join(" | ")} |`,
      matrixRows(data.gateways),
      ``,
      `## Archived Gateways (${(data.archived_gateways || []).length})`,
      ``,
      `| Gateway | Pinned Version | Backing Org | ${flatFeats.map(f => f.short || f.label).join(" | ")} |`,
      `| --- | --- | --- | ${flatFeats.map(() => "---").join(" | ")} |`,
      matrixRows(data.archived_gateways || []),
      ``,
      `## Organization Presence & Exact Pinned Builds`,
      ``,
      `| Gateway | Backing Org | Verified Pin | Website | GitHub | LinkedIn |`,
      `| --- | --- | --- | --- | --- | --- |`,
      orgRows,
      ``,
      `## Evidence & Machine-Readable Endpoints`,
      ``,
      `- Full capability JSON: ${ORIGIN}/api/v1/features`,
      `- Full dashboard bundle: ${ORIGIN}/data.json`,
      `- Agent guide: ${ORIGIN}/llms.txt`,
      `- Methodology: ${ORIGIN}/method.md`,
      ``,
    ].join("\n");
    write("/features.md", featuresMd);
    write("/features.txt", featuresMd);
    write("/gateways/features.md", featuresMd);
    write("/gateways/features.txt", featuresMd);
  }
  json("/api/v1/methodology.json", { schema_version: "1.0", url: `${ORIGIN}/method`, markdown: readFileSync(join(out, "method.md"), "utf8"), definitions: data.definitions ?? {}, comparison_policy: POLICY, disclosure: DISCLOSURE });
  for (const g of data.gateways) {
    const records = measurements.filter(m => m.gateway_id === g.key);
    const histories = archives.filter(r => gatewayFamily(r.gateway_id) === gatewayFamily(g.key));
    page(`/gateways/${g.key}/evidence`, renderArticle(template, { path: `/gateways/${g.key}/evidence`, title: `${g.display} complete benchmark evidence`, body: gatewayArticle(g, records, histories, data.gateways, { full: true, fromSource: builtFromSource(g.key) }) }));
    json(`/api/v1/gateways/${g.key}.json`, { schema_version: "1.0", gateway: g, current_metadata: publication.gateways.find(item => item.id === g.key).current_metadata, metadata_scope: "gateway.stars and stars_as_of are legacy aliases of current_metadata, a dated repository snapshot, not stars at measurement time. Run statistics were not recorded.", measurements: records, history: histories, generated_at: data.generated_at, disclosure: DISCLOSURE });
    page(`/gateways/${g.key}`, renderArticle(template, { path: `/gateways/${g.key}`, title: `${g.display} benchmark measurements`, structured: { "@context": "https://schema.org", "@type": "Dataset", license: DATA_LICENSE, name: `${g.display} gateway measurements`, description: `${g.display} AI gateway overhead measured against a local mock upstream: added latency, throughput, streaming and memory across client and upstream protocol pairs.`, url: `${ORIGIN}/gateways/${g.key}`, creator: { "@type": "Organization", name: DISCLOSURE.operator, "@id": `${ORIGIN}/#organization` }, about: { "@type": "SoftwareApplication", name: g.display, url: g.repo }, distribution: { "@type": "DataDownload", encodingFormat: "application/json", contentUrl: `${ORIGIN}/api/v1/gateways/${g.key}` } }, body: gatewayArticle(g, records, histories, data.gateways, { fromSource: builtFromSource(g.key) }) }));
  }
  // Common comparison URLs cost only a static read, and are discoverable in the
  // sitemap. Both orders are useful: the ratio explicitly names its denominator.
  for (const a of data.gateways) for (const b of data.gateways) if (a.key !== b.key) {
    const comparison = compareMeasurements(measurements, { a: a.key, b: b.key });
    const pair = `${a.key}-vs-${b.key}`;
    json(`/api/v1/comparisons/${pair}.json`, comparison);
    page(`/gateways/compare/${pair}`, renderArticle(template, { path: `/gateways/compare/${pair}`, title: `${a.display} vs ${b.display}`, body: comparisonArticle(comparison, Object.fromEntries(data.gateways.map(g => [g.key, g.display]))) }));
  }
  // Archived gateways ledger page (linked from retired gateway pages and crawlers;
  // interactive views also reveal archived rows inline via the Show archived toggle).
  const archivedPolicy = data.archived_policy || "A gateway is moved to Archived Gateways when its upstream repository is archived on GitHub or has had no upstream commits for 365+ days.";
  page("/gateways/archived", renderArticle(template, {
    path: "/gateways/archived",
    title: "Archived gateways",
    body: `<h1>Archived gateways</h1>${disclosureHtml}<p id="archived-policy">${esc(archivedPolicy)}</p><div class="table-scroll"><table id="archived-table"><thead><tr><th>Gateway</th><th>Language</th><th>Version</th><th>Last run</th><th>Engine</th><th>Added latency (p50 / p99)</th><th>Throughput (≤10 ms / max)</th><th>Memory (RSS)</th><th>Served pairs</th><th>Reason</th><th>Evidence</th></tr></thead><tbody>${archivedRowsHtml(data)}</tbody></table></div>`,
  }));
  // Retired entrants retain independently addressable history and evidence.
  const archivedByKey = new Map((data.archived_gateways || []).map(g => [g.key, g]));
  for (const key of new Set(archives.map(r => r.gateway_id))) if (!data.gateways.some(g => g.key === key)) {
    const histories = archives.filter(r => r.gateway_id === key);
    const arch = archivedByKey.get(key);
    const reasonHtml = arch ? `<p><strong>Archived (${esc(arch.archived_at)}):</strong> ${esc(arch.reason)} See <a href="/gateways/archived">Archived gateways</a>.</p>` : `<p>This gateway is not on the current board.</p>`;
    page(`/gateways/${key}`, renderArticle(template, { path: `/gateways/${key}`, title: `${arch?.display || key} historical benchmarks`, body: `<h1>${esc(arch?.display || key)} historical benchmarks</h1>${disclosureHtml}${reasonHtml}<ul>${histories.map(r => `<li><a href="${esc(r.source_url || `/gateways/runs/${r.id}`)}">${timeHtml(r.measured_at, "Date not recorded")} — ${buildHtml(r.build)}</a></li>`).join("")}</ul>` }));
    json(`/api/v1/gateways/${key}.json`, { schema_version: "1.0", gateway: { key, current: false, archived: Boolean(arch), ...(arch ? { archived_at: arch.archived_at, reason: arch.reason, last_engine_commit: arch.engine_commit } : {}) }, measurements: [], history: histories, disclosure: DISCLOSURE });
  }
  page("/gateways/data", renderArticle(template, { path: "/gateways/data", title: "Benchmark data and API", structured: { "@context": "https://schema.org", "@type": "DataCatalog", license: DATA_LICENSE, name: "On the Bench published gateway evidence", url: `${ORIGIN}/gateways/data`, creator: { "@type": "Organization", name: DISCLOSURE.operator }, dataset: publication.gateways.map(g => ({ "@type": "Dataset", license: DATA_LICENSE, name: g.name + " measurements", url: g.url, distribution: { "@type": "DataDownload", encodingFormat: "application/json", contentUrl: g.json_url } })) }, body: dataArticle(publication) }));
  const historyFamilies = [...new Set(archives.map(r => r.gateway_family))].sort();
  const historyDirectory = historyFamilies.map(family => {
    const runs = archives.filter(r => r.gateway_family === family);
    const dates = runs.map(r => r.measured_at).filter(Boolean).sort();
    const name = familyName(family);
    const engines = [...new Set(runs.map(r => r.engine).filter(Boolean).reverse())]; // runs are newest first
    return `<tr><td data-label="Gateway"><a href="/gateways/${encodeURIComponent(family)}/history">${esc(name)}</a></td><td data-label="Runs">${runs.length}</td><td data-label="First run">${timeHtml(dates[0]?.slice(0, 10))}</td><td data-label="Latest run">${timeHtml(dates.at(-1)?.slice(0, 10))}</td><td class="nw" data-label="Engines">${engines.map(e => `<code title="${esc(e)}">${esc(e.slice(0, 7))}</code>`).join(' → ') || 'Not recorded'}</td><td data-label="History"><a href="/gateways/${encodeURIComponent(family)}/history">View history →</a></td></tr>`;
  }).join("");
  page("/gateways/runs", renderArticle(template, { path: "/gateways/runs", title: "Gateway history", body: `<h1>Gateway history</h1><p>Each gateway's published runs: the August 2026 field and the current field. Open a gateway for its readings side by side, changes and original evidence. All tested versions of a gateway are grouped together.</p><div class="table-scroll"><table class="history-runs"><thead><tr><th>Gateway</th><th>Runs</th><th>First run</th><th>Latest run</th><th>Engines</th><th>History</th></tr></thead><tbody>${historyDirectory}</tbody></table></div><p><a href="/api/v1/runs">Machine-readable run catalog</a></p>` }));
  write("/gateways/data.csv", compactCsv(measurements, measurements, datasetId));
  const index = `# On the Bench\n\n> Reproducible AI gateway measurements. Operated by the Busbar team, also an entrant.\n\nPublication generated ${data.generated_at}; newest measurement ${dates.at(-1) || "not recorded"}. Independent runs, not one simultaneous field experiment.\n\n## Resources\n\n- [Gateway roster](${ORIGIN}/gateways)\n- [Capability matrix & org presence (Markdown)](${ORIGIN}/features.md)\n- [Capability matrix & org presence (JSON)](${ORIGIN}/api/v1/features)\n- [Full dashboard bundle (JSON)](${ORIGIN}/data.json)\n- [LLM throughput results (Markdown)](${ORIGIN}/llm/throughput.md)\n- [Data and API documentation](${ORIGIN}/gateways/data)\n- [Dataset reuse license](${ORIGIN}/gateways/license)\n- [Compact summary (start here)](${ORIGIN}/api/v1/summary)\n- [Gateway catalog](${ORIGIN}/api/v1/gateways)\n- [API discovery](${ORIGIN}/api/v1)\n- [Latest dataset (large; prefer summary or paginated measurements)](${ORIGIN}/api/v1/benchmarks/latest)\n- [Methodology](${ORIGIN}/method.md)\n- [Historical runs](${ORIGIN}/gateways/runs)\n- [OpenAPI](${ORIGIN}/openapi.json)\n\n## Gateways\n\n${publication.gateways.map(g => `- [${g.name}](${g.url}.md)`).join("\n")}\n\n## Retrieval alternatives\n\nMarkdown pages also have text/plain .txt twins. Use the HTML URL without .md if your tool rejects text/markdown.\n\n- [Compact CSV](${ORIGIN}/gateways/data.csv)\n- [Schema index](${ORIGIN}/api/v1/schema)\n\n## Example workflow\n\nCompare Busbar and Bifrost: read the gateway catalog, then [compare OpenAI to OpenAI p99 added latency](${ORIGIN}/api/v1/compare?a=busbar&b=bifrost&ingress=openai&egress=openai&metric=added_latency_p99_us). Inspect comparability.status before reporting a ratio; read measured_at, definitions, and provenance.run_url. Cite both runs and methodology with the numbers and caveats.\n\n## Agent guidance\n\n- The dashboard uses representative cells that can differ between gateways; do not rank those rows as like-for-like.\n- Choose explicit ingress and egress (upstream) protocols in /api/v1/measurements and /api/v1/compare.\n- Measurement pages are capped at 1 MiB of UTF-8 JSON. Always follow next until null, even when fewer than limit rows are returned. Use gateway, ingress, egress and metric filters to narrow retrieval.\n- Inspect comparability.status: only comparable supports a ratio. Missing evidence is not proof of comparability.\n- Distinguish measured_at from generated_at and published_at (unknown when null). Age is relative to age_as_of, not retrieval time. current_metadata contains dated repository statistics, not run-time statistics.\n- Never treat null, unavailable, or below-resolution values as zero.\n- Cite provenance.run_url with gateway_build, measured_at, the protocol pair, metric definition, and methodology. Verify raw_result_url against raw_sha256 when checking evidence.\n- [Measurement JSON Schema](${ORIGIN}/api/v1/schema/measurement.json)\n\n## Interpretation\n\n${POLICY.description}\n`;
  write("/llms.txt", index);
  write("/llms-full.txt", semanticGuide(publication));
  const licenseText = readFileSync(join(root, "DATA-LICENSE.md"), "utf8");
  page("/gateways/license", renderArticle(template, { path: "/gateways/license", title: "Dataset reuse and attribution", body: `<h1>Dataset reuse and attribution</h1>${licenseText.split(/\n\n/).filter(block => !block.startsWith("# ")).map(block => `<p>${esc(block).replace(/\*\*(.*?)\*\*/g, "<strong>$1</strong>")}</p>`).join("")}<p><a href="${DATA_LICENSE}">CC BY 4.0</a> · <a href="${DATA_LICENSE}legalcode">Legal terms</a></p>` }));
  write("/DATA-LICENSE.md", licenseText);
  write("/robots.txt", `User-agent: *\nAllow: /\nDisallow: /_publication/\nSitemap: ${ORIGIN}/sitemap.xml\n`);
  // RFC 9116 (Expires under a year). Expires is tied to the publication time so a stale build cannot advertise a live contact forever.
  const securityExpires = new Date(Date.parse(data.generated_at) + 360 * 864e5).toISOString().replace(/\.\d{3}Z$/, "Z");
  write("/.well-known/security.txt", `Contact: https://github.com/GetBusbar/benchmarking/security/advisories/new\nExpires: ${securityExpires}\nPreferred-Languages: en\nCanonical: ${ORIGIN}/.well-known/security.txt\nPolicy: https://github.com/GetBusbar/benchmarking/security/policy\n`);
  write("/humans.txt", `/* TEAM */\nOperator: Busbar team (also a benchmark entrant)\nSite: https://getbusbar.com\nGitHub: https://github.com/GetBusbar\n\n/* SITE */\nSource: https://github.com/GetBusbar/benchmarking\nData license: CC BY 4.0 (${ORIGIN}/gateways/license)\nMethodology: ${ORIGIN}/gateways/method\nAgent guide: ${ORIGIN}/llms.txt\nPublished: ${data.generated_at}\n`);
  // No lastmod is preferable to an invented timestamp on every metadata refresh.
  write("/sitemap.xml", `<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${routes.map(r => `<url><loc>${ORIGIN}${esc(r.path)}</loc></url>`).join("")}</urlset>\n`);
  write("/404.html", renderArticle(template, { path: "/404", title: "Page not found", body: '<h1>Page not found</h1><p><a href="/gateways">Browse published gateway benchmarks</a>.</p>' }));
  json("/_publication/routes.json", routes);
  appendFileSync(retentionPath, "]\n");
  console.log(`publish: ${data.gateways.length} gateways, ${measurements.length} cells, ${archives.length} immutable runs, ${routes.length} HTML pages -> ${out}`);
  return { publication, routes, archives };
}
if (existsSync(process.argv[1] ?? "") && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))) {
  build({ root: process.argv[2] || resolve(HERE, ".."), out: process.argv[3] || join(HERE, "dist"), history: !process.argv.includes("--no-history") });
}
