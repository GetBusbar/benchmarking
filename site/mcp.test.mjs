// SPDX-License-Identifier: Apache-2.0
// End-to-end integration test for the generalized multi-suite platform and MCP suite MVP:
//   - Suite descriptor validation & registry parity (suites/llm/suite.json + suites/mcp/suite.json)
//   - MCP snapshot -> gen-data.mjs --suite mcp -> /data/mcp.json
//   - C1-C10 + R1-R4 consistency verification on MCP snapshots
//   - Live MCP Rug-Pull / Tool-Drift Tier 1A feature derivation (pass = blocked, fail = proxied)
//   - Full publication build + Cloudflare Worker routing for /mcp/*, /data/mcp.json, /api/v1/mcp/*,
//     and /llm/* while keeping /gateways/* and /data.json 100% intact.

import test from "node:test";
import assert from "node:assert/strict";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { execFileSync } from "node:child_process";
import { createRequire } from "node:module";

import { assertRegistryMatchesDisk, listSuites, loadSuite } from "./suites.mjs";
import { deriveTier1aFeatures } from "./suite-registry.mjs";
import { checkConsistency } from "./check-consistency.mjs";
import { build } from "./build.mjs";
import { fileAssets } from "./serve.mjs";
import worker from "./worker.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, "..");
const app = createRequire(import.meta.url)(join(HERE, "app.js"));

function makeFrontier(baseRps) {
  return [
    { p99_bound_us: 1000, rps: Math.round(baseRps * 0.5), concurrency: 16, p99_us: 820, samples: 4000, first_disqualified_conc: 32, lower_bound: false },
    { p99_bound_us: 5000, rps: Math.round(baseRps * 0.8), concurrency: 64, p99_us: 3200, samples: 12000, first_disqualified_conc: 128, lower_bound: false },
    { p99_bound_us: 10000, rps: Math.round(baseRps * 0.9), concurrency: 128, p99_us: 7100, samples: 20000, first_disqualified_conc: 256, lower_bound: false },
    { p99_bound_us: 50000, rps: Math.round(baseRps * 0.95), concurrency: 256, p99_us: 21000, samples: 35000, first_disqualified_conc: 512, lower_bound: false },
    { p99_bound_us: 100000, rps: baseRps, concurrency: 256, p99_us: 21000, samples: 35000, first_disqualified_conc: 512, lower_bound: false },
    { p99_bound_us: null, rps: baseRps, concurrency: 256, p99_us: 21000, samples: 35000, first_disqualified_conc: 512, lower_bound: false },
  ];
}

function makeSweep(baseRps) {
  return [
    { conc: 16, ok: 4000, rps: Math.round(baseRps * 0.5), p99_us: 820, fail: 0 },
    { conc: 64, ok: 12000, rps: Math.round(baseRps * 0.8), p99_us: 3200, fail: 0 },
    { conc: 128, ok: 20000, rps: Math.round(baseRps * 0.9), p99_us: 7100, fail: 0 },
    { conc: 256, ok: 35000, rps: baseRps, p99_us: 21000, fail: 0 },
    { conc: 512, ok: 30000, rps: baseRps, p99_us: 140000, fail: 12 },
  ];
}

