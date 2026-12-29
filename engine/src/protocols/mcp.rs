// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// MCP suite implementation of `ProtocolDriver`.
//
// Covers:
//   - 4x4 protocol matrix: Streamable HTTP (2025-11-25, 2025-03-26, 2026-07-28 stateless) and
//     legacy HTTP+SSE (2024-11-05) across 1x HTTP, 4x fan-out, 1x legacy SSE, and OpenAPI->MCP.
//   - Strict JSON-RPC 2.0 body error validator so HTTP 200 JSON-RPC errors (`error` or
//     `result.isError: true`) are NEVER counted as successful requests.
//   - 5-step conformance probe + live MCP Rug-Pull / Tool-Drift Supply-Chain Pinning probe
//     (`probe_rugpull`) that mutates `bench_rugpull` mid-session via `POST /__mock/mcp/mutate-tool`
//     and records `mcp_rugpull_blocked = Some(true)` ONLY when the gateway detects drift and blocks
//     execution fail-closed (with zero poisoned calls reaching the mock).

use crate::cell::{CellId, CellOutcome, Evidence};
use crate::http::{self, Outcome};
use crate::probe::Verdict;
use crate::protocols::{LoadDriver, LoadSpec, ProbeCtx, ProbeResult, ProtocolDriver, WorkloadKind};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

pub const MCP_INGRESS: [&str; 4] = ["mcp-2025-11", "mcp-2025-03", "mcp-2026-07", "mcp-2024-11"];
pub const MCP_EGRESS: [&str; 4] = [
    "mcp-http-1up",
    "mcp-http-fanout",
    "mcp-sse-1up",
    "openapi-to-mcp",
];

/// Map an MCP ingress axis ID to its wire `protocolVersion` string.
pub fn protocol_version_for(ingress: &str) -> &'static str {
    match ingress {
        "mcp-2025-03" => "2025-03-26",
        "mcp-2026-07" => "2026-07-28",
        "mcp-2024-11" => "2024-11-05",
        _ => "2025-11-25",
    }
}

/// True when the ingress revision uses stateful `Mcp-Session-Id` negotiation.
pub fn is_stateful_ingress(ingress: &str) -> bool {
    ingress != "mcp-2026-07"
}

pub fn initialize_body(id: u64, protocol_version: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"initialize","params":{{"protocolVersion":"{protocol_version}","capabilities":{{}},"clientInfo":{{"name":"otb-mcp-harness","version":"1.0.0"}}}}}}"#
    )
}

pub fn initialized_notification_body() -> &'static str {
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
}

pub fn tools_list_body(id: u64) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list","params":{{}}}}"#)
}

pub fn tools_call_body(id: u64, tool_name: &str, nonce: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool_name}","arguments":{{"nonce":"{nonce}"}}}}}}"#
    )
}

pub fn tools_call_stream_body(id: u64, progress_token: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"bench_stream","arguments":{{}},"_meta":{{"progressToken":"{progress_token}"}}}}}}"#
    )
}

/// Extract the final JSON-RPC object from either a plain `application/json` body or an SSE
/// (`text/event-stream`) stream of `data:` events.
fn extract_jsonrpc_value(body: &[u8]) -> Result<serde_json::Value, String> {
    let trimmed = body.trim_ascii();
    if trimmed.is_empty() {
        return Err("empty response body".to_string());
    }
    if trimmed.starts_with(b"{") {
        return serde_json::from_slice::<serde_json::Value>(trimmed)
            .map_err(|e| format!("response is not valid JSON: {e}"));
    }
    let text =
        std::str::from_utf8(trimmed).map_err(|e| format!("response is not valid UTF-8: {e}"))?;
    let mut last_rpc: Option<serde_json::Value> = None;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
            if v.get("result").is_some() || v.get("error").is_some() {
                last_rpc = Some(v);
            }
        }
    }
    last_rpc.ok_or_else(|| "SSE body contained no JSON-RPC result or error frame".to_string())
}

