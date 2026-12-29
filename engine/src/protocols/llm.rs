// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// LLM suite implementation of `ProtocolDriver`, delegating cleanly to `crate::ingress::Dialect`.

use crate::cell::{CellId, CellOutcome, Evidence};
use crate::http::{self, Outcome};
use crate::ingress::Dialect;
use crate::probe::Verdict;
use crate::protocols::{LoadDriver, LoadSpec, ProbeCtx, ProbeResult, ProtocolDriver, WorkloadKind};
use std::collections::BTreeMap;

const LLM_INGRESS: [&str; 8] = [
    "openai",
    "openai-responses",
    "anthropic",
    "gemini",
    "cohere",
    "bedrock",
    "ag-ui",
    "ui-message-stream",
];

const LLM_EGRESS: [&str; 6] = [
    "openai",
    "openai-responses",
    "anthropic",
    "gemini",
    "cohere",
    "bedrock",
];

/// Protocol driver for the 8x6 LLM gateway matrix.
pub struct LlmProtocolDriver;

impl ProtocolDriver for LlmProtocolDriver {
    fn suite_id(&self) -> &'static str {
        "llm"
    }

    fn ingress_ids(&self) -> &'static [&'static str] {
        &LLM_INGRESS
    }

    fn egress_ids(&self) -> &'static [&'static str] {
        &LLM_EGRESS
    }

    fn default_cell(&self) -> CellId {
        CellId::new("openai", "openai")
    }

    fn probe_cell(&self, ctx: &ProbeCtx<'_>, cell: &CellId) -> ProbeResult {
        let Ok(ingress) = cell.ingress.parse::<Dialect>() else {
            return ProbeResult::plain(CellOutcome::untestable(
                cell.clone(),
                format!("unknown LLM ingress dialect {:?}", cell.ingress),
            ));
        };
        let path = if ctx.path.is_empty() {
            ingress.path("gpt-4o-mini")
        } else {
            ctx.path.to_string()
        };
        let body = ingress.body("gpt-4o-mini");
        let mut headers = ingress.auth_headers(ctx.auth);
        headers.extend(ctx.headers.iter().cloned());
        match http::post_json(
            ctx.gateway_addr,
            &path,
            body.as_bytes(),
            &headers,
            ctx.timeout,
        ) {
            Outcome::Response(resp) if (200..300).contains(&resp.status) => {
                if let Some(why) = ingress.nonstream_response_problem(resp.body()) {
                    ProbeResult::plain(CellOutcome::not_served(
                        cell.clone(),
                        Verdict::Failed,
                        Evidence {
                            status: resp.status,
                            body_snippet: Evidence::snippet(&String::from_utf8_lossy(resp.body())),
                        },
                        why,
                    ))
                } else {
                    ProbeResult::plain(CellOutcome::served(cell.clone()))
                }
            }
            Outcome::Response(resp) => ProbeResult::plain(CellOutcome::not_served(
                cell.clone(),
                Verdict::Failed,
                Evidence {
                    status: resp.status,
                    body_snippet: Evidence::snippet(&String::from_utf8_lossy(resp.body())),
                },
                format!("HTTP {}", resp.status),
            )),
            Outcome::RigRefused(why) | Outcome::RigExhausted(why) => {
                ProbeResult::plain(CellOutcome::untestable(
                    cell.clone(),
                    format!("rig refused request: {why}"),
                ))
            }
            Outcome::ConnectionFailed(why) => ProbeResult::plain(CellOutcome::not_served(
                cell.clone(),
                Verdict::Failed,
                Evidence::default(),
                format!("connection failed: {why}"),
            )),
            Outcome::TimedOut => ProbeResult::plain(CellOutcome::not_served(
                cell.clone(),
                Verdict::Failed,
                Evidence::default(),
                "probe timed out",
            )),
            Outcome::Malformed { message, .. } => ProbeResult::plain(CellOutcome::not_served(
                cell.clone(),
                Verdict::Failed,
                Evidence::default(),
                format!("malformed response: {message}"),
            )),
        }
    }

    fn load_spec(&self, path: &str, cell: &CellId, _kind: WorkloadKind) -> LoadSpec {
        let dialect = cell.ingress.parse::<Dialect>().unwrap_or(Dialect::Openai);
        let resolved_path = if path.is_empty() {
            dialect.path("gpt-4o-mini")
        } else {
            path.to_string()
        };
        LoadSpec {
            driver: LoadDriver::HttpStateless,
            path: resolved_path,
            headers: Vec::new(),
            body: dialect.body("gpt-4o-mini"),
            protocol_version: None,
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
        let duration_s = (f64::from(chunks.saturating_sub(1)) * interval_ms as f64) / 1000.0;
        if duration_s <= 0.0 {
            return 0.0;
        }
        (f64::from(conc) * f64::from(chunks)) / duration_s
    }

    fn metric_definitions(&self) -> BTreeMap<String, String> {
        crate::suite::metric_definitions()
    }
}
