// SPDX-License-Identifier: Apache-2.0
import { projectMeasurements, compareMeasurements, compactRecords, INGRESS_PROTOCOLS, PROTOCOLS } from './public-data.mjs';
import { DEFAULT_BOUND_MS } from './seal.mjs';
const DEFAULT_BOUND_TOKEN = DEFAULT_BOUND_MS == null ? 'none' : String(DEFAULT_BOUND_MS);
const resolveBoundMs = b => (b == null || b === '' ? DEFAULT_BOUND_MS : b === 'none' ? null : Number(b));
import { sealMatrixCellsInPlace } from './seal-matrix.mjs';
import { applyRunReview } from './run-reviews.mjs';
import { esc, mdSpan, metricLabel, stateLabel, numberHtml, timeHtml, formatTimestamp } from './render.mjs';
export const PROJECTOR = 'historical-matrix-v1';
export function expandHistorical(bundle) {
  return bundle.measurements.map(m => ({...m,test:{...m.test,definitions:Object.fromEntries(Object.entries(m.test.definition_ids || {}).map(([k,id])=>[k,bundle.definitions[id]]))},metrics:Object.fromEntries(Object.entries(m.metrics).map(([k,v])=>[k,{...v,definition:bundle.definitions[v.definition_id] ?? null}]))}));
}
export function historicalMeasurements(snapshot, run) {
  if (!snapshot.matrix) return [];
  const matrix = structuredClone(applyRunReview(snapshot, run.review).matrix);
  if (!matrix.upstreams && matrix.cells) matrix.upstreams = { [matrix.upstream_shape || 'openai']: { cells: matrix.cells } };
  matrix.measured_at ??= snapshot.measured_at;
  matrix.build ??= snapshot.build;
  sealMatrixCellsInPlace(matrix);
  return projectMeasurements({ key: snapshot.gateway, matrix, snapshot_file: run.id }, new Map([[run.id, { ...run, snapshot }]])).map(m => ({ ...m, test: { ...m.test, configuration_sha256: run.configuration_sha256 ?? null } }));
}
export function compareRuns(left, right, metric, bound) {
  const result = compareMeasurements([{ ...left, gateway_id: 'earlier' }, { ...right, gateway_id: 'later' }], {
    a: 'earlier', b: 'later', ingress: left.test.ingress_protocol, egress: left.test.upstream_protocol, metric, bound,
  });
  const a = left.test.configuration_sha256, b = right.test.configuration_sha256;
  if (!a || !b || a !== b) {
    result.comparability.reasons.push(!a || !b ? 'missing_configuration_identity' : 'different_configuration_identity');
    if (a && b) result.comparability.status = 'incomparable';
    else if (result.comparability.status !== 'incomparable') result.comparability.status = 'insufficient_evidence';
    result.results.gateway_b_over_a = null;
  }
  return result;
}
export const TREND_TOLERANCE_PERCENT = 5;
export function trendIndicator(before, after, direction, comparable = true) {
  const base = { tolerance_percent: TREND_TOLERANCE_PERCENT, change_percent: null };
  if (!comparable || !direction || !Number.isFinite(before) || !Number.isFinite(after) || before < 0 || after < 0)
    return { ...base, state: 'not_comparable', symbol: '·', label: 'Not comparable' };
  if (before === 0 && after !== 0) return { ...base, state: 'not_comparable', symbol: '·', label: 'No percentage baseline' };
  const change = before === 0 ? 0 : (after-before)/before*100;
  if (Math.abs(after-before) <= Math.abs(before)*0.05 + Number.EPSILON*Math.max(before,after,1))
    return { ...base, change_percent: change, state: 'flat', symbol: '—', label: 'Roughly unchanged' };
  const improved = direction === 'higher' ? after > before : after < before;
  return { ...base, change_percent: change, state: improved ? 'improved' : 'regressed', symbol: improved ? '↑' : '↓', label: improved ? 'Improved' : 'Regressed' };
}
export function metricDirection(metric) {
  if (['throughput_rps','streams_sustained','streams_sustained_fps','rps_per_dollar','rps_per_cpu_second'].includes(metric)) return 'higher';
  if (/latency|ttft|gap|_rss_(?:hwm_)?mib$|cost_per_|cpu_us|growth_rate/.test(metric)) return 'lower';
  return null; // Do not invent a desirable direction for categorical or unknown metrics.
}
// Memory growth ranks, but has no percentage trend: a steady process reads about zero, on either side of it,
// so 0.01 to 0.02 MiB/min is noise and not "+100%".
const trendDirection = metric => /growth_rate/.test(metric) ? null : metricDirection(metric);
// The image digest is evidence, not a label: show the tag, keep the full reference on hover and in the raw JSON.
const buildHtml = b => !b ? 'Not recorded' : b.includes('@sha256:') ? mdSpan(`<span class="build-ref" title="${esc(b)}">${esc(b.split('@')[0])}</span>`, b) : esc(b);
// HTML wording only. The recorded label stays in the JSON and the Markdown twin: 'Engine changed' is set when the
// harness commit differs (the gateway build may be identical), so the page says exactly that.
const TREND_LABELS = { 'Engine changed': 'Harness changed' };
const reasonText = r => r.replaceAll('_', ' ').replace(/\bsha256\b/g, 'SHA-256');
// Retained fields are named by their baseline directory, e.g. 2026-11-08-before-refresh.
const fieldName = n => { const m = /^(\d{4}-\d{2}-\d{2})-?(.*)$/.exec(n || ''); return m ? `field of ${formatTimestamp(m[1])}${m[2] ? `, ${m[2].replaceAll('-', ' ')}` : ''}` : (n || ''); };
const metricOptionLabel = m => { const b = /^(.*?) \((.*)\)$/.exec(m); return b ? `${metricLabel(b[1])}, ${b[2]}` : metricLabel(m); };
const fmtSignedPct = (v, digits = 1) => {
  const s = v.toFixed(digits);
  const zero = (0).toFixed(digits);
  return `${v > 0 ? '+' : ''}${s === `-${zero}` ? zero : s}%`;
};
const trendHtml = t => `<span class="history-trend trend-${t?.state || 'not_comparable'}">${esc(t?.symbol || '·')} ${TREND_LABELS[t?.label] ? mdSpan(esc(TREND_LABELS[t.label]), t.label) : esc(t?.label || 'No comparable predecessor')}${t?.change_percent == null ? '' : ` (${fmtSignedPct(t.change_percent, 2)})`}</span>${t?.reasons?.length ? `<small class="history-comparison-reasons">${t.reasons.map(r => mdSpan(esc(reasonText(r)), r.replaceAll('_', ' '))).join('; ')}</small>` : ''}`;
// Partial, invalid and experimental runs stay listed, but never stand in for a gateway's published reading.
// A run without a disposition predates the field and counts as recorded.
const isRecorded = run => (run.disposition ?? 'recorded') === 'recorded';
function recordedOnly(records, runs) {
  const excluded = new Set(runs.filter(r => !isRecorded(r)).map(r => r.id));
  return records.filter(m => !excluded.has(m.run_id));
}
export function historyPoints(records, q, runs = []) {
  const ordered = records.filter(m => m.test.ingress_protocol === q.ingress && m.test.upstream_protocol === q.egress).sort((a,b) => (Date.parse(a.measured_at)||0)-(Date.parse(b.measured_at)||0));
  const recorded = new Set(recordedOnly(ordered, runs));
  return ordered.map((m,index) => {
    const metric = q.metric === 'throughput_rps' ? m.frontier.find(f => f.bound_ms === resolveBoundMs(q.bound))?.rps : m.metrics[q.metric];
    const earlier = ordered.slice(0,index).reverse().filter(p => recorded.has(p));
    const previous = earlier.find(p => Number.isFinite(Date.parse(p.measured_at)) && Date.parse(p.measured_at) < Date.parse(m.measured_at) && compareRuns(p,m,q.metric,q.bound).comparability.status === 'comparable');
    const priorMetric = previous && (q.metric === 'throughput_rps' ? previous.frontier.find(f=>f.bound_ms === resolveBoundMs(q.bound))?.rps : previous.metrics[q.metric]);
    const trend = trendIndicator(priorMetric?.value,metric?.value,trendDirection(q.metric),!!previous);
    const latestEarlier = earlier.find(p => Date.parse(p.measured_at) < Date.parse(m.measured_at));
    const reasons = previous ? [] : latestEarlier ? compareRuns(latestEarlier,m,q.metric,q.bound).comparability.reasons : ['no_earlier_measurement'];
    if (!previous) trend.label = reasons.includes('different_harness_commit') ? 'Engine changed' : reasons.includes('no_earlier_measurement') ? 'First recorded run' : 'Comparison unavailable';
    return { trend: { ...trend, reasons, previous_run_id: previous?.run_id ?? null }, run_id: m.run_id, measurement_id: m.measurement_id, gateway_id: m.gateway_id, gateway_build: m.gateway_build, measured_at: m.measured_at,
      engine: m.test.harness_commit, metric: q.metric, value: metric?.value ?? null, state: metric?.state ?? 'not_measured', reason: metric?.reason ?? null,
      definition: metric?.definition ?? null, provenance: m.provenance };
  });
}
// Publish only supported changes for the current measurement; absent comparisons add no UI noise.
export function currentTrends(records, current, runs = []) {
  const trends = {};
  records = recordedOnly(records, runs);
  for (const m of current) {
    const earlier = records.filter(p => p.test.ingress_protocol === m.test.ingress_protocol && p.test.upstream_protocol === m.test.upstream_protocol && Date.parse(p.measured_at) < Date.parse(m.measured_at)).sort((a,b)=>Date.parse(b.measured_at)-Date.parse(a.measured_at));
    const queries = Object.keys(m.metrics).map(metric=>({metric})).concat(m.frontier.map(f=>({metric:'throughput_rps',bound:f.bound_ms == null ? 'none' : String(f.bound_ms)})));
    for (const q of queries) {
      const direction = trendDirection(q.metric);
      if (!direction) continue;
      const before = earlier.find(p=>compareRuns(p,m,q.metric,q.bound).comparability.status === 'comparable');
      if (!before) continue;
      const value = r => q.metric === 'throughput_rps' ? r.frontier.find(f=>f.bound_ms === (q.bound === 'none' ? null : Number(q.bound)))?.rps?.value : r.metrics[q.metric]?.value;
      const trend = trendIndicator(value(before),value(m),direction);
      if (trend.state === 'not_comparable') continue;
      const key = `${m.test.ingress_protocol}/${m.test.upstream_protocol}/${q.metric}${q.bound == null ? '' : '/' + q.bound}`;
      trends[key] = {...trend, previous_run_id:before.run_id,current_run_id:m.run_id,previous_measured_at:before.measured_at,metric:q.metric,ingress:m.test.ingress_protocol,egress:m.test.upstream_protocol,bound:q.bound};
    }
  }
  return trends;
}
// THE "THEN → NOW" SUMMARY. The published history keeps two runs per gateway: the August 2026 field run and the
// current field run. The summary puts the readings a reader actually compares side by side for the
// representative OpenAI → OpenAI cell, with the change, a ±5% flat band and the placement in each field. The
// two runs can be measured by different engines; the summary says so instead of hiding the change.
export const SUMMARY_READINGS = [
  { metric: 'added_latency_p50_us' }, { metric: 'added_latency_p99_us' },
  { metric: 'throughput_rps', bound: '1' }, { metric: 'throughput_rps', bound: '5' }, { metric: 'throughput_rps', bound: '10' }, { metric: 'throughput_rps', bound: 'none' },
  { metric: 'cpu_us_per_request' }, { metric: 'idle_rss_mib' }, { metric: 'peak_rss_mib' },
];
const readingOf = (m, q) => !m ? null : q.metric === 'throughput_rps'
  ? m.frontier?.find(f => f.bound_ms === (q.bound === 'none' ? null : Number(q.bound)))?.rps?.value ?? null
  : m.metrics?.[q.metric]?.value ?? null;
