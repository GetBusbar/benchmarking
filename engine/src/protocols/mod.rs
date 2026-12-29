// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// Multi-suite protocol plugin contract.
//
// Every benchmark suite (LLM, MCP, future A2A/Realtime) implements `ProtocolDriver` behind this
// seam so core math, frontier extraction, process supervision, RSS plateau detection, and snapshot
// sealing remain protocol-agnostic.

pub mod llm;
pub mod mcp;

use crate::cell::{CellId, CellOutcome};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

/// Which measurement lane is requesting a load specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkloadKind {
    Throughput,
    LatencyC1,
    Streaming,
    Memory,
}

/// Wire driver used by `otb loadgen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadDriver {
    #[default]
    HttpStateless,
    McpStreamableWarm,
    McpStreamableCold,
    McpLegacySse,
    McpStreamSse,
}

impl LoadDriver {
    pub fn as_str(self) -> &'static str {
        match self {
            LoadDriver::HttpStateless => "http-stateless",
            LoadDriver::McpStreamableWarm => "mcp-streamable-warm",
            LoadDriver::McpStreamableCold => "mcp-streamable-cold",
            LoadDriver::McpLegacySse => "mcp-legacy-sse",
            LoadDriver::McpStreamSse => "mcp-stream-sse",
        }
    }
}

impl FromStr for LoadDriver {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "" | "http-stateless" => Ok(LoadDriver::HttpStateless),
            "mcp-streamable-warm" => Ok(LoadDriver::McpStreamableWarm),
            "mcp-streamable-cold" => Ok(LoadDriver::McpStreamableCold),
            "mcp-legacy-sse" => Ok(LoadDriver::McpLegacySse),
            "mcp-stream-sse" => Ok(LoadDriver::McpStreamSse),
            other => Err(format!(
                "unknown loadgen driver {other:?}; expected one of: http-stateless, \
                 mcp-streamable-warm, mcp-streamable-cold, mcp-legacy-sse, mcp-stream-sse"
            )),
        }
    }
}

/// Complete specification passed from a `ProtocolDriver` to `otb loadgen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadSpec {
    pub driver: LoadDriver,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub protocol_version: Option<String>,
}

/// Read-only context supplied to `ProtocolDriver::probe_cell`.
pub struct ProbeCtx<'a> {
    pub gateway_addr: SocketAddr,
    pub mock_addr: SocketAddr,
    pub auth: &'a str,
    pub path: &'a str,
    pub headers: &'a [(String, String)],
    pub timeout: Duration,
    /// Optional verify TTL wait (in milliseconds) before re-calling a mutated tool during the
    /// MCP rug-pull / tool-drift probe.
    pub verify_ttl_ms: u64,
}

/// Outcome of probing one matrix cell, plus optional protocol-specific conformance flags.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeResult {
    pub outcome: CellOutcome,
    /// Set by the MCP driver's live rug-pull / tool-drift probe: `Some(true)` only when the
    /// gateway cryptographically detects mid-session tool drift and refuses dispatch fail-closed.
    pub mcp_rugpull_blocked: Option<bool>,
}

impl ProbeResult {
    pub fn plain(outcome: CellOutcome) -> Self {
        Self {
            outcome,
            mcp_rugpull_blocked: None,
        }
    }
}

/// Suite plugin implemented once per protocol family.
pub trait ProtocolDriver: Sync + Send {
    fn suite_id(&self) -> &'static str;
    fn ingress_ids(&self) -> &'static [&'static str];
    fn egress_ids(&self) -> &'static [&'static str];
    fn default_cell(&self) -> CellId;

    /// Correctness probe run before any timing window.
    fn probe_cell(&self, ctx: &ProbeCtx<'_>, cell: &CellId) -> ProbeResult;

    /// Build the loadgen specification for one measurement lane on `cell`.
    fn load_spec(&self, path: &str, cell: &CellId, kind: WorkloadKind) -> LoadSpec;

    /// Arithmetic streaming frame ceiling derived from the mock's pacing knobs.
    fn mock_stream_ceiling_fps(
        &self,
        cell: &CellId,
        conc: u32,
        chunks: u32,
        interval_ms: u64,
    ) -> f64;

    /// Suite-specific metric definitions stamped verbatim into `ResultSnapshot.definitions`.
    fn metric_definitions(&self) -> BTreeMap<String, String>;
}

/// Suites registered in this binary.
pub fn known_suites() -> &'static [&'static str] {
    &["llm", "mcp"]
}

/// Resolve a suite id (`"llm"`, `"mcp"`, ...) to its `ProtocolDriver`.
pub fn driver_for_suite(suite: &str) -> Result<Box<dyn ProtocolDriver>, String> {
    match suite.trim() {
        "" | "llm" => Ok(Box::new(llm::LlmProtocolDriver)),
        "mcp" => Ok(Box::new(mcp::McpProtocolDriver)),
        other => Err(format!(
            "unknown suite {other:?}; known suites are: {}",
            known_suites().join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_registry_resolves_llm_and_mcp_and_rejects_unknown() {
        let llm = driver_for_suite("llm").unwrap();
        assert_eq!(llm.suite_id(), "llm");
        assert_eq!(llm.ingress_ids().len(), 8);
        assert_eq!(llm.egress_ids().len(), 6);

        let mcp = driver_for_suite("mcp").unwrap();
        assert_eq!(mcp.suite_id(), "mcp");
        assert_eq!(mcp.ingress_ids().len(), 4);
        assert_eq!(mcp.egress_ids().len(), 4);

        assert!(driver_for_suite("bogus").is_err());
    }

    #[test]
    fn load_driver_round_trips_strings() {
        for d in [
            LoadDriver::HttpStateless,
            LoadDriver::McpStreamableWarm,
            LoadDriver::McpStreamableCold,
            LoadDriver::McpLegacySse,
            LoadDriver::McpStreamSse,
        ] {
            assert_eq!(d.as_str().parse::<LoadDriver>().unwrap(), d);
        }
        assert!("invalid-driver".parse::<LoadDriver>().is_err());
    }
}