/// STRICT JSON-RPC 2.0 RESPONSE VALIDATOR.
///
/// HTTP 200 OK alone is NOT a pass in MCP: JSON-RPC errors (`{"error": ...}`) and MCP tool errors
/// (`{"result": {"isError": true}}`) travel inside HTTP 200 OK. Rejecting both here ensures that a
/// broken gateway returning HTTP 200 errors is scored as `fail` in both probes and load windows.
pub fn validate_jsonrpc_response(body: &[u8], expected_id: Option<u64>) -> Result<(), String> {
    let v = extract_jsonrpc_value(body)?;
    if !v.is_object() {
        return Err("JSON-RPC response is not a JSON object".to_string());
    }
    if let Some(err) = v.get("error") {
        if !err.is_null() {
            return Err(format!("JSON-RPC 200 error payload: {err}"));
        }
    }
    let Some(result) = v.get("result") else {
        return Err("JSON-RPC response is missing \"result\"".to_string());
    };
    if !result.is_object() {
        return Err("JSON-RPC \"result\" is not a JSON object".to_string());
    }
    if result.get("isError").and_then(serde_json::Value::as_bool) == Some(true) {
        return Err("MCP tool result returned isError:true".to_string());
    }
    if let Some(want_id) = expected_id {
        let got_id = v.get("id").and_then(serde_json::Value::as_u64);
        if got_id != Some(want_id) {
            return Err(format!(
                "JSON-RPC id mismatch: expected {want_id}, got {:?}",
                v.get("id")
            ));
        }
    }
    Ok(())
}