export const readingLabel = q => q.metric === 'throughput_rps' ? `Throughput, p99 ${q.bound === 'none' ? 'unbounded' : `≤ ${q.bound} ms`} (req/s)` : metricLabel(q.metric);
export function historySummary(records, runs, placements = [], ingress = 'openai', egress = 'openai') {
  const dated = runs.filter(r => r.evidence_available && r.measured_at && isRecorded(r)).sort((a, b) => a.measured_at.localeCompare(b.measured_at));
  if (!dated.length) return null;
  const first = dated[0], last = dated.length > 1 ? dated.at(-1) : null;
  const record = run => run && records.find(m => m.run_id === run.id && m.test.ingress_protocol === ingress && m.test.upstream_protocol === egress);
  const a = record(first), b = record(last);
  const place = (run, q) => { const p = run && placements.find(p => p.run_id === run.id && p.metric === q.metric && (p.bound ?? null) === (q.bound ?? null));
    return p ? { rank: p.rank, eligible: p.eligible, rostered: p.rostered, field_id: p.field_id, field: p.field_label || p.field_name } : null; };
  const side = run => run && { run_id: run.id, measured_at: run.measured_at, engine: run.engine ?? null, build: run.build ?? null, source_url: run.source_url ?? null };
  const readings = SUMMARY_READINGS.map(q => {
    const before = readingOf(a, q), after = readingOf(b, q);
    const t = last ? trendIndicator(before, after, trendDirection(q.metric)) : null;
    return { metric: q.metric, bound: q.bound ?? null, label: readingLabel(q), before, after,
      change_percent: t?.change_percent ?? null, trend: t && { state: t.state, symbol: t.symbol, label: t.label, tolerance_percent: t.tolerance_percent },
      rank_before: place(first, q), rank_after: place(last, q) };
  }).filter(r => r.before != null || r.after != null);
  return { ingress, egress, from: side(first), to: side(last), engine_changed: !!last && (first.engine ?? null) !== (last.engine ?? null), readings };
}
const monthOf = iso => { const t = formatTimestamp(String(iso || '').slice(0, 10)); return t ? t.replace(/^\d+ /, '') : 'Undated'; };
const shortSha = sha => sha ? `<code title="${esc(sha)}">${esc(sha.slice(0, 7))}</code>` : 'Not recorded';
const unitOf = metric => metric === 'throughput_rps' ? 'req/s' : /_mib_per_min$/.test(metric) ? 'MiB/min' : /_us$/.test(metric) ? 'µs' : /_mib$/.test(metric) ? 'MiB' : /_s$/.test(metric) ? 's' : '';
const valueHtml = (v, metric) => v == null ? '<span class="muted">n/a</span>' : `${numberHtml(v)}${unitOf(metric) ? ` <span class="unit">${esc(unitOf(metric))}</span>` : ''}`;
const placeHtml = p => p ? `<span title="${esc(`${p.rank} of ${p.eligible} eligible / ${p.rostered} rostered — ${p.field}`)}">${p.rank} of ${p.eligible}</span>` : '<span class="muted">—</span>';
const changeHtml = r => !r.trend ? '' : r.change_percent == null
  ? `<span class="history-trend trend-not_comparable" title="${esc(r.trend.label)}">·</span>`
  : `<span class="history-trend trend-${r.trend.state}" title="${esc(`${r.trend.label}; ±${r.trend.tolerance_percent}% counts as roughly unchanged`)}">${esc(r.trend.symbol)} ${fmtSignedPct(r.change_percent, 1)}</span>`;