function makeMcpCell({ latencyP99, baseRps, streamServed, rugpullBlocked }) {
  return {
    served: true,
    reason: null,
    status: "200",
    path: "/mcp",
    verdict_note: "MCP initialize, tools/list, tools/call, error fidelity, and rug-pull probe completed",
    body_snippet: '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"echo:bench_echo:otb-probe-nonce-42"}],"isError":false}}',
    probe_note: null,
    perf_dropped: null,
    upstream_transport: "http",
    mcp_rugpull_blocked: rugpullBlocked,
    perf: {
      added_latency_p50_us: Math.round(latencyP99 * 0.6),
      added_latency_p99_us: latencyP99,
      gateway_c1_p99_us: latencyP99 + 90,
      direct_c1_p99_us: 90,
      gateway_c1_samples: 5000,
      direct_c1_samples: 25000,
      cpu_us_per_request: 42.5,
      rps_per_cpu_second: 23529.4,
      cost_window_conc: 64,
      cost_window_ok: 12000,
      cost_window_rps: Math.round(baseRps * 0.8),
      cost_core_utilisation: 0.92,
      cost_threads: 8,
      cost_nonvol_ctxt_per_request: 0.04,
      cost_majflt: 0,
      frontier: makeFrontier(baseRps),
      sweep_max_proxy: makeSweep(baseRps),
      egress_reverified: true,
      reverify_note: "mock verified tools/call nonce on target upstream",
    },
    stream: streamServed
      ? {
          stream_served: true,
          reason: null,
          stream_error: null,
          added_ttft_p50_us: 110,
          added_ttft_p99_us: 240,
          added_gap_p50_us: 12,
          added_gap_p99_us: 35,
          streams_sustained: 512,
          streams_sustained_fps: 26000,
          streams_sustained_mock_ceiling: 26396.8,
          streams_sustained_headroom: 0.985,
          ttft_gw_samples: 100,
          ttft_direct_samples: 100,
          gap_gw_samples: 64,
          gap_direct_samples: 64,
          sweep_streams: [],
        }
      : {
          stream_served: "not_served",
          reason: "not_served",
          stream_error: "gateway returned JSON body instead of notifications/progress SSE frames",
          added_ttft_p50_us: null,
          added_ttft_p99_us: null,
          added_gap_p50_us: null,
          added_gap_p99_us: null,
          streams_sustained: null,
          streams_sustained_fps: null,
          sweep_streams: [],
        },
    memory: {
      served: true,
      protocol: "mcp-256-session-lifecycle",
      concurrency: 256,
      idle_rss_mib: 22.0,
      steady_state_rss_mib: 44.5,
      recovered_rss_mib: 25.0,
      peak_rss_mib: 46.0,
      peak_rss_hwm_mib: 48.0,
      time_to_plateau_s: 35,
      growth_rate_mib_per_min: 0.01,
      plateaued: true,
      load_s: 90,
      shape: null,
      idle_shape: null,
      idle_static: 1,
      idle_growth_rate_mib_per_min: 0.0,
      rss_series: [
        { t_s: 0, rss_mib: 22.0 },
        { t_s: 45, rss_mib: 44.5 },
        { t_s: 90, rss_mib: 44.5 },
      ],
      idle_rss_series: [
        { t_s: 0, rss_mib: 22.0 },
        { t_s: 30, rss_mib: 22.0 },
      ],
      idle_window_s: 30,
      recovery_window_s: 30,
    },
    absences: {
      "memory.shape": { reason: "not_applicable", detail: "settled" },
      "memory.idle_shape": { reason: "not_applicable", detail: "settled" },
    },
  };
}

