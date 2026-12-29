// SPDX-License-Identifier: Apache-2.0
// Pure JS suite descriptor registry (zero Node built-in imports, safe in Cloudflare Workers).
// Canonical definitions live in suites/<id>/suite.json; site/suites.mjs verifies parity against disk.

export const BUILTIN_SUITES = {
  llm: {
    id: "llm",
    label: "LLM",
    title: "LLM Gateway Benchmark",
    route_prefix: "/llm",
    legacy_route_prefix: "/gateways",
    snapshot_dir: "results/snapshots",
    data_bundle: "/data.json",
    api_prefix: "/api/v1",
    axes: {
      ingress_label: "Client protocol",
      egress_label: "Upstream provider",
      ingress: [
        { id: "openai", label: "OpenAI Chat Completions", short: "OpenAI", inbound_only: false },
        { id: "openai-responses", label: "OpenAI Responses", short: "Responses", inbound_only: false },
        { id: "anthropic", label: "Anthropic Messages", short: "Anthropic", inbound_only: false },
        { id: "gemini", label: "Google Gemini", short: "Gemini", inbound_only: false },
        { id: "cohere", label: "Cohere Chat", short: "Cohere", inbound_only: false },
        { id: "bedrock", label: "AWS Bedrock", short: "Bedrock", inbound_only: false },
        { id: "ag-ui", label: "AG-UI 1.0", short: "AG-UI", inbound_only: true },
        { id: "ui-message-stream", label: "Vercel AI SDK UI Message Stream", short: "UI Stream", inbound_only: true },
      ],
      egress: [
        { id: "openai", label: "OpenAI Chat Completions", short: "OpenAI" },
        { id: "openai-responses", label: "OpenAI Responses", short: "Responses" },
        { id: "anthropic", label: "Anthropic Messages", short: "Anthropic" },
        { id: "gemini", label: "Google Gemini", short: "Gemini" },
        { id: "cohere", label: "Cohere Chat", short: "Cohere" },
        { id: "bedrock", label: "AWS Bedrock", short: "Bedrock" },
      ],
    },
    frontier_bounds_ms: [1, 5, 10, 50, 100],
    default_bound_ms: null,
    default_pair: { ingress: "openai", egress: "openai" },
    representative_priority: ["openai>openai"],
    representative_fallback: "lowest_added_latency_p99_diagonal",
    lanes: ["throughput", "frontier", "streaming", "memory", "protocols", "charts"],
    sweep_tokens: {
      primary: "6x6-diagonal",
      bridge: "6x6-translation",
      stream_primary: "6x6-stream-diagonal",
      stream_bridge: "6x6-stream-translation",
      memory: "6x6-memory-window",
    },
    tier1a_features: [
      { feature_id: "openai_ingress", rule: "any_served_ingress", value: "openai" },
      { feature_id: "openai_responses_ingress", rule: "any_served_ingress", value: "openai-responses" },
      { feature_id: "anthropic_ingress", rule: "any_served_ingress", value: "anthropic" },
      { feature_id: "gemini_ingress", rule: "any_served_ingress", value: "gemini" },
      { feature_id: "cohere_ingress", rule: "any_served_ingress", value: "cohere" },
      { feature_id: "bedrock_ingress", rule: "any_served_ingress", value: "bedrock" },
      { feature_id: "protocol_translation", rule: "any_served_off_diagonal" },
    ],
  },
  mcp: {
    id: "mcp",
    label: "MCP",
    title: "MCP Gateway Benchmark",
    route_prefix: "/mcp",
    snapshot_dir: "results/snapshots/mcp",
    data_bundle: "/data/mcp.json",
    api_prefix: "/api/v1/mcp",
    axes: {
      ingress_label: "Client protocol",
      egress_label: "Upstream server",
      ingress: [
        { id: "mcp-2025-11", label: "Streamable HTTP (2025-11-25)", short: "HTTP 2025-11", stateful: true },
        { id: "mcp-2025-03", label: "Streamable HTTP (2025-03-26)", short: "HTTP 2025-03", stateful: true },
        { id: "mcp-2026-07", label: "Stateless HTTP (2026-07-28)", short: "Stateless 2026-07", stateful: false },
        { id: "mcp-2024-11", label: "Legacy HTTP+SSE (2024-11-05)", short: "SSE 2024-11", stateful: true },
      ],
      egress: [
        { id: "mcp-http-1up", label: "1x Streamable HTTP (10 tools)", short: "1x HTTP" },
        { id: "mcp-http-fanout", label: "4x HTTP Fan-out (100 tools)", short: "4x Fan-out" },
        { id: "mcp-sse-1up", label: "1x Legacy SSE (2024-11-05)", short: "1x Legacy SSE" },
        { id: "openapi-to-mcp", label: "OpenAPI REST -> MCP", short: "OpenAPI->MCP" },
      ],
    },
    frontier_bounds_ms: [1, 5, 10, 50, 100],
    default_bound_ms: null,
    default_pair: { ingress: "mcp-2025-11", egress: "mcp-http-1up" },
    representative_priority: [
      "mcp-2025-11>mcp-http-1up",
      "mcp-2025-03>mcp-http-1up",
      "mcp-2026-07>mcp-http-1up",
      "mcp-2024-11>mcp-sse-1up",
    ],
    representative_fallback: "lowest_added_latency_p99_primary",
    lanes: ["throughput", "frontier", "streaming", "memory", "protocols", "charts"],
    workloads: {
      primary_rpc: "tools/call",
      streaming_method: "notifications/progress",
      memory_concurrency: 256,
      memory_session_lifecycle: "initialize -> notifications/initialized -> 20x tools/call + 1x tools/list -> DELETE /mcp",
      rugpull_probe: "POST /__mock/mcp/mutate-tool mid-session tool description/inputSchema drift check",
    },
    sweep_tokens: {
      primary: "mcp-4x4-primary",
      bridge: "mcp-4x4-bridge",
      stream_primary: "mcp-4x4-stream-primary",
      stream_bridge: "mcp-4x4-stream-bridge",
      memory: "mcp-4x4-memory-window",
    },
    tier1a_features: [
      { feature_id: "mcp", rule: "any_served_cell" },
      { feature_id: "mcp_streamable_http", rule: "any_served_ingress_in", values: ["mcp-2025-11", "mcp-2025-03", "mcp-2026-07"] },
      { feature_id: "mcp_legacy_sse", rule: "any_served_ingress_or_egress", value: "mcp-2024-11" },
      { feature_id: "mcp_federation", rule: "any_served_egress", value: "mcp-http-fanout" },
      { feature_id: "mcp_openapi_bridge", rule: "any_served_egress", value: "openapi-to-mcp" },
      { feature_id: "mcp_tool_pinning", label: "MCP Tool Pinning / Rug-Pull Defense", rule: "any_cell_flag_true", field: "mcp_rugpull_blocked" },
    ],
  },
};