export function summaryHtml(summary) {
  if (!summary) return '';
  const { from, to } = summary;
  const then = monthOf(from.measured_at), now = to ? monthOf(to.measured_at) : null;
  const note = !to ? `<p class="history-note">Only the ${esc(then)} run is published so far; the current field has not measured this gateway yet.</p>`
    : `<p class="history-note">${esc(summary.ingress)} → ${esc(summary.egress)} cell. ${summary.engine_changed ? `The engine changed between these runs (${shortSha(from.engine)} → ${shortSha(to.engine)}), so differences can include instrument changes, not only gateway changes. ` : ''}Changes within ±5% show as roughly unchanged (—); this is a display tolerance, not a statistical margin.</p>`;
  const head = to ? `<tr><th scope="col">Reading</th><th scope="col">${esc(then)}</th><th scope="col">${esc(now)}</th><th scope="col">Change</th><th scope="col">Rank ${esc(then)} → ${esc(now)}</th></tr>`
    : `<tr><th scope="col">Reading</th><th scope="col">${esc(then)}</th><th scope="col">Rank</th></tr>`;
  const rows = summary.readings.map(r => to
    ? `<tr><th scope="row" data-label="Reading">${esc(r.label)}</th><td data-label="${esc(then)}">${valueHtml(r.before, r.metric)}</td><td data-label="${esc(now)}">${valueHtml(r.after, r.metric)}</td><td data-label="Change">${changeHtml(r)}</td><td data-label="Rank">${placeHtml(r.rank_before)} → ${placeHtml(r.rank_after)}</td></tr>`
    : `<tr><th scope="row" data-label="Reading">${esc(r.label)}</th><td data-label="${esc(then)}">${valueHtml(r.before, r.metric)}</td><td data-label="Rank">${placeHtml(r.rank_before)}</td></tr>`).join('');
  return `<section class="history-summary"><h2>${to ? `${esc(then)} → ${esc(now)}` : `${esc(then)} run`}</h2>${note}<div class="table-scroll"><table class="history-runs history-summary-table"><thead>${head}</thead><tbody>${rows || `<tr><td colspan="${to ? 5 : 3}">No readings recorded for this cell.</td></tr>`}</tbody></table></div></section>`;
}
const SHORT_TREND = { 'Engine changed': 'Engine changed', 'First recorded run': 'First run', 'Comparison unavailable': 'Not comparable' };
function shortTrendHtml(t) {
  if (!t) return '<span class="muted">—</span>';
  const reasons = t.reasons?.length ? `Comparability: ${t.reasons.map(reasonText).join('; ')}` : '';
  if (t.change_percent == null || t.state === 'not_comparable') {
    const label = SHORT_TREND[t.label] || t.label || 'Not comparable';
    return `<span class="history-trend trend-not_comparable"${reasons ? ` title="${esc(reasons)}"` : ''}>${mdSpan(esc(label), t.label || label)}</span>`;
  }
  return `<span class="history-trend trend-${t.state}" title="${esc(`${t.label} vs the previous comparable run${reasons ? `. ${reasons}` : ''}`)}">${esc(t.symbol)} ${fmtSignedPct(t.change_percent, 1)}</span>`;
}
// `onBoard`: only a gateway with a row on the board has an evidence page to link.
export function historyArticle(family, page, q, comparisons = [], display = family, onBoard = false) {
  const link = `/gateways/${family}`;
  const options = values => values.map(v => `<option value="${esc(v)}"${v === q.metric ? ' selected' : ''}>${esc(metricLabel(v))}</option>`).join('');
  const protocol = (name, value) => `<select name="${name}">${[...new Set([...(name === 'egress' ? PROTOCOLS : INGRESS_PROTOCOLS), value])].map(p => `<option value="${esc(p)}"${p === value ? ' selected' : ''}>${esc(p)}</option>`).join('')}</select>`;
  // One row per run: the catalog never repeats a run, and a repeated id would be a projection fault, not a second run.
  const points = page.points.filter((p, i, all) => all.findIndex(o => o.run_id === p.run_id) === i);
  const runOption = p => `<option value="${esc(p.run_id)}">${esc(formatTimestamp(p.measured_at) || p.measured_at || 'Undated')} — ${esc(p.gateway_build?.split('@')[0] || 'build not recorded')}</option>`;
  const metricName = q.metric === 'throughput_rps' ? readingLabel({ metric: q.metric, bound: q.bound || DEFAULT_BOUND_TOKEN }) : metricLabel(q.metric);
  return `<h1>${esc(display)} history</h1><nav aria-label="Gateway"><a href="${link}">Overview</a> · <strong>History</strong>${onBoard ? ` · <a href="${link}/evidence">Evidence</a>` : ''}</nav>
  ${summaryHtml(page.summary)}
  <h2>Runs</h2>
  <form method="get" class="history-controls"><label>Ingress ${protocol('ingress', q.ingress)}</label><label>Upstream ${protocol('egress', q.egress)}</label><label>Metric <select name="metric">${options(page.metrics)}</select></label><label>Throughput p99 bound <select name="bound">${['1','5','10','50','100','none'].map(b=>`<option value="${b}"${b === (q.bound || DEFAULT_BOUND_TOKEN) ? ' selected' : ''}>${b === 'none' ? 'Unbounded' : `${b} ms`}</option>`).join('')}</select></label><label>From <input type="date" name="from" value="${esc(q.from || '')}"></label><label>Through <input type="date" name="to" value="${esc(q.to || '')}"></label><button>Show runs</button></form>
  <p class="history-note">${page.total} published run${page.total === 1 ? '' : 's'} · ${esc(metricName)}, ${esc(q.ingress)} → ${esc(q.egress)} · values describe the recorded local-mock configuration; a missing reading is never zero. Hover a trend for its comparability details.</p>
  <div class="table-scroll"><table class="history-runs"><caption class="sr-only">${esc(metricName)}, ${esc(q.ingress)} → ${esc(q.egress)}</caption><thead><tr><th>Measured</th><th>Build</th><th>Engine</th><th>Result</th><th>Trend</th><th>Field placement</th><th>Evidence</th></tr></thead><tbody>${points.map(p=>`<tr><td class="nw" data-label="Measured">${timeHtml(p.measured_at, 'Undated')}</td><td class="nw" data-label="Build">${buildHtml(p.gateway_build)}</td><td class="nw" data-label="Engine">${shortSha(p.engine)}</td><td class="nw" data-label="Result">${p.value == null ? mdSpan(`<span class="muted">${esc(stateLabel(p.state))}</span>`, String(p.state).replaceAll('_', ' ')) : valueHtml(p.value, q.metric)}</td><td data-label="Trend">${shortTrendHtml(p.trend)}</td><td data-label="Field placement">${p.placements?.length ? p.placements.map(r=>`<a href="/api/v1/fields/${esc(r.field_id)}" title="${esc(`${r.rank} of ${r.eligible} eligible / ${r.rostered} rostered — ${r.field_label || fieldName(r.field_name)}`)}">${r.rank} of ${r.eligible}</a> <span class="muted">${esc(r.field_label || fieldName(r.field_name))}</span>`).join("<br>") : '<span class="muted">Not ranked</span>'}</td><td class="nw" data-label="Evidence"><a href="${esc(p.provenance?.run_url || '#')}">Run evidence</a></td></tr>`).join('')}</tbody></table></div>
  ${page.next ? `<p><a href="${esc(page.next)}">Next page of runs</a></p>` : ''}
  ${points.length > 1 ? `<details><summary>Compare two runs across every recorded metric</summary><form method="get" class="history-controls"><input type="hidden" name="ingress" value="${esc(q.ingress)}"><input type="hidden" name="egress" value="${esc(q.egress)}"><label>Earlier run <select name="a">${points.slice().reverse().map(runOption).join('')}</select></label><label>Later run <select name="b">${points.map(runOption).join('')}</select></label><button>Compare</button></form></details>` : ''}
  ${comparisons.length ? `<h2>Selected run comparison</h2><div class="table-scroll"><table class="history-runs"><thead><tr><th>Metric</th><th>Earlier</th><th>Later</th><th>Comparison</th></tr></thead><tbody>${comparisons.map(c=>`<tr><td data-label="Metric">${mdSpan(esc(metricOptionLabel(c.metric)), c.metric)}</td><td data-label="Earlier">${c.before == null ? 'n/a' : numberHtml(c.before)}</td><td data-label="Later">${c.after == null ? 'n/a' : numberHtml(c.after)}</td><td data-label="Comparison">${trendHtml(c.trend)} · ${mdSpan(esc(stateLabel(c.status)), c.status)}${c.change_percent == null ? '' : `: ${c.change_percent.toFixed(2) === '-0.00' ? '0.00' : c.change_percent.toFixed(2)}%`}${c.reasons.length ? `; ${mdSpan(esc(c.reasons.map(reasonText).join(', ')), c.reasons.join(', '))}` : ''}</td></tr>`).join('')}</tbody></table></div>` : ''}
  <p><a href="/api/v1/history?family=${esc(family)}">History JSON</a> · <a href="/gateways/runs">All gateways</a></p>`;
}
export function historicalComparison(left, right) {
  const metrics = [...new Set([...Object.keys(left.metrics), ...Object.keys(right.metrics)])].map(metric => ({metric}));
  const bounds = [...new Set([...(left.frontier || []), ...(right.frontier || [])].map(f => f.bound_ms))];
  metrics.push(...bounds.map(bound => ({metric: 'throughput_rps', bound: bound == null ? 'none' : String(bound)})));
  return metrics.map(({metric, bound}) => {
    const c = compareRuns(left, right, metric, bound);
    const reading = record => metric === 'throughput_rps'
      ? record.frontier?.find(f => f.bound_ms === (bound === 'none' ? null : Number(bound)))?.rps?.value ?? null
      : record.metrics[metric]?.value ?? null;
    const before = reading(left), after = reading(right);
    return { trend: trendIndicator(before, after, metricDirection(metric), c.comparability.status === "comparable"),
      metric: bound == null ? metric : `${metric} (p99 ${bound === 'none' ? 'unbounded' : `≤ ${bound} ms`})`,
      before, after, status: c.comparability.status, reasons: c.comparability.reasons,
      change_percent: c.comparability.status === 'comparable' && before !== null && after !== null && before !== 0 ? (after-before)/Math.abs(before)*100 : null };
  });
}