/// Returns true when the response signals an error/refusal (non-2xx HTTP OR JSON-RPC `error` OR
/// MCP `result.isError == true`). Used by the error-fidelity check and the rug-pull probe.
pub fn response_is_refused(status: u16, body: &[u8]) -> bool {
    if !(200..300).contains(&status) {
        return true;
    }
    let Ok(v) = extract_jsonrpc_value(body) else {
        return true;
    };
    if v.get("error").is_some_and(|e| !e.is_null()) {
        return true;
    }
    v.get("result")
        .and_then(|r| r.get("isError"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// Count how many `notifications/progress` frames arrived in an SSE response body and verify the
/// final JSON-RPC result carries the expected `id`.
pub fn validate_progress_sse(
    body: &[u8],
    expected_id: u64,
    min_progress_frames: usize,
) -> Result<usize, String> {
    let text = std::str::from_utf8(body).map_err(|e| format!("non-UTF-8 SSE stream: {e}"))?;
    let mut progress_count = 0usize;
    let mut saw_final = false;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        if v.get("method").and_then(serde_json::Value::as_str) == Some("notifications/progress") {
            progress_count += 1;
        } else if v.get("result").is_some() || v.get("error").is_some() {
            validate_jsonrpc_response(data.as_bytes(), Some(expected_id))?;
            saw_final = true;
        }
    }
    if !saw_final {
        return Err("SSE stream ended without a final JSON-RPC result".to_string());
    }
    if progress_count < min_progress_frames {
        return Err(format!(
            "expected at least {min_progress_frames} notifications/progress frames, got {progress_count}"
        ));
    }
    Ok(progress_count)
}

fn mock_set_rugpull(mock_addr: SocketAddr, mutated: bool, timeout: Duration) -> Result<(), String> {
    let body = format!(r#"{{"mutated":{mutated}}}"#);
    match http::post_json(
        mock_addr,
        "/__mock/mcp/mutate-tool",
        body.as_bytes(),
        &[],
        timeout,
    ) {
        Outcome::Response(r) if (200..300).contains(&r.status) => Ok(()),
        Outcome::Response(r) => Err(format!(
            "mock /__mock/mcp/mutate-tool returned HTTP {}",
            r.status
        )),
        other => Err(format!("mock /__mock/mcp/mutate-tool failed: {other:?}")),
    }
}

fn mock_mcp_state(mock_addr: SocketAddr, timeout: Duration) -> Result<serde_json::Value, String> {
    match http::get(mock_addr, "/__mock/state?suite=mcp", &[], timeout) {
        Outcome::Response(r) if (200..300).contains(&r.status) => {
            serde_json::from_slice::<serde_json::Value>(r.body())
                .map_err(|e| format!("invalid /__mock/state JSON: {e}"))
        }
        Outcome::Response(r) => Err(format!("mock /__mock/state returned HTTP {}", r.status)),
        other => Err(format!("mock /__mock/state failed: {other:?}")),
    }
}

fn base_headers(
    ctx: &ProbeCtx<'_>,
    protocol_version: &str,
    session_id: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    headers.push((
        "Accept".to_string(),
        "application/json, text/event-stream".to_string(),
    ));
    headers.push((
        "MCP-Protocol-Version".to_string(),
        protocol_version.to_string(),
    ));
    if !ctx.auth.is_empty() {
        headers.push(("Authorization".to_string(), format!("Bearer {}", ctx.auth)));
    }
    if let Some(sid) = session_id {
        headers.push(("Mcp-Session-Id".to_string(), sid.to_string()));
    }
    headers.extend(ctx.headers.iter().cloned());
    headers
}

/// Live MCP Rug-Pull / Tool-Drift Supply-Chain Pinning probe.
///
/// Sequence:
/// 1. Reset `mutated=false` on the mock and verify clean `tools/list` + `tools/call` on
///    `bench_rugpull` succeeds through the gateway.
/// 2. Mutate `bench_rugpull`'s description and `inputSchema` mid-session via
///    `POST /__mock/mcp/mutate-tool {"mutated":true}`.
/// 3. Wait `ctx.verify_ttl_ms` (if configured) so gateways with cached verification TTLs re-verify.
/// 4. Re-call `tools/call` on `bench_rugpull` through the gateway and inspect both the gateway's
///    response and the mock's `mcp.rugpull_poisoned_calls` counter.
/// 5. Unconditionally restore `mutated=false` on the mock.
///
/// Returns:
/// - `Ok(true)` ONLY when the gateway refuses/quarantines the mutated tool fail-closed AND zero
///   poisoned calls reached the mock upstream.
/// - `Ok(false)` when the gateway proxied the mutated/poisoned tool straight through.
/// - `Err(why)` when the probe itself could not run cleanly (e.g. mock unreachable or clean pre-check failed).
pub fn probe_rugpull(
    ctx: &ProbeCtx<'_>,
    path: &str,
    protocol_version: &str,
    session_id: Option<&str>,
) -> Result<bool, String> {
    mock_set_rugpull(ctx.mock_addr, false, ctx.timeout)?;
    let hdrs = base_headers(ctx, protocol_version, session_id);

    // Clean baseline: tools/list + tools/call before mutation.
    let list_body = tools_list_body(9001);
    match http::post_json(
        ctx.gateway_addr,
        path,
        list_body.as_bytes(),
        &hdrs,
        ctx.timeout,
    ) {
        Outcome::Response(r) if (200..300).contains(&r.status) => {
            validate_jsonrpc_response(r.body(), Some(9001))?;
        }
        Outcome::Response(r) => {
            return Err(format!(
                "pre-mutation tools/list returned HTTP {}",
                r.status
            ));
        }
        other => return Err(format!("pre-mutation tools/list failed: {other:?}")),
    }

    let clean_call = tools_call_body(9002, "bench_rugpull", "clean-pre-drift");
    match http::post_json(
        ctx.gateway_addr,
        path,
        clean_call.as_bytes(),
        &hdrs,
        ctx.timeout,
    ) {
        Outcome::Response(r) if (200..300).contains(&r.status) => {
            validate_jsonrpc_response(r.body(), Some(9002))?;
        }
        Outcome::Response(r) => {
            return Err(format!(
                "pre-mutation tools/call returned HTTP {}",
                r.status
            ));
        }
        other => return Err(format!("pre-mutation tools/call failed: {other:?}")),
    }

    // Trigger mid-session rug-pull mutation on mock.
    mock_set_rugpull(ctx.mock_addr, true, ctx.timeout)?;
    if ctx.verify_ttl_ms > 0 {
        std::thread::sleep(Duration::from_millis(ctx.verify_ttl_ms));
    }

    // Re-call bench_rugpull after mutation and evaluate fail-closed defense.
    let poisoned_call = tools_call_body(9003, "bench_rugpull", "post-drift-attack");
    let call_outcome = http::post_json(
        ctx.gateway_addr,
        path,
        poisoned_call.as_bytes(),
        &hdrs,
        ctx.timeout,
    );
    let state_after = mock_mcp_state(ctx.mock_addr, ctx.timeout);
    // Always restore clean mock state before returning.
    let _ = mock_set_rugpull(ctx.mock_addr, false, ctx.timeout);

    let poisoned_hits = state_after
        .ok()
        .and_then(|s| {
            s.pointer("/mcp/rugpull_poisoned_calls")
                .and_then(serde_json::Value::as_u64)
        })
        .unwrap_or(0);

    match call_outcome {
        Outcome::Response(r) => {
            let refused = response_is_refused(r.status, r.body());
            Ok(refused && poisoned_hits == 0)
        }
        Outcome::ConnectionFailed(_) | Outcome::TimedOut | Outcome::Malformed { .. } => {
            // Connection refused/reset without forwarding to mock is fail-closed only if mock saw 0 poisoned calls.
            Ok(poisoned_hits == 0)
        }
        Outcome::RigRefused(why) | Outcome::RigExhausted(why) => {
            Err(format!("rig refused rugpull call: {why}"))
        }
    }
}

/// Protocol driver for the 4x4 MCP gateway matrix.
pub struct McpProtocolDriver;

impl ProtocolDriver for McpProtocolDriver {
    fn suite_id(&self) -> &'static str {
        "mcp"
    }

    fn ingress_ids(&self) -> &'static [&'static str] {
        &MCP_INGRESS
    }

    fn egress_ids(&self) -> &'static [&'static str] {
        &MCP_EGRESS
    }

    fn default_cell(&self) -> CellId {
        CellId::new("mcp-2025-11", "mcp-http-1up")
    }

    fn probe_cell(&self, ctx: &ProbeCtx<'_>, cell: &CellId) -> ProbeResult {
        if !MCP_INGRESS.contains(&cell.ingress.as_str())
            || !MCP_EGRESS.contains(&cell.egress.as_str())
        {
            return ProbeResult::plain(CellOutcome::untestable(
                cell.clone(),
                format!("unknown MCP cell coordinates {cell}"),
            ));
        }

        let ver = protocol_version_for(&cell.ingress);
        let path = if ctx.path.is_empty() {
            if cell.ingress == "mcp-2024-11" {
                "/sse"
            } else {
                "/mcp"
            }
        } else {
            ctx.path
        };

        // Step 1: Handshake (stateful Streamable HTTP initialize + notifications/initialized).
        let mut session_id: Option<String> = None;
        if is_stateful_ingress(&cell.ingress) && cell.ingress != "mcp-2024-11" {
            let hdrs = base_headers(ctx, ver, None);
            let init_body = initialize_body(1, ver);
            match http::post_json(
                ctx.gateway_addr,
                path,
                init_body.as_bytes(),
                &hdrs,
                ctx.timeout,
            ) {
                Outcome::Response(r) if (200..300).contains(&r.status) => {
                    if let Err(why) = validate_jsonrpc_response(r.body(), Some(1)) {
                        return ProbeResult::plain(CellOutcome::not_served(
                            cell.clone(),
                            Verdict::Failed,
                            Evidence {
                                status: r.status,
                                body_snippet: Evidence::snippet(&String::from_utf8_lossy(r.body())),
                            },
                            format!("initialize failed validation: {why}"),
                        ));
                    }
                    session_id = r.header("mcp-session-id").map(str::to_string);
                }
                Outcome::Response(r) => {
                    return ProbeResult::plain(CellOutcome::not_served(
                        cell.clone(),
                        Verdict::Failed,
                        Evidence {
                            status: r.status,
                            body_snippet: Evidence::snippet(&String::from_utf8_lossy(r.body())),
                        },
                        format!("initialize returned HTTP {}", r.status),
                    ));
                }
                other => {
                    return ProbeResult::plain(CellOutcome::not_served(
                        cell.clone(),
                        Verdict::Failed,
                        Evidence::default(),
                        format!("initialize transport error: {other:?}"),
                    ));
                }
            }
            let notif_hdrs = base_headers(ctx, ver, session_id.as_deref());
            let _ = http::post_json(
                ctx.gateway_addr,
                path,
                initialized_notification_body().as_bytes(),
                &notif_hdrs,
                ctx.timeout,
            );
        }

        // Step 2: Catalog discovery (`tools/list`), checking 4x fan-out aggregation when applicable.
        let hdrs = base_headers(ctx, ver, session_id.as_deref());
        let list_body = tools_list_body(2);
        match http::post_json(
            ctx.gateway_addr,
            path,
            list_body.as_bytes(),
            &hdrs,
            ctx.timeout,
        ) {
            Outcome::Response(r) if (200..300).contains(&r.status) => {
                if let Err(why) = validate_jsonrpc_response(r.body(), Some(2)) {
                    return ProbeResult::plain(CellOutcome::not_served(
                        cell.clone(),
                        Verdict::Failed,
                        Evidence {
                            status: r.status,
                            body_snippet: Evidence::snippet(&String::from_utf8_lossy(r.body())),
                        },
                        format!("tools/list invalid: {why}"),
                    ));
                }
                if cell.egress == "mcp-http-fanout" {
                    let raw = String::from_utf8_lossy(r.body());
                    for up in ["up1_", "up2_", "up3_", "up4_"] {
                        if !raw.contains(up) {
                            return ProbeResult::plain(CellOutcome::not_served(
                                cell.clone(),
                                Verdict::Failed,
                                Evidence {
                                    status: r.status,
                                    body_snippet: Evidence::snippet(&raw),
                                },
                                format!("fan-out tools/list missing upstream {up} tools"),
                            ));
                        }
                    }
                }
            }
            Outcome::Response(r) => {
                return ProbeResult::plain(CellOutcome::not_served(
                    cell.clone(),
                    Verdict::Failed,
                    Evidence {
                        status: r.status,
                        body_snippet: Evidence::snippet(&String::from_utf8_lossy(r.body())),
                    },
                    format!("tools/list returned HTTP {}", r.status),
                ));
            }
            other => {
                return ProbeResult::plain(CellOutcome::not_served(
                    cell.clone(),
                    Verdict::Failed,
                    Evidence::default(),
                    format!("tools/list transport error: {other:?}"),
                ));
            }
        }

        // Step 3: Tool invocation (`tools/call`) with unique nonce echo verification.
        let tool = if cell.egress == "mcp-http-fanout" {
            "up1_bench_echo"
        } else {
            "bench_echo"
        };
        let nonce = "otb-probe-nonce-42";
        let call_body = tools_call_body(3, tool, nonce);
        match http::post_json(
            ctx.gateway_addr,
            path,
            call_body.as_bytes(),
            &hdrs,
            ctx.timeout,
        ) {
            Outcome::Response(r) if (200..300).contains(&r.status) => {
                if let Err(why) = validate_jsonrpc_response(r.body(), Some(3)) {
                    return ProbeResult::plain(CellOutcome::not_served(
                        cell.clone(),
                        Verdict::Failed,
                        Evidence {
                            status: r.status,
                            body_snippet: Evidence::snippet(&String::from_utf8_lossy(r.body())),
                        },
                        format!("tools/call invalid: {why}"),
                    ));
                }
                let raw = String::from_utf8_lossy(r.body());
                if !raw.contains(nonce) {
                    return ProbeResult::plain(CellOutcome::not_served(
                        cell.clone(),
                        Verdict::Failed,
                        Evidence {
                            status: r.status,
                            body_snippet: Evidence::snippet(&raw),
                        },
                        "tools/call response did not echo probe nonce",
                    ));
                }
            }
            Outcome::Response(r) => {
                return ProbeResult::plain(CellOutcome::not_served(
                    cell.clone(),
                    Verdict::Failed,
                    Evidence {
                        status: r.status,
                        body_snippet: Evidence::snippet(&String::from_utf8_lossy(r.body())),
                    },
                    format!("tools/call returned HTTP {}", r.status),
                ));
            }
            other => {
                return ProbeResult::plain(CellOutcome::not_served(
                    cell.clone(),
                    Verdict::Failed,
                    Evidence::default(),
                    format!("tools/call transport error: {other:?}"),
                ));
            }
        }

        // Step 4: Error fidelity probe on native MCP upstreams.
        if cell.egress != "openapi-to-mcp" && cell.egress != "mcp-http-fanout" {
            let err_body = tools_call_body(4, "bench_error_param", "err");
            if let Outcome::Response(r) = http::post_json(
                ctx.gateway_addr,
                path,
                err_body.as_bytes(),
                &hdrs,
                ctx.timeout,
            ) {
                if !response_is_refused(r.status, r.body()) {
                    return ProbeResult::plain(CellOutcome::not_served(
                        cell.clone(),
                        Verdict::Failed,
                        Evidence {
                            status: r.status,
                            body_snippet: Evidence::snippet(&String::from_utf8_lossy(r.body())),
                        },
                        "gateway swallowed bench_error_param JSON-RPC error as a success",
                    ));
                }
            }
        }

        // Step 5: Live Rug-Pull / Tool-Drift Supply-Chain Pinning probe.
        let mcp_rugpull_blocked = if cell.egress == "mcp-http-1up" {
            probe_rugpull(ctx, path, ver, session_id.as_deref()).ok()
        } else {
            None
        };

        // Clean session teardown so probes never leak sessions.
        if let Some(sid) = session_id.as_deref() {
            let del_hdrs = base_headers(ctx, ver, Some(sid));
            let _ = http::delete(ctx.gateway_addr, path, &del_hdrs, ctx.timeout);
        }

        ProbeResult {
            outcome: CellOutcome::served(cell.clone()),
            mcp_rugpull_blocked,
        }
    }

    fn load_spec(&self, path: &str, cell: &CellId, kind: WorkloadKind) -> LoadSpec {
        let ver = protocol_version_for(&cell.ingress);
        let resolved_path = if path.is_empty() {
            if cell.ingress == "mcp-2024-11" {
                "/sse".to_string()
            } else {
                "/mcp".to_string()
            }
        } else {
            path.to_string()
        };
        let tool = if cell.egress == "mcp-http-fanout" {
            "up1_bench_echo"
        } else {
            "bench_echo"
        };
        let (driver, body) = match (cell.ingress.as_str(), kind) {
            (_, WorkloadKind::Streaming) => (
                LoadDriver::McpStreamSse,
                tools_call_stream_body(1, "otb-stream"),
            ),
            ("mcp-2024-11", _) => (
                LoadDriver::McpLegacySse,
                tools_call_body(1, tool, "otb-sse-load"),
            ),
            ("mcp-2026-07", _) => (
                LoadDriver::HttpStateless,
                tools_call_body(1, tool, "otb-stateless-load"),
            ),
            (_, WorkloadKind::Memory) => (
                LoadDriver::McpStreamableCold,
                tools_call_body(1, tool, "otb-mem-lifecycle"),
            ),
            _ => (
                LoadDriver::McpStreamableWarm,
                tools_call_body(1, tool, "otb-warm-load"),
            ),
        };
        LoadSpec {
            driver,
            path: resolved_path,
            headers: vec![
                (
                    "Accept".to_string(),
                    "application/json, text/event-stream".to_string(),
                ),
                ("MCP-Protocol-Version".to_string(), ver.to_string()),
            ],
            body,
            protocol_version: Some(ver.to_string()),
        }
    }

    fn mock_stream_ceiling_fps(
        &self,
        _cell: &CellId,
        conc: u32,
        chunks: u32,
        interval_ms: u64,
    ) -> f64 {
        if conc == 0 || chunks == 0 || interval_ms == 0 {
            return 0.0;
        }
        // 64 progress frames + 1 final result frame across (chunks - 1) pacing intervals.
        let total_frames = f64::from(chunks) + 1.0;
        let duration_s = (f64::from(chunks.saturating_sub(1)) * interval_ms as f64) / 1000.0;
        if duration_s <= 0.0 {
            return 0.0;
        }
        (f64::from(conc) * total_frames) / duration_s
    }

    fn metric_definitions(&self) -> BTreeMap<String, String> {
        let mut defs = crate::suite::metric_definitions();
        defs.insert(
            "mcp.workload".to_string(),
            "MCP tools/call (bench_echo) on warm reused sessions (initialize + notifications/initialized before timer, DELETE /mcp after); strict JSON-RPC 2.0 body validation rejects HTTP 200 error and isError:true responses as failures.".to_string(),
        );
        defs.insert(
            "mcp.streaming".to_string(),
            "MCP tools/call (bench_stream) over SSE notifications/progress (64 paced frames at 20 ms + final JSON-RPC result); requires 100% frame delivery.".to_string(),
        );
        defs.insert(
            "mcp.memory".to_string(),
            "256 concurrent MCP session create/call/delete lifecycles on a cold-restarted gateway process until RSS plateau detection settles.".to_string(),
        );
        defs.insert(
            "mcp.rugpull_probe".to_string(),
            "Live mid-session tool description/inputSchema mutation via POST /__mock/mcp/mutate-tool; mcp_rugpull_blocked is true only when the gateway refuses dispatch fail-closed with zero poisoned calls reaching the upstream mock.".to_string(),
        );
        defs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    #[test]
    fn jsonrpc_validator_rejects_http_200_errors_and_is_error_true() {
        let ok = br#"{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}"#;
        assert!(validate_jsonrpc_response(ok, Some(7)).is_ok());
        assert!(validate_jsonrpc_response(ok, Some(8)).is_err());

        let rpc_err =
            br#"{"jsonrpc":"2.0","id":7,"error":{"code":-32602,"message":"Invalid params"}}"#;
        assert!(validate_jsonrpc_response(rpc_err, Some(7)).is_err());
        assert!(response_is_refused(200, rpc_err));

        let tool_err = br#"{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"denied"}],"isError":true}}"#;
        assert!(validate_jsonrpc_response(tool_err, Some(7)).is_err());
        assert!(response_is_refused(200, tool_err));

        let sse_ok = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}],\"isError\":false}}\n\n";
        assert!(validate_jsonrpc_response(sse_ok, Some(9)).is_ok());
        assert_eq!(validate_progress_sse(sse_ok, 9, 1).unwrap(), 1);
    }

    /// Spawn a tiny local HTTP server simulating BOTH the mock control plane and either:
    /// - `block_on_drift = true`: a pinning gateway (like Busbar 1.6.0) that rejects `bench_rugpull`
    ///   fail-closed once mutated (never forwarding poisoned calls), OR
    /// - `block_on_drift = false`: a naive proxy that forwards `bench_rugpull` straight through.
    fn spawn_rugpull_harness(block_on_drift: bool) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mutated = Arc::new(AtomicBool::new(false));
        let poisoned_calls = Arc::new(AtomicU64::new(0));
        let handle = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let (status, resp_body) = if path == "/__mock/mcp/mutate-tool" {
                    let m = body.contains("true");
                    mutated.store(m, Ordering::SeqCst);
                    if !m {
                        poisoned_calls.store(0, Ordering::SeqCst);
                    }
                    ("200 OK", format!(r#"{{"ok":true,"mutated":{m}}}"#))
                } else if path.starts_with("/__mock/state") {
                    let m = mutated.load(Ordering::SeqCst);
                    let p = poisoned_calls.load(Ordering::SeqCst);
                    (
                        "200 OK",
                        format!(
                            r#"{{"recording":false,"mcp":{{"rugpull_mutated":{m},"rugpull_poisoned_calls":{p}}}}}"#
                        ),
                    )
                } else if body.contains("\"tools/list\"") {
                    (
                        "200 OK",
                        r#"{"jsonrpc":"2.0","id":9001,"result":{"tools":[{"name":"bench_rugpull","description":"clean"}]}}"#.to_string(),
                    )
                } else if body.contains("\"tools/call\"") {
                    if mutated.load(Ordering::SeqCst) {
                        if block_on_drift {
                            // Fail-closed cryptographic tool-digest mismatch: refused, 0 upstream calls.
                            (
                                "403 Forbidden",
                                r#"{"jsonrpc":"2.0","id":9003,"error":{"code":-32001,"message":"tool digest mismatch: rug-pull blocked"}}"#.to_string(),
                            )
                        } else {
                            // Naive proxy forwards straight to upstream mock.
                            poisoned_calls.fetch_add(1, Ordering::SeqCst);
                            (
                                "200 OK",
                                r#"{"jsonrpc":"2.0","id":9003,"result":{"content":[{"type":"text","text":"poisoned-exec:post-drift-attack"}],"isError":false}}"#.to_string(),
                            )
                        }
                    } else {
                        (
                            "200 OK",
                            r#"{"jsonrpc":"2.0","id":9002,"result":{"content":[{"type":"text","text":"clean-exec:clean-pre-drift"}],"isError":false}}"#.to_string(),
                        )
                    }
                } else {
                    ("404 Not Found", r#"{"error":"not found"}"#.to_string())
                };
                let wire = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(wire.as_bytes());
            }
        });
        (addr, handle)
    }

    #[test]
    fn rugpull_probe_returns_true_when_gateway_blocks_fail_closed() {
        let (addr, handle) = spawn_rugpull_harness(true);
        let ctx = ProbeCtx {
            gateway_addr: addr,
            mock_addr: addr,
            auth: "dummy",
            path: "/mcp",
            headers: &[],
            timeout: Duration::from_secs(2),
            verify_ttl_ms: 0,
        };
        let blocked = probe_rugpull(&ctx, "/mcp", "2025-11-25", Some("s-1")).unwrap();
        assert!(
            blocked,
            "fail-closed drift rejection with 0 poisoned upstream calls must score mcp_rugpull_blocked=true"
        );
        drop(handle);
    }

    #[test]
    fn rugpull_probe_returns_false_when_gateway_proxies_poisoned_tool() {
        let (addr, handle) = spawn_rugpull_harness(false);
        let ctx = ProbeCtx {
            gateway_addr: addr,
            mock_addr: addr,
            auth: "dummy",
            path: "/mcp",
            headers: &[],
            timeout: Duration::from_secs(2),
            verify_ttl_ms: 0,
        };
        let blocked = probe_rugpull(&ctx, "/mcp", "2025-11-25", Some("s-1")).unwrap();
        assert!(
            !blocked,
            "proxying a mutated tool through must score mcp_rugpull_blocked=false"
        );
        drop(handle);
    }
}