export function suiteIds() {
  return Object.keys(BUILTIN_SUITES);
}

export function getSuite(id = "llm") {
  const s = BUILTIN_SUITES[id];
  if (!s) throw new Error(`Unknown suite: ${id}`);
  return s;
}

export function suiteProtocolLists(id = "llm") {
  const s = getSuite(id);
  return {
    ingress: s.axes.ingress.map((x) => x.id),
    egress: s.axes.egress.map((x) => x.id),
    defaultPair: s.default_pair,
  };
}

export function isPrimaryPair(suite, ingress, egress) {
  if (suite.id === "llm") return ingress === egress;
  const prio = suite.representative_priority || [];
  if (prio.includes(`${ingress}>${egress}`)) return true;
  const firstEgress = suite.axes?.egress?.[0]?.id;
  return egress === firstEgress;
}

export function deriveTier1aFeatures(suite, matrix) {
  const rules = Array.isArray(suite?.tier1a_features) ? suite.tier1a_features : [];
  if (!rules.length || !matrix || typeof matrix !== "object") return {};
  const served = [];
  for (const [egress, up] of Object.entries(matrix.upstreams || {})) {
    for (const [ingress, cell] of Object.entries((up && up.cells) || {})) {
      if (cell && cell.served === true && cell.perf?.egress_reverified !== false) {
        served.push({ ingress, egress, cell });
      }
    }
  }
  const out = {};
  for (const rule of rules) {
    let hit = false;
    switch (rule.rule) {
      case "any_served_cell":
        hit = served.length > 0;
        break;
      case "any_served_ingress":
        hit = served.some((c) => c.ingress === rule.value);
        break;
      case "any_served_ingress_in":
        hit = served.some((c) => Array.isArray(rule.values) && rule.values.includes(c.ingress));
        break;
      case "any_served_egress":
        hit = served.some((c) => c.egress === rule.value);
        break;
      case "any_served_ingress_or_egress":
        hit = served.some((c) => c.ingress === rule.value || c.egress === rule.value);
        break;
      case "any_served_off_diagonal":
        hit = served.some((c) => c.ingress !== c.egress);
        break;
      case "any_cell_flag_true":
        hit = typeof rule.field === "string" && served.some((c) => c.cell && c.cell[rule.field] === true);
        break;
      default:
        hit = false;
    }
    if (hit) out[rule.feature_id] = { tier: "1a", status: "yes", suite: suite.id };
  }
  return out;
}