export function fieldRankings(collection, q) {
  const rows=collection.measurements.filter(m=>m.test.ingress_protocol===q.ingress && m.test.upstream_protocol===q.egress);
  const direction=metricDirection(q.metric);
  const value=m=>q.metric==='throughput_rps' ? m.frontier.find(f=>f.bound_ms===resolveBoundMs(q.bound))?.rps?.value : m.metrics[q.metric]?.value;
  const groups=[],excluded=[];
  for(const row of rows) {
    const self=compareMeasurements([{...row,gateway_id:'a'},{...row,gateway_id:'b'}],{a:'a',b:'b',ingress:q.ingress,egress:q.egress,metric:q.metric,bound:q.bound});
    if(!direction || self.comparability.status!=='comparable') {excluded.push({gateway_id:row.gateway_id,reasons:direction?self.comparability.reasons:['metric_has_no_ranking_direction']});continue;}
    let group=groups.find(group=>compareMeasurements([{...group[0],gateway_id:'a'},{...row,gateway_id:'b'}],{a:'a',b:'b',ingress:q.ingress,egress:q.egress,metric:q.metric,bound:q.bound}).comparability.status==='comparable');
    if(!group){group=[];groups.push(group);}group.push(row);
  }
  return {metric:q.metric,ingress:q.ingress,egress:q.egress,direction,rostered:new Set(collection.gateways?.map(g=>g.id) || collection.measurements.map(m=>m.gateway_id)).size,excluded,
    groups:groups.map((group,index)=>({group:index+1,eligible:group.length,rankings:group.sort((a,b)=>(value(a)-value(b))*(direction==='lower'?1:-1)).map((m,idx,sorted)=>({gateway_id:m.gateway_id,value:value(m),rank:sorted.findIndex(other=>value(other)===value(m))+1,measurement_id:m.measurement_id,run_id:m.run_id}))})),
    interpretation:'Placement within this immutable field and compatible group only. Different fields or engines do not imply a rank improvement. Values within the 5% trend tolerance are not necessarily exact ranking ties.'};
}