function makeMcpSnapshot({ gateway, build, measuredAt, engineCommit, latencyP99, baseRps, streamServed, rugpullBlocked }) {
  const primaryCell = makeMcpCell({ latencyP99, baseRps, streamServed, rugpullBlocked });
  const fanoutCell = makeMcpCell({
    latencyP99: latencyP99 + 45,
    baseRps: Math.round(baseRps * 0.85),
    streamServed: false,
    rugpullBlocked: null,
  });
  const matrix = {
    gateway,
    suite: "mcp",
    build,
    matrix_version: 2,
    served: true,
    serve_error: "",
    probe_first: true,
    cell_perf_sweep: true,
    cell_stream: true,
    cell_memory: true,
    arch: "arm64",
    hardware: "m7g.4xlarge",
    measured_at: measuredAt,
    rig: {
      arch: "arm64",
      engine: { commit: engineCommit, dirty: false },
      mock: { sha256: "a".repeat(64) },
      box_qualify: { outcome: "pass", drift_pct: 0.4 },
    },
    upstreams: {
      "mcp-http-1up": {
        configurable: true,
        served: true,
        cells: {
          "mcp-2025-11": primaryCell,
        },
      },
      "mcp-http-fanout": {
        configurable: true,
        served: true,
        cells: {
          "mcp-2025-11": fanoutCell,
        },
      },
    },
  };
  return {
    schema_version: 1,
    suite: "mcp",
    gateway,
    build,
    measured_at: measuredAt,
    arch: "arm64",
    hardware: "m7g.4xlarge",
    rig: matrix.rig,
    definitions: {
      "perf.added_latency": "gateway minus direct-to-mock at concurrency 1",
      "perf.frontier": "highest clean rate under each p99 tail bound",
      "perf.cost": "gateway CPU microseconds per completed MCP tools/call",
      "stream.added_ttft_and_gap": "MCP notifications/progress SSE added TTFT and inter-frame gap",
      "stream.streams_sustained": "concurrent MCP progress streams with 100% frame delivery",
      memory: "256-session MCP lifecycle RSS plateau on cold-restarted process",
    },
    config: { files: { "config.gen.yaml": "# minimal mcp config\n" } },
    matrix,
  };
}

test("suite descriptors on disk match site/suite-registry.mjs with zero drift", () => {
  const mismatches = assertRegistryMatchesDisk(ROOT);
  assert.deepEqual(mismatches, [], `Registry drift detected: ${mismatches.join("; ")}`);
  const suites = listSuites(ROOT).map((s) => s.id);
  assert.ok(suites.includes("llm"));
  assert.ok(suites.includes("mcp"));
  const mcp = loadSuite("mcp", ROOT);
  assert.equal(mcp.axes.ingress.length, 4);
  assert.equal(mcp.axes.egress.length, 4);
  assert.ok(mcp.tier1a_features.some((f) => f.feature_id === "mcp_tool_pinning" && f.field === "mcp_rugpull_blocked"));
});

test("MCP Tier 1A rug-pull feature derivation separates fail-closed blocking from naive proxying", () => {
  const mcp = loadSuite("mcp", ROOT);
  const blockedSnap = makeMcpSnapshot({
    gateway: "busbar",
    build: "getbusbar/busbar:1.6.0",
    measuredAt: new Date().toISOString(),
    engineCommit: "1".repeat(40),
    latencyP99: 180,
    baseRps: 42000,
    streamServed: false,
    rugpullBlocked: true,
  });
  const proxiedSnap = makeMcpSnapshot({
    gateway: "agentgateway",
    build: "ghcr.io/agentgateway/agentgateway:v1.8.1",
    measuredAt: new Date().toISOString(),
    engineCommit: "1".repeat(40),
    latencyP99: 210,
    baseRps: 38000,
    streamServed: true,
    rugpullBlocked: false,
  });

  const busbarFeatures = deriveTier1aFeatures(mcp, blockedSnap.matrix);
  assert.equal(busbarFeatures.mcp?.tier, "1a");
  assert.equal(busbarFeatures.mcp_streamable_http?.status, "yes");
  assert.equal(busbarFeatures.mcp_federation?.status, "yes");
  assert.equal(
    busbarFeatures.mcp_tool_pinning?.status,
    "yes",
    "fail-closed rug-pull rejection must promote mcp_tool_pinning to Tier 1A"
  );

  const agFeatures = deriveTier1aFeatures(mcp, proxiedSnap.matrix);
  assert.equal(agFeatures.mcp?.tier, "1a");
  assert.equal(
    agFeatures.mcp_tool_pinning,
    undefined,
    "proxying a mutated tool through must NOT receive mcp_tool_pinning"
  );
});