// Rank movement needs the same complete roster and a compatible field-wide cohort.
export function rankChanges(before, after, q) {
  const roster = c => [...new Set(c.gateways?.map(g=>g.id) || c.measurements.map(m=>m.gateway_id))].sort();
  const ids = roster(after);
  if (!ids.length || JSON.stringify(ids) !== JSON.stringify(roster(before))) return {};
  const complete = c => ids.every(id=>c.measurements.some(m=>m.gateway_id===id));
  if (!complete(before) || !complete(after)) return {};
  const a = fieldRankings(before,q), b = fieldRankings(after,q);
  if (a.groups.length !== 1 || b.groups.length !== 1) return {};
  const old = a.groups[0].rankings, fresh = b.groups[0].rankings;
  const members = rows => rows.map(r=>r.gateway_id).sort();
  if (JSON.stringify(members(old)) !== JSON.stringify(members(fresh))) return {};
  for (const id of members(fresh)) {
    const selected = c => c.measurements.find(m=>m.gateway_id===id && m.test.ingress_protocol===q.ingress && m.test.upstream_protocol===q.egress);
    if (compareMeasurements([{...selected(before),gateway_id:'a'},{...selected(after),gateway_id:'b'}],{...q,a:'a',b:'b'}).comparability.status !== 'comparable') return {};
  }
  return Object.fromEntries(fresh.map(r=>{
    const prior=old.find(p=>p.gateway_id===r.gateway_id);
    return [r.gateway_id,{change:prior.rank-r.rank,before:prior.rank,after:r.rank,previous_run_id:prior.run_id}];
  }));
}