test("MCP end-to-end: gen-data --suite mcp, C1-C10 + R1-R4, build, and Worker /mcp/* + /api/v1/mcp/* routes", async () => {
  const work = mkdtempSync(join(tmpdir(), "otb-mcp-e2e-"));
  const out = join(work, "dist");
  try {
    // Minimal isolated repo with suites, site, DATA-LICENSE.md, two anchor gateways, and both LLM + MCP snapshots.
    cpSync(join(ROOT, "suites"), join(work, "suites"), { recursive: true });
    cpSync(join(ROOT, "site"), join(work, "site"), { recursive: true, filter: (src) => !src.includes("node_modules") && !src.endsWith("data.json") });
    cpSync(join(ROOT, "DATA-LICENSE.md"), join(work, "DATA-LICENSE.md"));
    for (const gw of ["busbar", "agentgateway"]) {
      cpSync(join(ROOT, "gateways", gw), join(work, "gateways", gw), { recursive: true });
    }
    mkdirSync(join(work, "results", "snapshots", "mcp"), { recursive: true });

    const nowIso = new Date(Date.now() - 3600_000).toISOString();
    const engineCommit = "2".repeat(40);
    const mcpBusbar = makeMcpSnapshot({
      gateway: "busbar",
      build: "getbusbar/busbar:1.6.0",
      measuredAt: nowIso,
      engineCommit,
      latencyP99: 180,
      baseRps: 42000,
      streamServed: true,
      rugpullBlocked: true,
    });
    const mcpAg = makeMcpSnapshot({
      gateway: "agentgateway",
      build: "ghcr.io/agentgateway/agentgateway:v1.8.1",
      measuredAt: nowIso,
      engineCommit,
      latencyP99: 210,
      baseRps: 38000,
      streamServed: true,
      rugpullBlocked: false,
    });
    writeFileSync(
      join(work, "results", "snapshots", "mcp", "result_busbar_2026-12-28T00-00-00Z.json"),
      JSON.stringify(mcpBusbar)
    );
    writeFileSync(
      join(work, "results", "snapshots", "mcp", "result_agentgateway_2026-12-28T00-00-00Z.json"),
      JSON.stringify(mcpAg)
    );

    // Also place one valid LLM snapshot per gateway so LLM + MCP coexist cleanly in one build.
    const llmSnapsDir = join(ROOT, "results", "snapshots");
    for (const gw of ["busbar", "agentgateway"]) {
      const realSnap = execFileSync("bash", ["-lc", `ls -1t "${llmSnapsDir}"/result_${gw}_*.json | head -n 1`])
        .toString()
        .trim();
      if (realSnap && existsSync(realSnap)) {
        cpSync(realSnap, join(work, "results", "snapshots", realSnap.split("/").at(-1)));
      }
    }

    // 1. Run gen-data --suite mcp and verify C1-C10 + R1-R4 directly.
    const tmpOut = join(work, "gen-only");
    execFileSync(process.execPath, [join(ROOT, "site/gen-data.mjs"), "--suite", "mcp", work, tmpOut], {
      env: { ...process.env, OTB_SINGLE_ENGINE: "1" },
    });
    const mcpBundlePath = join(tmpOut, "data", "mcp.json");
    assert.ok(existsSync(mcpBundlePath), "gen-data --suite mcp must emit data/mcp.json");
    const mcpData = JSON.parse(readFileSync(mcpBundlePath, "utf8"));
    assert.equal(mcpData.suite, "mcp");
    assert.equal(mcpData.gateways.length, 2);
    const busbarRow = mcpData.gateways.find((g) => g.key === "busbar");
    const agRow = mcpData.gateways.find((g) => g.key === "agentgateway");
    assert.equal(busbarRow.best_cell.path.ingress, "mcp-2025-11");
    assert.equal(busbarRow.best_cell.path.egress, "mcp-http-1up");
    assert.equal(busbarRow.tier1a_features.mcp_tool_pinning?.status, "yes");
    assert.equal(agRow.tier1a_features.mcp_tool_pinning, undefined);

    const report = checkConsistency(mcpData, app, { suite: "mcp", root: work });
    assert.deepEqual(report.errors, [], `MCP consistency errors: ${report.errors.join("\n")}`);
    assert.ok(report.cover.has("C10.pin"), "C10.pin must be exercised on MCP Tier 1A features");
    assert.ok(report.cover.has("R1.oracle"), "R1.oracle must verify MCP numbers against raw snapshots");
    assert.ok(report.cover.has("R4.selection"), "R4.selection must verify MCP representative cell choice");

    // 2. Full site build (LLM + MCP) and Worker verification.
    build({ root: work, out, generate: true, history: false });
    const env = { ASSETS: fileAssets(out) };
    const call = (path) => worker.fetch(new Request(`https://onthebench.ai${path}`), env);

    // /mcp redirects to /mcp/throughput; /llm redirects to /gateways/performance
    const mcpRedirect = await call("/mcp");
    assert.equal(mcpRedirect.status, 308);
    assert.equal(new URL(mcpRedirect.headers.get("Location")).pathname, "/mcp/throughput");

    const llmRedirect = await call("/llm");
    assert.equal(llmRedirect.status, 308);
    assert.equal(new URL(llmRedirect.headers.get("Location")).pathname, "/gateways/performance");

    // All 6 MCP lane pages + .md twins render 200
    for (const lane of ["throughput", "frontier", "streaming", "memory", "protocols", "charts"]) {
      const htmlRes = await call(`/mcp/${lane}`);
      assert.equal(htmlRes.status, 200, `/mcp/${lane} HTML`);
      const html = await htmlRes.text();
      assert.ok(html.includes("MCP Gateway Benchmark"), `/mcp/${lane} title`);
      assert.ok(html.includes("Busbar"), `/mcp/${lane} includes busbar`);

      const mdRes = await call(`/mcp/${lane}.md`);
      assert.equal(mdRes.status, 200, `/mcp/${lane}.md`);
    }

    // /data/mcp.json and /data.json both serve cleanly
    const mcpJsonRes = await call("/data/mcp.json");
    assert.equal(mcpJsonRes.status, 200);
    assert.equal((await mcpJsonRes.json()).suite, "mcp");

    const llmJsonRes = await call("/data.json");
    assert.equal(llmJsonRes.status, 200);
    assert.ok((await llmJsonRes.json()).gateways.length >= 2);

    // API discovery exposes suites map
    const discovery = await (await call("/api/v1")).json();
    assert.equal(discovery.suites.llm, "https://onthebench.ai/api/v1");
    assert.equal(discovery.suites.mcp, "https://onthebench.ai/api/v1/mcp");

    // /api/v1/mcp/* endpoints
    const mcpSummary = await (await call("/api/v1/mcp/summary")).json();
    assert.equal(mcpSummary.selected_protocol_pair.ingress_protocol, "mcp-2025-11");
    assert.equal(mcpSummary.selected_protocol_pair.upstream_protocol, "mcp-http-1up");

    const mcpMeas = await (await call("/api/v1/mcp/measurements?gateway=busbar&ingress=mcp-2025-11&egress=mcp-http-1up")).json();
    assert.equal(mcpMeas.returned, 1);
    assert.equal(mcpMeas.measurements[0].metrics.added_latency_p99_us.value, 180);

    const mcpCmp = await (await call("/api/v1/mcp/compare?a=busbar&b=agentgateway&ingress=mcp-2025-11&egress=mcp-http-1up")).json();
    assert.equal(mcpCmp.comparability.status, "comparable");

    // Unknown MCP protocol rejected with 400
    assert.equal((await call("/api/v1/mcp/measurements?ingress=not-a-proto")).status, 400);

    // /llms.txt documents MCP suite and warns against stateless vs stateful comparisons
    const llmsTxt = await (await call("/llms.txt")).text();
    assert.ok(llmsTxt.includes("## MCP Benchmarks"));
    assert.ok(llmsTxt.includes("mcp-2026-07"));
    assert.ok(llmsTxt.includes("mcp-2025-11"));
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
});
