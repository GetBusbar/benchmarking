// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// The protocol-dialect knowledge: for each of the eight dialects a client of this benchmark can
// speak, what URL path carries it, what a probe body looks like, and whether the engine can ask it
// for a stream. Six of the eight are also what an upstream speaks; AG-UI and the Vercel AI SDK's UI
// Message Stream are spoken by clients only (`Dialect::INBOUND_ONLY`), so the grid is 8 ingress x 6
// egress.
//
// Gemini and bedrock (and both inbound-only dialects) carry the model in the URL PATH, not the body: `path` takes the model as a
// parameter and returns a fresh `String` on every call, so there is no global and no stored value
// that a later step switching models per column could leave stale.
//
// Every dialect is a variant of `Dialect`, and every function below matches on it exhaustively (no
// wildcard arm), so a ninth dialect is a compile error here, not a silent fallthrough to whatever
// the default arm happened to return.

use std::fmt;
use std::str::FromStr;

/// One of the request shapes this benchmark speaks. The first six exist on either side of a gateway;
/// the last two are client-facing only (`Dialect::INBOUND_ONLY`). These are
/// protocol dialects (what a client sends, what an upstream expects), not any one vendor's gateway
/// product.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Dialect {
    Openai,
    OpenaiResponses,
    Anthropic,
    Gemini,
    Cohere,
    Bedrock,
    /// AG-UI 1.0: `POST /v1/ag-ui/{model}` with a `RunAgentInput`, answered as an AG-UI event stream.
    AgUi,
    /// The Vercel AI SDK's UI Message Stream v1 (what `useChat` speaks):
    /// `POST /v1/ui-message-stream/{model}`, answered as SSE ending in `[DONE]`.
    UiMessageStream,
}

/// Which dialects a run should walk, from the value of `OTB_DIALECTS`.
///
/// UNSET AND EMPTY BOTH MEAN "ALL", and that distinction is the whole point. `std::env::var` returns
/// `Ok("")` for a variable that is SET BUT EMPTY, and the orchestrator always exports the variable,
/// writing an empty value for a full-grid run, so an empty string must resolve to every dialect, not
/// to zero.
///
/// A value that names something we do not know is still an ERROR, not a silent fallback to all: an
/// operator who asked for one dialect and got eight would be publishing a grid they did not request.
///
/// The one list drives both axes: every named dialect is an ingress row, and the named dialects an
/// upstream can speak are the egress columns. A list naming only inbound-only dialects therefore has
/// no column to measure and is refused rather than run as an empty grid.
pub fn dialects_from(value: Option<&str>) -> Result<Vec<Dialect>, String> {
    let Some(list) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Dialect::INGRESS.to_vec());
    };
    // EVERY UNKNOWN NAME IS AN ERROR, not just a list where they ALL are.
    //
    // This was `filter_map(|d| d.trim().parse().ok())` with an emptiness check after it, so a single
    // typo was discarded in silence: `OTB_DIALECTS="openai,anthorpic"` parsed to one dialect, the
    // emptiness check passed, and the run walked a 1-dialect grid the operator believed was 2 - with
    // nothing on stdout, stderr, or in the artifact saying a name had been rejected. The caller in
    // bin/otb.rs only speaks when this returns Err, so that path printed nothing either.
    //
    // The module already stated the right rule two lines up ("a value that names something we do not
    // know is still an ERROR, not a silent fallback"); it was only true when every name was bad.
    let mut parsed: Vec<Dialect> = Vec::new();
    let mut unknown: Vec<&str> = Vec::new();
    // A NAME TWICE walked that dialect's rows and columns twice, the second result overwriting the
    // first, so a repeat is refused like a typo rather than doubling the grid.
    let mut repeated: Vec<&str> = Vec::new();
    for name in list.split(',') {
        let name = name.trim();
        match name.parse::<Dialect>() {
            Ok(d) if parsed.contains(&d) => repeated.push(name),
            Ok(d) => parsed.push(d),
            // An empty element is a stray comma rather than a misspelled dialect, and reporting it as
            // an unknown name would send a reader hunting for a typo that is not there.
            Err(_) if name.is_empty() => {}
            Err(_) => unknown.push(name),
        }
    }
    if !unknown.is_empty() {
        return Err(format!(
            "OTB_DIALECTS={list:?} names {} this build does not know: {}. A grid quietly missing a \
             dialect measures something other than what was asked for",
            if unknown.len() == 1 { "a dialect" } else { "dialects" },
            unknown.join(", ")
        ));
    }
    if !repeated.is_empty() {
        return Err(format!(
            "OTB_DIALECTS={list:?} names {} more than once: {}",
            if repeated.len() == 1 {
                "a dialect"
            } else {
                "dialects"
            },
            repeated.join(", ")
        ));
    }
    if parsed.is_empty() {
        return Err(format!(
            "OTB_DIALECTS={list:?} named no dialect this build knows"
        ));
    }
    if parsed.iter().all(|d| d.is_inbound_only()) {
        return Err(format!(
            "OTB_DIALECTS={list:?} names only client-facing dialects, which no upstream speaks, so the \
             grid would have no egress column; add at least one of: {}",
            Dialect::ALL.map(|d| d.as_str()).join(", ")
        ));
    }
    Ok(parsed)
}

/// Which cells a run should walk, from the value of `OTB_CELLS` (`ingress>egress`, comma-separated).
///
/// Unset or empty means the whole grid - the field run. A named cell narrows the walk to exactly
/// those pairings, for checking one cell of a rebuilt gateway or giving one cell its own box; the
/// cells it walks are measured exactly as they are in a full run. Every name must be a pairing of
/// dialects this run walks: a cell that silently fell out of the walk would be a scope the operator
/// did not ask for, the same rule `dialects_from` applies to a misspelled dialect.
pub fn cells_from(
    value: Option<&str>,
    dialects: &[Dialect],
) -> Result<Option<std::collections::BTreeSet<String>>, String> {
    let Some(list) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let mut cells = std::collections::BTreeSet::new();
    let mut bad: Vec<String> = Vec::new();
    for name in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let walked = |d: &str| d.parse::<Dialect>().ok().filter(|d| dialects.contains(d));
        let upstream = |d: &str| walked(d).filter(|d| !d.is_inbound_only());
        match name.split_once('>') {
            Some((i, e)) if walked(i.trim()).is_some() && upstream(e.trim()).is_some() => {
                cells.insert(format!("{}>{}", i.trim(), e.trim()));
            }
            _ => bad.push(name.to_string()),
        }
    }
    if !bad.is_empty() {
        return Err(format!(
            "OTB_CELLS={list:?} names {} that is not an ingress>egress pairing of this run's dialects: {}",
            if bad.len() == 1 { "a cell" } else { "cells" },
            bad.join(", ")
        ));
    }
    if cells.is_empty() {
        return Err(format!("OTB_CELLS={list:?} named no cell"));
    }
    Ok(Some(cells))
}

impl Dialect {
    /// Whether a 2xx non-streaming body is a well-formed response OF THIS (INGRESS) DIALECT carrying
    /// non-empty assistant text - what a real client of this dialect would read as an answer.
    ///
    /// HTTP success alone is not a served pairing: the 2026-11-09 field run published as served an
    /// anthropic message with `content: []`, an anthropic message with `content: null`, and a raw
    /// cohere v1 body handed to an openai client. None of those is an answer a client can use.
    pub fn valid_nonstream_response(self, body: &[u8]) -> bool {
        self.nonstream_response_problem(body).is_none()
    }

    /// Why a 2xx non-streaming body is NOT a usable response of this dialect, or `None` if it is.
    ///
    /// Accepts the shapes the dialect's own API documents, each with at least one non-empty text
    /// part: openai `choices[].message.content` (a string), openai-responses
    /// `output[type=message].content[type=output_text].text`, anthropic `content[type=text].text`,
    /// gemini `candidates[].content.parts[].text`, cohere v2 `message.content[type=text].text`,
    /// bedrock converse `output.message.content[].text`. An `"error"` member that is present and
    /// not `null` is a failure (openai-responses carries `"error": null` on every success).
    ///
    /// The inbound-only dialects have no non-streaming form: their whole answer IS the event stream,
    /// so their body is judged as one complete SSE run (`run_stream_problem`).
    pub fn nonstream_response_problem(self, body: &[u8]) -> Option<String> {
        if self.is_inbound_only() {
            return self.run_stream_problem(body);
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
            return Some(format!(
                "the 2xx body is not JSON, so it is not a response of the {self} dialect"
            ));
        };
        if !v.is_object() {
            return Some(format!(
                "the 2xx body is not a JSON object, so it is not a response of the {self} dialect"
            ));
        }
        if v.get("error").is_some_and(|e| !e.is_null()) {
            return Some(format!("the 2xx {self} body carries an error object"));
        }
        let text = |value: &serde_json::Value| value.as_str().is_some_and(|s| !s.is_empty());
        // A list of content parts at least one of which carries non-empty text. `kind` is the part
        // type the dialect documents for text, where it documents one.
        let parts = |value: &serde_json::Value, kind: Option<&str>| {
            value.as_array().is_some_and(|a| {
                a.iter().any(|p| {
                    kind.is_none_or(|k| p.get("type").and_then(|t| t.as_str()) == Some(k))
                        && text(&p["text"])
                })
            })
        };
        let any = |value: &serde_json::Value, f: &dyn Fn(&serde_json::Value) -> bool| {
            value.as_array().is_some_and(|a| a.iter().any(f))
        };
        let (ok, wanted) = match self {
            Self::Openai => (
                any(&v["choices"], &|c| text(&c["message"]["content"])),
                "choices[].message.content",
            ),
            Self::OpenaiResponses => (
                any(&v["output"], &|m| {
                    m["type"].as_str() == Some("message")
                        && parts(&m["content"], Some("output_text"))
                }),
                "output[type=message].content[type=output_text].text",
            ),
            Self::Anthropic => (
                parts(&v["content"], Some("text")),
                "content[type=text].text",
            ),
            Self::Gemini => (
                any(&v["candidates"], &|c| parts(&c["content"]["parts"], None)),
                "candidates[].content.parts[].text",
            ),
            Self::Cohere => (
                parts(&v["message"]["content"], Some("text")),
                "message.content[type=text].text",
            ),
            Self::Bedrock => (
                parts(&v["output"]["message"]["content"], None),
                "output.message.content[].text",
            ),
            // Returned above: these two are judged as a stream, never as one JSON document.
            Self::AgUi | Self::UiMessageStream => (false, "an event stream"),
        };
        (!ok).then(|| {
            format!("the 2xx body is not a response of the {self} dialect with assistant text at {wanted}")
        })
    }

    /// Why a complete 2xx SSE body is NOT a finished run of this inbound-only dialect, or `None`.
    ///
    /// The event names are the protocols' own. AG-UI: `RUN_STARTED` first, text in
    /// `TEXT_MESSAGE_CONTENT.delta` or its shorthand `TEXT_MESSAGE_CHUNK.delta`, `RUN_FINISHED` last,
    /// `RUN_ERROR` for a failed run. UI Message Stream: `start` first, text in `text-delta.delta`,
    /// `finish` then the `[DONE]` sentinel last, `error` for a failed run. A stream that opened and
    /// then broke is not an answer a client can use, so the terminal event is required as well as
    /// the text.
    fn run_stream_problem(self, body: &[u8]) -> Option<String> {
        let body = String::from_utf8_lossy(body).replace("\r\n", "\n");
        let mut events: Vec<String> = body
            .split("\n\n")
            .map(|event| {
                event
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(|d| d.strip_prefix(' ').unwrap_or(d))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|data| !data.is_empty())
            .collect();
        if events.is_empty() {
            return Some(format!(
                "the 2xx body carries no SSE event, so it is not a response of the {self} dialect"
            ));
        }
        let (first, last, error) = if self == Self::AgUi {
            ("RUN_STARTED", "RUN_FINISHED", "RUN_ERROR")
        } else {
            if events.pop().as_deref() != Some("[DONE]") {
                return Some(format!("the 2xx {self} stream did not end with [DONE]"));
            }
            ("start", "finish", "error")
        };
        let mut kinds = Vec::with_capacity(events.len());
        for data in &events {
            let kind = serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|v| v["type"].as_str().map(str::to_string));
            let Some(kind) = kind else {
                return Some(format!(
                    "the 2xx {self} stream carries an event that is not a typed JSON object"
                ));
            };
            kinds.push(kind);
        }
        if kinds.iter().any(|k| k == error) {
            return Some(format!("the 2xx {self} stream carries a {error} event"));
        }
        if kinds.first().map(String::as_str) != Some(first)
            || kinds.last().map(String::as_str) != Some(last)
        {
            return Some(format!(
                "the 2xx {self} stream is not a complete run: it must open with {first} and close \
                 with {last}"
            ));
        }
        (!events.iter().any(|data| self.sse_event_is_content(data)))
            .then(|| format!("the 2xx {self} stream finished without any assistant text"))
    }

    /// Every dialect an UPSTREAM can speak, in the canonical order used across the harness: the
    /// egress axis, and the first six rows of the ingress axis. `bench-audit.py` reads this list.
    pub const ALL: [Dialect; 6] = [
        Dialect::Openai,
        Dialect::OpenaiResponses,
        Dialect::Anthropic,
        Dialect::Gemini,
        Dialect::Cohere,
        Dialect::Bedrock,
    ];

    /// The dialects only a CLIENT speaks. No model provider serves them, so they are ingress rows and
    /// never egress columns, and both answer only as a stream.
    pub const INBOUND_ONLY: [Dialect; 2] = [Dialect::AgUi, Dialect::UiMessageStream];

    /// The ingress axis: `ALL`, then `INBOUND_ONLY`. Appended rather than interleaved, so every cell of
    /// the original six rows keeps its position.
    pub const INGRESS: [Dialect; 8] = [
        Dialect::Openai,
        Dialect::OpenaiResponses,
        Dialect::Anthropic,
        Dialect::Gemini,
        Dialect::Cohere,
        Dialect::Bedrock,
        Dialect::AgUi,
        Dialect::UiMessageStream,
    ];

    /// Whether only a client speaks this dialect (see `INBOUND_ONLY`).
    pub fn is_inbound_only(self) -> bool {
        matches!(self, Dialect::AgUi | Dialect::UiMessageStream)
    }

    /// The dialect the DIRECT-TO-MOCK reference leg speaks for a cell with this ingress.
    ///
    /// A provider dialect is its own reference. An inbound-only dialect has none - the mock stands in
    /// for model providers and no provider speaks AG-UI - so those rows are differenced against the
    /// mock's openai stream: same frame count, same pacing, same first-frame behaviour as every other
    /// stream the mock sends. The added figures on those rows therefore include the whole cost of
    /// producing the client protocol, which is the work the gateway did.
    pub fn direct_reference(self) -> Dialect {
        if self.is_inbound_only() {
            Dialect::Openai
        } else {
            self
        }
    }

    /// The canonical short name used on the wire, in JSON, and in every shell script this ports.
    pub fn as_str(&self) -> &'static str {
        match self {
            Dialect::Openai => "openai",
            Dialect::OpenaiResponses => "openai-responses",
            Dialect::Anthropic => "anthropic",
            Dialect::Gemini => "gemini",
            Dialect::Cohere => "cohere",
            Dialect::Bedrock => "bedrock",
            Dialect::AgUi => "ag-ui",
            Dialect::UiMessageStream => "ui-message-stream",
        }
    }

    /// The ingress URL path a client of this dialect would POST to. `model` is a PARAMETER, taken
    /// fresh on every call: gemini and bedrock embed it in the path, and freezing either of those
    /// into a stored value is exactly the defect this module exists to make impossible (see the
    /// module header). Matches lib/ingress.sh's canonical defaults (no manifest override
    /// modelled here: that belongs to whatever composes this module with a manifest).
    pub fn path(&self, model: &str) -> String {
        match self {
            Dialect::Openai => "/v1/chat/completions".to_string(),
            Dialect::OpenaiResponses => "/v1/responses".to_string(),
            Dialect::Anthropic => "/v1/messages".to_string(),
            Dialect::Gemini => format!("/v1beta/models/{model}:generateContent"),
            Dialect::Cohere => "/v2/chat".to_string(),
            Dialect::Bedrock => format!("/model/{model}/converse"),
            Dialect::AgUi => format!("/v1/ag-ui/{model}"),
            Dialect::UiMessageStream => format!("/v1/ui-message-stream/{model}"),
        }
    }

    /// The probe request body for this dialect (matrix/run.sh's `ingress_body`). Gemini, bedrock and
    /// the two inbound-only dialects carry no "model" key: for those the model already rode in the
    /// path, and repeating it in the body is not part of the wire shape.
    ///
    /// AG-UI's is a `RunAgentInput` with its three required members; UI Message Stream's is what
    /// `useChat` posts for a new user message.
    pub fn body(&self, model: &str) -> String {
        match self {
            Dialect::Openai => {
                format!(
                    r#"{{"model":"{model}","messages":[{{"role":"user","content":"hello"}}],"max_tokens":16}}"#
                )
            }
            Dialect::OpenaiResponses => format!(r#"{{"model":"{model}","input":"hello"}}"#),
            Dialect::Anthropic => {
                format!(
                    r#"{{"model":"{model}","max_tokens":64,"messages":[{{"role":"user","content":"hello"}}]}}"#
                )
            }
            Dialect::Gemini => r#"{"contents":[{"parts":[{"text":"hello"}]}]}"#.to_string(),
            Dialect::Cohere => {
                format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hello"}}]}}"#)
            }
            Dialect::Bedrock => {
                r#"{"messages":[{"role":"user","content":[{"text":"hello"}]}]}"#.to_string()
            }
            Dialect::AgUi => {
                r#"{"threadId":"bench","runId":"bench-1","messages":[{"id":"m1","role":"user","content":"hello"}]}"#
                    .to_string()
            }
            Dialect::UiMessageStream => {
                r#"{"id":"bench","trigger":"submit-message","messages":[{"id":"m1","role":"user","parts":[{"type":"text","text":"hello"}]}]}"#
                    .to_string()
            }
        }
    }

    /// The path used to reach the mock DIRECTLY, for the added-latency baseline leg (matrix/run.sh's
    /// `mock_direct_path`). The mock routes on these same canonical paths regardless of any
    /// per-gateway ingress override, so this is deliberately not a function of any manifest: it is
    /// the mock's own fixed routing, independent of whatever path the gateway under test answers on.
    /// Numerically identical to `path` for every provider dialect (the mock's canonical route IS the
    /// canonical default), kept as its own function because the two answer different questions and
    /// a manifest override can make them diverge for the gateway-facing path but never for this one.
    /// An inbound-only dialect resolves to its reference's route: the mock serves no such endpoint.
    pub fn mock_direct_path(&self, model: &str) -> String {
        self.direct_reference().path(model)
    }

    /// How a client of THIS dialect authenticates, and any version header the wire requires.
    ///
    /// The auth header is a property of the PROTOCOL, not of the gateway: a client speaking Anthropic
    /// sends `x-api-key` and `anthropic-version` whoever it is talking to. It lives here, once, for
    /// the same reason `path` does - thirteen copies of one table is thirteen chances to drift.
    ///
    /// Not every dialect uses a bearer token; sending one to anthropic or gemini draws a 401,
    /// which `probe.rs` maps to `NotConfigured` for any status from a healthy rig - "the gateway
    /// answered, deterministically, that this pairing does not light up" - so a wrong auth shape
    /// would mislabel whole ROWS of the grid as the gateway's own capability denial, grey on the
    /// board, when the cause is our request.
    pub fn auth_headers(&self, auth: &str) -> Vec<(String, String)> {
        match self {
            // Anthropic's own wire: the key is x-api-key, and the version header is mandatory.
            Dialect::Anthropic => vec![
                ("x-api-key".to_string(), auth.to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ],
            // Gemini carries the key in its own header.
            Dialect::Gemini => vec![("x-goog-api-key".to_string(), auth.to_string())],
            // Everything else is a bearer token. Bedrock is signed in the real world, but the mock
            // ignores the signature and the shell sent a bearer here too, so this matches what the
            // field has always driven.
            Dialect::Openai
            | Dialect::OpenaiResponses
            | Dialect::Cohere
            | Dialect::Bedrock
            | Dialect::AgUi
            | Dialect::UiMessageStream => {
                vec![("authorization".to_string(), format!("Bearer {auth}"))]
            }
        }
    }

    /// The same probe body, asking for a stream.
    ///
    /// The mock decides whether to stream by looking for `"stream": true` in the request body (its
    /// own `wants_stream` dispatch), and so does every gateway under test, so the streaming probe
    /// must be the ORDINARY body plus that one flag. Building a separate hand-written streaming body
    /// per dialect would let the streaming and non-streaming legs drift into asking two different
    /// questions, and the difference between them is exactly what the added-latency numbers publish.
    ///
    /// The flag is inserted at the front of the object rather than appended, so no trailing-comma
    /// handling is needed for bodies that end in a nested structure.
    ///
    /// The inbound-only dialects define no such flag: every answer is a stream, so the probe body is
    /// already the streaming body.
    pub fn stream_body(&self, model: &str) -> String {
        let body = self.body(model);
        if self.is_inbound_only() {
            return body;
        }
        match body.strip_prefix('{') {
            Some(rest) => format!("{{\"stream\":true,{rest}"),
            // `body` is a JSON object for every dialect; this arm cannot be reached today and exists
            // so a future dialect whose body is not an object fails loudly rather than silently
            // sending an unstreamed request that would be published as "does not stream".
            None => body,
        }
    }

    /// Whether the engine can ask for, and time, a stream in this dialect as a CLIENT.
    ///
    /// This is about the ingress side only. As an UPSTREAM the mock streams all six provider dialects
    /// (mock/src/main.rs `stream_lane`), so no egress column blocks a streaming measurement. As a
    /// client, responses, gemini, cohere and bedrock need a different request (gemini and bedrock a
    /// different path, bedrock a binary AWS event-stream reader) and a content taxonomy this engine
    /// does not have. A dialect this returns false for must be reported as a rig limit (the rig cannot
    /// pose the question), never as the gateway failing to stream.
    pub fn streams_as_client(&self) -> bool {
        matches!(
            self,
            Dialect::Openai | Dialect::Anthropic | Dialect::AgUi | Dialect::UiMessageStream
        )
    }

    /// Does this SSE `data:` payload carry MODEL OUTPUT, or is it protocol scaffolding?
    ///
    /// Ledger RIG-11. The stream reader counted every dispatched event as a delivered frame, and the
    /// two dialects that stream do not spend the same number of events on scaffolding. Verified
    /// against `mock/src/main.rs`'s own `StreamFrames::build`, which is what actually produces the
    /// frames this rig measures: openai sends 1 head (a `delta` carrying only `role`) + N content
    /// deltas + 2 tail (an empty `delta` with `finish_reason`, then `data: [DONE]`) = N+3 events;
    /// anthropic sends 2 head (`message_start`, `content_block_start`) + N deltas + 3 tail
    /// (`content_block_stop`, `message_delta`, `message_stop`) = N+5.
    ///
    /// That offset CANCELS in the added-TTFT and added-gap figures, because both legs of those speak
    /// the same dialect and the difference subtracts it away. It does NOT cancel in
    /// `run::StreamWindow::delivery_ratio`, which is a fraction of a fixed frame budget: there, a
    /// stream that delivered no tokens at all still satisfied 1 (openai) or 2 (anthropic) frames of
    /// the budget before its first content delta, and the two dialects differed from each other by
    /// exactly that. A delivery gate whose numerator counts `message_start` is not measuring
    /// delivery.
    ///
    /// OWNED BY THE DIALECT, deliberately. The alternative is a heuristic inside `http::SseReader`
    /// sniffing for `[DONE]`, and that decoder is transport-agnostic AND protocol-agnostic on
    /// purpose - it is fed by two lanes and knows nothing about who it is talking to. A taxonomy of
    /// events is a property of the wire dialect, so it lives with the rest of that dialect's wire
    /// knowledge, beside `body`, `path` and `auth_headers`.
    ///
    /// The rule per dialect is the real protocol's, not the mock's spelling:
    /// - openai: a chunk is content iff a `delta` carries a non-empty `content` string. The role
    ///   head, the `finish_reason` tail and the `[DONE]` sentinel all fail that, and `[DONE]` is not
    ///   even JSON.
    /// - anthropic: an event is content iff its `type` is `content_block_delta` and its `delta`
    ///   carries a non-empty `text`, `partial_json` or `thinking`. Every other event in that
    ///   protocol is framing.
    /// - ag-ui: an event is content iff its `type` is `TEXT_MESSAGE_CONTENT`, or the
    ///   `TEXT_MESSAGE_CHUNK` that stands in for a start/content/end triple, with a non-empty
    ///   `delta`. `RUN_*`, `TEXT_MESSAGE_START`/`END`, `CUSTOM` and the rest are framing.
    /// - ui-message-stream: a chunk is content iff its `type` is `text-delta` with a non-empty
    ///   `delta`. `start`, `start-step`, `text-start`, their closers and `[DONE]` are framing.
    /// - everything else: `true`, which is what `frames` already counts. NOT a taxonomy we invented
    ///   for a wire we cannot test: `streams_as_client` is false for all four, so the engine never
    ///   opens a stream in them and no SSE event of theirs ever reaches this. If one ever does, it
    ///   counts exactly as it did before, rather than being silently reclassified by a rule nobody
    ///   validated against that protocol.
    pub fn sse_event_is_content(&self, data: &str) -> bool {
        match self {
            Dialect::Openai => {
                // `[DONE]` is a sentinel, not JSON, so it fails at the parse and needs no special
                // case - which is the point of asking the dialect rather than sniffing the string.
                let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                    return false;
                };
                v.get("choices")
                    .and_then(|c| c.as_array())
                    .is_some_and(|choices| {
                        choices.iter().any(|c| {
                            c.get("delta")
                                .and_then(|d| d.get("content"))
                                .and_then(|t| t.as_str())
                                .is_some_and(|t| !t.is_empty())
                        })
                    })
            }
            Dialect::Anthropic => serde_json::from_str::<serde_json::Value>(data).is_ok_and(|v| {
                v["type"].as_str() == Some("content_block_delta")
                    && ["text", "partial_json", "thinking"]
                        .into_iter()
                        .any(|k| v["delta"][k].as_str().is_some_and(|t| !t.is_empty()))
            }),
            Dialect::AgUi | Dialect::UiMessageStream => {
                let kinds: &[&str] = if *self == Dialect::AgUi {
                    &["TEXT_MESSAGE_CONTENT", "TEXT_MESSAGE_CHUNK"]
                } else {
                    &["text-delta"]
                };
                serde_json::from_str::<serde_json::Value>(data).is_ok_and(|v| {
                    v["type"].as_str().is_some_and(|t| kinds.contains(&t))
                        && v["delta"].as_str().is_some_and(|t| !t.is_empty())
                })
            }
            Dialect::OpenaiResponses | Dialect::Gemini | Dialect::Cohere | Dialect::Bedrock => true,
        }
    }

    /// How many events this dialect spends BEFORE its first content frame.
    ///
    /// The half of ledger RIG-11 that a classifier alone cannot fix. A stream is read to a fixed
    /// frame budget (`metric::STREAM_FRAME_BUDGET`), and the reader stops counting at that many
    /// events whether or not they carried tokens - so the most content frames a budget can possibly
    /// hold is the budget minus this. Comparing content frames against the raw budget would make
    /// every clean openai stream read as 63/64 delivered and every clean anthropic one as 62/64,
    /// failing `STREAM_MIN_DELIVERY_RATIO` (1.0, deliberate) on gateways that lost nothing.
    ///
    /// Read off `mock/src/main.rs`'s `StreamFrames::build` head vectors, the same source
    /// `sse_event_is_content` is: openai_head is one frame, anthropic_head is two. The TAIL is not
    /// counted here - at the rig's own settings (`MOCK_STREAM_CHUNKS` 64, budget 64) the budget is
    /// reached inside the deltas and no tail event ever arrives, and a stream that DOES reach its
    /// tail ended early, which is a delivery shortfall this gate should see rather than excuse.
    ///
    /// The mock sends no inbound-only stream, so those two counts are the protocols' own minimum
    /// opening instead: `RUN_STARTED` and `TEXT_MESSAGE_START` for ag-ui; `start`, `start-step` and
    /// `text-start` for ui-message-stream.
    pub fn stream_prelude_frames(&self) -> u64 {
        match self {
            Dialect::AgUi => 2,
            Dialect::UiMessageStream => 3,
            Dialect::Anthropic => 2,
            Dialect::Openai => 1,
            // No SSE reaches these (`streams_as_client`), so there is no prelude to discount and
            // nothing is invented for a wire this rig cannot pose the question to.
            Dialect::OpenaiResponses | Dialect::Gemini | Dialect::Cohere | Dialect::Bedrock => 0,
        }
    }

    /// The header names the RIG ITSELF puts on every request of this dialect.
    ///
    /// Derived from `auth_headers` rather than listed again, so it cannot go stale the day a dialect
    /// changes how it authenticates. Used by `Manifest::rig_owned_headers_declared` to report a manifest
    /// that declares one of these itself: see there for why sending both is a measurement fault rather
    /// than an untidiness.
    pub fn rig_owned_header_names(&self) -> Vec<String> {
        self.auth_headers("")
            .into_iter()
            .map(|(n, _)| n.to_ascii_lowercase())
            .collect()
    }

    /// Whether a real client of this dialect authenticates by a scheme THE HARNESS CANNOT PRODUCE.
    ///
    /// Bedrock is signed with AWS SigV4 over the request. `auth_headers` sends a bearer token
    /// instead, which is what the field has always driven and is fine against the mock (it ignores
    /// the signature), but a GATEWAY that verifies credentials properly will reject it - correctly.
    /// Grading that rejection as the gateway failing publishes a red it did not earn, so a 401/403
    /// on this dialect is recorded as unprobed rather than as a refusal. Forging signatures is the
    /// alternative and is worse: it would make the harness assert an identity it does not hold.
    ///
    /// Deliberately about the DIALECT, never about a gateway: this is a limit of our instrument, and
    /// it applies identically to every entrant.
    pub fn auth_is_unforgeable_by_the_rig(&self) -> bool {
        matches!(self, Dialect::Bedrock)
    }
}

impl fmt::Display for Dialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An unparseable dialect name. Typed on purpose: there is no default dialect to fall back to, so a
/// caller must handle this rather than silently routing an unknown string somewhere plausible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownDialect(pub String);

impl fmt::Display for UnknownDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown ingress dialect: {:?}", self.0)
    }
}

impl std::error::Error for UnknownDialect {}

impl FromStr for Dialect {
    type Err = UnknownDialect;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "openai" => Ok(Dialect::Openai),
            "openai-responses" => Ok(Dialect::OpenaiResponses),
            "anthropic" => Ok(Dialect::Anthropic),
            "gemini" => Ok(Dialect::Gemini),
            "cohere" => Ok(Dialect::Cohere),
            "bedrock" => Ok(Dialect::Bedrock),
            "ag-ui" => Ok(Dialect::AgUi),
            "ui-message-stream" => Ok(Dialect::UiMessageStream),
            other => Err(UnknownDialect(other.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    // A TYPO MUST NOT QUIETLY SHRINK THE GRID.
    //
    // `filter_map(...parse().ok())` dropped an unknown name in silence and only errored when EVERY
    // name was bad, so `OTB_DIALECTS="openai,anthorpic"` ran a 1-dialect grid the operator believed
    // was 2 - nothing on stderr, nothing in the artifact. The module's own rule ("a value that names
    // something we do not know is still an ERROR, not a silent fallback") held only in the all-bad
    // case.
    #[test]
    fn one_unknown_dialect_is_an_error_not_a_silently_smaller_grid() {
        let e = super::dialects_from(Some("openai,anthorpic"))
            .expect_err("a misspelled dialect must not be dropped in silence");
        assert!(
            e.contains("anthorpic"),
            "the error must name the rejected value: {e}"
        );

        // The all-bad case still errors, and a clean list still parses.
        assert!(super::dialects_from(Some("nope,also-nope")).is_err());
        assert_eq!(
            super::dialects_from(Some("openai,anthropic")).expect("both are real"),
            vec![Dialect::Openai, Dialect::Anthropic]
        );
        // An empty element is a stray comma, not a misspelling: reporting it would send a reader
        // hunting for a typo that is not there.
        assert_eq!(
            super::dialects_from(Some("openai,,anthropic")).expect("a stray comma is not a typo"),
            vec![Dialect::Openai, Dialect::Anthropic]
        );
        // Unset still means the whole field.
        assert_eq!(
            super::dialects_from(None).expect("unset"),
            Dialect::INGRESS.to_vec()
        );
    }

    // A NAME TWICE walked that dialect's rows and columns twice, the second result overwriting the
    // first.
    #[test]
    fn a_repeated_dialect_is_an_error_not_a_doubled_grid() {
        let e = super::dialects_from(Some("openai,anthropic,openai"))
            .expect_err("a repeated dialect must not double the grid");
        assert!(e.contains("more than once") && e.contains("openai"), "{e}");
    }

    use super::*;

    // ── path(): asserted exactly against lib/ingress.sh's canonical defaults ──────────────────────

    #[test]
    fn path_matches_ingress_sh_defaults() {
        assert_eq!(Dialect::Openai.path("gpt-4o-mini"), "/v1/chat/completions");
        assert_eq!(
            Dialect::OpenaiResponses.path("gpt-4o-mini"),
            "/v1/responses"
        );
        assert_eq!(Dialect::Anthropic.path("gpt-4o-mini"), "/v1/messages");
        assert_eq!(
            Dialect::Gemini.path("gpt-4o-mini"),
            "/v1beta/models/gpt-4o-mini:generateContent"
        );
        assert_eq!(Dialect::Cohere.path("gpt-4o-mini"), "/v2/chat");
        assert_eq!(
            Dialect::Bedrock.path("gpt-4o-mini"),
            "/model/gpt-4o-mini/converse"
        );
    }

    // The model is a parameter, so a different model must produce a different path for the two
    // dialects that embed it, on every call, with no stored state anywhere to disagree with a later
    // call.
    #[test]
    fn a_different_model_produces_a_different_path_for_gemini_and_bedrock() {
        let a = Dialect::Gemini.path("gpt-4o-mini");
        let b = Dialect::Gemini.path("gpt-4o-mini-gemini");
        assert_ne!(a, b);
        assert!(b.contains("gpt-4o-mini-gemini"));
        assert!(
            !b.contains("models/gpt-4o-mini:"),
            "must not retain the stale model as a prefix match"
        );

        let a = Dialect::Bedrock.path("gpt-4o-mini");
        let b = Dialect::Bedrock.path("gpt-4o-mini-bedrock");
        assert_ne!(a, b);
        assert!(b.contains("gpt-4o-mini-bedrock"));
        assert!(!b.contains("/model/gpt-4o-mini/converse"));
    }

    // The model appears in the path for the dialects that embed it, and in NO other path (it rides in
    // the body there instead).
    #[test]
    fn a_dialect_carries_the_model_in_its_path_or_in_its_body_and_never_both() {
        let model = "distinctive-marker-model";
        for d in Dialect::INGRESS {
            let expected = matches!(d, Dialect::Gemini | Dialect::Bedrock) || d.is_inbound_only();
            assert_eq!(
                d.path(model).contains(model),
                expected,
                "{d} path model-in-path mismatch"
            );
            assert_eq!(d.body(model).contains(model), !expected, "{d} body");
        }
    }

    // Calling path() many times with different models never leaves any trace of a prior call: there
    // is nothing to freeze because there is nothing stored.
    #[test]
    fn repeated_calls_with_different_models_never_bleed_into_each_other() {
        let models = ["m1", "m2-with-a-suffix", "m3"];
        for d in [Dialect::Gemini, Dialect::Bedrock] {
            let mut seen = std::collections::BTreeSet::new();
            for m in models {
                let p = d.path(m);
                assert!(p.contains(m));
                seen.insert(p);
            }
            assert_eq!(
                seen.len(),
                models.len(),
                "{d} produced fewer distinct paths than distinct models"
            );
        }
    }

    // ── mock_direct_path(): asserted exactly against matrix/run.sh's mock_direct_path ─────────────

    #[test]
    fn mock_direct_path_matches_run_sh() {
        assert_eq!(
            Dialect::Openai.mock_direct_path("m"),
            "/v1/chat/completions"
        );
        assert_eq!(
            Dialect::OpenaiResponses.mock_direct_path("m"),
            "/v1/responses"
        );
        assert_eq!(Dialect::Anthropic.mock_direct_path("m"), "/v1/messages");
        assert_eq!(
            Dialect::Gemini.mock_direct_path("gpt-4o-mini"),
            "/v1beta/models/gpt-4o-mini:generateContent"
        );
        assert_eq!(Dialect::Cohere.mock_direct_path("m"), "/v2/chat");
        assert_eq!(
            Dialect::Bedrock.mock_direct_path("gpt-4o-mini"),
            "/model/gpt-4o-mini/converse"
        );
    }

    // ── body(): exact against lib/ingress_body ... and always valid, non-empty JSON ────────────────

    #[test]
    fn body_matches_ingress_body_exactly() {
        assert_eq!(
            Dialect::Openai.body("gpt-4o-mini"),
            r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hello"}],"max_tokens":16}"#
        );
        assert_eq!(
            Dialect::OpenaiResponses.body("gpt-4o-mini"),
            r#"{"model":"gpt-4o-mini","input":"hello"}"#
        );
        assert_eq!(
            Dialect::Anthropic.body("gpt-4o-mini"),
            r#"{"model":"gpt-4o-mini","max_tokens":64,"messages":[{"role":"user","content":"hello"}]}"#
        );
        assert_eq!(
            Dialect::Gemini.body("gpt-4o-mini"),
            r#"{"contents":[{"parts":[{"text":"hello"}]}]}"#
        );
        assert_eq!(
            Dialect::Cohere.body("gpt-4o-mini"),
            r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hello"}]}"#
        );
        assert_eq!(
            Dialect::Bedrock.body("gpt-4o-mini"),
            r#"{"messages":[{"role":"user","content":[{"text":"hello"}]}]}"#
        );
    }

    #[test]
    fn every_body_is_non_empty_valid_json() {
        for d in Dialect::INGRESS {
            let b = d.body("gpt-4o-mini");
            assert!(!b.is_empty(), "{d} produced an empty body");
            let parsed: serde_json::Value = serde_json::from_str(&b)
                .unwrap_or_else(|e| panic!("{d} body is not valid JSON: {e}"));
            assert!(parsed.is_object(), "{d} body must be a JSON object");
        }
    }

    // ── authentication, and which dialects the engine can stream as a client ───────────────────────

    // Sending the wrong auth header to a dialect makes the gateway answer 401, which probe.rs reads
    // as the gateway's own deterministic refusal of the pairing. Two of the six dialects do not use
    // a bearer token at all, so hardcoding one shape mislabels two whole rows of every gateway's grid
    // as capability denials.
    #[test]
    fn each_dialect_authenticates_the_way_its_own_protocol_does() {
        let anthropic = Dialect::Anthropic.auth_headers("K");
        assert!(
            anthropic.iter().any(|(n, v)| n == "x-api-key" && v == "K"),
            "{anthropic:?}"
        );
        assert!(
            anthropic.iter().any(|(n, _)| n == "anthropic-version"),
            "the version header is mandatory: {anthropic:?}"
        );
        assert!(
            !anthropic.iter().any(|(n, _)| n == "authorization"),
            "anthropic does not take a bearer token"
        );

        let gemini = Dialect::Gemini.auth_headers("K");
        assert_eq!(
            gemini,
            vec![("x-goog-api-key".to_string(), "K".to_string())]
        );

        for d in [
            Dialect::Openai,
            Dialect::OpenaiResponses,
            Dialect::Cohere,
            Dialect::Bedrock,
            Dialect::AgUi,
            Dialect::UiMessageStream,
        ] {
            let h = d.auth_headers("K");
            assert!(
                h.iter()
                    .any(|(n, v)| n == "authorization" && v == "Bearer K"),
                "{d}: {h:?}"
            );
        }

        // Every dialect must authenticate somehow: a dialect with no credential at all would be
        // driven anonymously and read as the gateway refusing it.
        for d in Dialect::INGRESS {
            assert!(!d.auth_headers("K").is_empty(), "{d} sends no credential");
        }
    }

    // The streaming probe must be the ORDINARY body plus the flag, or the streaming and
    // non-streaming legs are asking different questions and their difference means nothing.
    #[test]
    fn a_stream_body_is_the_probe_body_plus_the_flag_and_nothing_else() {
        for d in Dialect::ALL {
            let plain: serde_json::Value =
                serde_json::from_str(&d.body("m")).expect("every probe body must be valid JSON");
            let streamed: serde_json::Value = serde_json::from_str(&d.stream_body("m"))
                .expect("every stream body must be valid JSON");

            assert_eq!(
                streamed.get("stream"),
                Some(&serde_json::Value::Bool(true)),
                "{d} must ask for a stream"
            );

            // Every other key is untouched, and no key is lost: same question, streamed.
            let mut without_flag = streamed.clone();
            without_flag
                .as_object_mut()
                .expect("a JSON object")
                .remove("stream");
            assert_eq!(
                without_flag, plain,
                "{d}: the stream body must differ from the probe body ONLY by the flag"
            );
        }
    }

    #[test]
    fn the_engine_streams_as_a_client_in_exactly_the_dialects_it_has_a_taxonomy_for() {
        for d in Dialect::INGRESS {
            let expected = matches!(d, Dialect::Openai | Dialect::Anthropic) || d.is_inbound_only();
            assert_eq!(
                d.streams_as_client(),
                expected,
                "{d} streams_as_client mismatch"
            );
        }
    }

    // ── the inbound-only dialects ─────────────────────────────────────────────────────────────────

    // The exact wire Busbar's models plane serves (docs/protocols.md, "AG-UI 1.0 and Vercel UI Message
    // Stream"): the pool in the path, a bearer key, and no `stream` flag because both always stream.
    #[test]
    fn the_inbound_only_requests_are_the_documented_wire() {
        assert_eq!(Dialect::AgUi.path("m"), "/v1/ag-ui/m");
        assert_eq!(
            Dialect::UiMessageStream.path("m"),
            "/v1/ui-message-stream/m"
        );
        let run: serde_json::Value =
            serde_json::from_str(&Dialect::AgUi.body("m")).expect("valid json");
        assert!(run["threadId"].is_string() && run["runId"].is_string());
        assert_eq!(run["messages"][0]["content"], "hello");
        assert!(run["messages"][0]["id"].is_string());
        let chat: serde_json::Value =
            serde_json::from_str(&Dialect::UiMessageStream.body("m")).expect("valid json");
        assert_eq!(chat["trigger"], "submit-message");
        assert_eq!(chat["messages"][0]["parts"][0]["text"], "hello");
        for d in Dialect::INBOUND_ONLY {
            assert_eq!(d.stream_body("m"), d.body("m"), "{d} has no stream flag");
            assert_eq!(d.direct_reference(), Dialect::Openai, "{d}");
            assert_eq!(d.mock_direct_path("m"), "/v1/chat/completions", "{d}");
        }
        for d in Dialect::ALL {
            assert_eq!(
                d.direct_reference(),
                d,
                "a provider dialect is its own reference"
            );
        }
    }

    const AG_UI_RUN: [&str; 5] = [
        r#"{"type":"RUN_STARTED","threadId":"bench","runId":"bench-1","protocolVersion":"1.0"}"#,
        r#"{"type":"TEXT_MESSAGE_START","messageId":"bench-1-assistant-0","role":"assistant"}"#,
        r#"{"type":"TEXT_MESSAGE_CONTENT","messageId":"bench-1-assistant-0","delta":"ok"}"#,
        r#"{"type":"TEXT_MESSAGE_END","messageId":"bench-1-assistant-0"}"#,
        r#"{"type":"RUN_FINISHED","threadId":"bench","runId":"bench-1"}"#,
    ];
    const UI_RUN: [&str; 8] = [
        r#"{"type":"start","messageId":"x"}"#,
        r#"{"type":"start-step"}"#,
        r#"{"type":"text-start","id":"x-0"}"#,
        r#"{"type":"text-delta","id":"x-0","delta":"ok"}"#,
        r#"{"type":"text-end","id":"x-0"}"#,
        r#"{"type":"finish-step"}"#,
        r#"{"type":"finish","finishReason":"stop"}"#,
        "[DONE]",
    ];

    fn sse(events: &[&str]) -> Vec<u8> {
        events
            .iter()
            .map(|e| format!("data: {e}\n\n"))
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn a_complete_inbound_run_is_an_answer_and_a_broken_one_is_not() {
        for (d, run, content, error) in [
            (
                Dialect::AgUi,
                &AG_UI_RUN[..],
                2usize,
                r#"{"type":"RUN_ERROR","message":"upstream stream error"}"#,
            ),
            (
                Dialect::UiMessageStream,
                &UI_RUN[..],
                3,
                r#"{"type":"error","errorText":"upstream stream error"}"#,
            ),
        ] {
            assert_eq!(d.nonstream_response_problem(&sse(run)), None, "{d}");
            // CRLF line endings are legal SSE.
            let crlf = String::from_utf8(sse(run))
                .expect("utf8")
                .replace('\n', "\r\n");
            assert_eq!(d.nonstream_response_problem(crlf.as_bytes()), None, "{d}");

            let without = |i: usize| {
                let mut v = run.to_vec();
                v.remove(i);
                sse(&v)
            };
            let problem = |body: &[u8]| {
                d.nonstream_response_problem(body)
                    .unwrap_or_else(|| panic!("{d} accepted {}", String::from_utf8_lossy(body)))
            };
            assert!(problem(&without(content)).contains("without any assistant text"));
            assert!(!problem(&without(0)).is_empty(), "no opening event");
            assert!(!problem(&without(run.len() - 1)).is_empty(), "cut short");
            let mut failed = run.to_vec();
            failed.insert(content + 1, error);
            assert!(problem(&sse(&failed)).contains("event"));
            // Another protocol's stream, a JSON document and an HTML page are not this dialect.
            for bad in [
                &br#"{"choices":[{"message":{"role":"assistant","content":"ok"}}]}"#[..],
                b"<!doctype html><html>Dashboard</html>",
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
                b"",
            ] {
                assert!(!d.valid_nonstream_response(bad), "{d}");
            }
        }
        assert!(!Dialect::AgUi.valid_nonstream_response(&sse(&UI_RUN)));
        assert!(!Dialect::UiMessageStream.valid_nonstream_response(&sse(&AG_UI_RUN)));
    }

    #[test]
    fn only_the_text_events_of_an_inbound_run_count_as_content() {
        for (d, run) in [
            (Dialect::AgUi, &AG_UI_RUN[..]),
            (Dialect::UiMessageStream, &UI_RUN[..]),
        ] {
            let first = run
                .iter()
                .position(|e| d.sse_event_is_content(e))
                .expect("the run carries text");
            assert_eq!(first as u64, d.stream_prelude_frames(), "{d} prelude");
            assert_eq!(
                run.iter().filter(|e| d.sse_event_is_content(e)).count(),
                1,
                "{d}"
            );
        }
        assert!(!Dialect::AgUi
            .sse_event_is_content(r#"{"type":"TEXT_MESSAGE_CONTENT","messageId":"x","delta":""}"#));
    }

    // AG-UI documents `TEXT_MESSAGE_CHUNK` as shorthand for a start/content/end triple. A gateway
    // that sends only those answered with text and was published as not serving the cell.
    #[test]
    fn an_ag_ui_run_may_carry_its_text_in_chunk_events() {
        let run = |delta: &str| {
            sse(&[
                r#"{"type":"RUN_STARTED","threadId":"t","runId":"r"}"#,
                &format!(
                    r#"{{"type":"TEXT_MESSAGE_CHUNK","messageId":"m","role":"assistant","delta":"{delta}"}}"#
                ),
                r#"{"type":"RUN_FINISHED","threadId":"t","runId":"r"}"#,
            ])
        };
        assert_eq!(Dialect::AgUi.nonstream_response_problem(&run("ok")), None);
        assert!(Dialect::AgUi.nonstream_response_problem(&run("")).is_some());
        assert!(!Dialect::UiMessageStream
            .sse_event_is_content(r#"{"type":"TEXT_MESSAGE_CHUNK","delta":"ok"}"#));
    }

    #[test]
    fn an_inbound_only_dialect_is_a_row_and_never_a_column() {
        let all = Dialect::INGRESS.to_vec();
        assert!(cells_from(Some("ag-ui>openai,ui-message-stream>bedrock"), &all).is_ok());
        for bad in ["openai>ag-ui", "ag-ui>ag-ui", "ui-message-stream>ag-ui"] {
            assert!(
                cells_from(Some(bad), &all).is_err(),
                "{bad} has no upstream"
            );
        }
        let e = dialects_from(Some("ag-ui,ui-message-stream")).expect_err("no egress column");
        assert!(e.contains("no egress column"), "{e}");
        assert_eq!(
            dialects_from(Some("ag-ui,openai")),
            Ok(vec![Dialect::AgUi, Dialect::Openai])
        );
        for d in Dialect::INGRESS {
            assert_eq!(d.is_inbound_only(), !Dialect::ALL.contains(&d), "{d}");
        }
        assert_eq!(Dialect::INGRESS[..6], Dialect::ALL);
        assert_eq!(Dialect::INGRESS[6..], Dialect::INBOUND_ONLY);
    }

    // ── round trip: Display -> FromStr is stable, and an unknown name is a typed error ─────────────

    #[test]
    fn display_then_parse_round_trips_for_every_dialect() {
        for d in Dialect::INGRESS {
            let printed = d.to_string();
            let parsed: Dialect = printed
                .parse()
                .unwrap_or_else(|e| panic!("{printed:?} failed to parse back: {e:?}"));
            assert_eq!(parsed, d);
            assert_eq!(parsed.as_str(), d.as_str());
        }
    }

    #[test]
    fn a_cell_scope_is_the_whole_grid_unless_named_and_every_name_must_be_walked() {
        let all = Dialect::ALL.to_vec();
        assert_eq!(cells_from(None, &all), Ok(None));
        assert_eq!(cells_from(Some("  "), &all), Ok(None));
        let one = cells_from(Some(" openai > anthropic ,"), &all).expect("valid");
        assert_eq!(
            one,
            Some(["openai>anthropic".to_string()].into_iter().collect())
        );
        // A typo, a missing arrow and a dialect this run does not walk are all refused, by name.
        let err = cells_from(
            Some("openai>anthorpic,openai,openai>cohere"),
            &[Dialect::Openai, Dialect::Anthropic],
        )
        .unwrap_err();
        assert!(
            err.contains("openai>anthorpic")
                && err.contains("openai>cohere")
                && err.contains(", openai,")
        );
        assert!(cells_from(Some(","), &all).is_err());
    }

    #[test]
    fn an_unknown_dialect_name_is_a_typed_error_not_a_default() {
        let err = "openai-v2".parse::<Dialect>().unwrap_err();
        assert_eq!(err, UnknownDialect("openai-v2".to_string()));
        assert!(err.to_string().contains("openai-v2"));

        let err = "".parse::<Dialect>().unwrap_err();
        assert_eq!(err, UnknownDialect(String::new()));
    }

    // Guards against a copy/paste of the enum drifting from ALL, or ALL drifting from the match arms:
    // every canonical name parses back to the exact variant in ALL, in order.
    #[test]
    fn all_lists_exactly_the_six_canonical_dialects_in_order() {
        let names: Vec<&str> = Dialect::ALL.iter().map(Dialect::as_str).collect();
        assert_eq!(
            names,
            vec![
                "openai",
                "openai-responses",
                "anthropic",
                "gemini",
                "cohere",
                "bedrock"
            ]
        );
    }

    // std::env::var returns Ok("") for a variable that is set but empty, and the orchestrator always
    // exports OTB_DIALECTS, writing an empty value when the run is not narrowed: an empty string
    // must mean every dialect, not zero.
    #[test]
    fn an_empty_dialect_list_means_every_dialect_not_none() {
        assert_eq!(
            dialects_from(None),
            Ok(Dialect::INGRESS.to_vec()),
            "unset means the whole grid"
        );
        assert_eq!(
            dialects_from(Some("")),
            Ok(Dialect::INGRESS.to_vec()),
            "SET BUT EMPTY means the whole grid too"
        );
        assert_eq!(
            dialects_from(Some("   ")),
            Ok(Dialect::INGRESS.to_vec()),
            "whitespace is empty"
        );
    }

    // A value that names something unknown must still fail. Falling back to the whole grid there
    // would publish a whole grid to an operator who asked for one, which is a different run than the
    // one they requested.
    #[test]
    fn a_dialect_list_naming_nothing_we_know_is_an_error_not_a_fallback() {
        assert!(dialects_from(Some("nonsense")).is_err());
        assert_eq!(dialects_from(Some("openai")), Ok(vec![Dialect::Openai]));
    }

    // ── the SSE content taxonomy (ledger RIG-11) ────────────────────────────────────────────────

    // THE FRAMES ARE THE MOCK'S OWN, copied from mock/src/main.rs's `StreamFrames::build` rather
    // than paraphrased, because a classifier validated against invented strings classifies invented
    // streams. openai: 1 head + N deltas + 2 tail. anthropic: 2 head + N deltas + 3 tail.
    #[test]
    fn only_the_deltas_that_carry_a_token_count_as_content() {
        let openai_head = r#"{"id":"chatcmpl-x","object":"chat.completion.chunk","created":1,"model":"mock","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#;
        let openai_delta = r#"{"id":"chatcmpl-x","object":"chat.completion.chunk","created":1,"model":"mock","choices":[{"index":0,"delta":{"content":"xxxx"},"finish_reason":null}]}"#;
        let openai_finish = r#"{"id":"chatcmpl-x","object":"chat.completion.chunk","created":1,"model":"mock","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        let d = Dialect::Openai;
        assert!(d.sse_event_is_content(openai_delta));
        assert!(
            !d.sse_event_is_content(openai_head),
            "the role chunk carries no token"
        );
        assert!(!d.sse_event_is_content(openai_finish));
        // The sentinel is not JSON, so it fails at the parse - no `[DONE]` string match anywhere,
        // which is exactly why this lives on the dialect and not inside the transport decoder.
        assert!(!d.sse_event_is_content("[DONE]"));

        let a = Dialect::Anthropic;
        assert!(a.sse_event_is_content(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"xxxx"}}"#
        ));
        for framing in [
            r#"{"type":"message_start","message":{"id":"msg_x","type":"message","role":"assistant","model":"mock","content":[],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":0}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":64}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            assert!(
                !a.sse_event_is_content(framing),
                "{framing} is framing, not a token"
            );
        }

        // Nothing is claimed about a wire this rig cannot pose the question to: those dialects get
        // no SSE from the mock at all, and inventing a taxonomy for them would be a rule nobody
        // validated against the real protocol.
        for other in Dialect::ALL {
            if other.streams_as_client() {
                continue;
            }
            assert!(other.sse_event_is_content("anything at all"));
            assert_eq!(other.stream_prelude_frames(), 0);
        }
    }

    // A TRANSLATOR THAT LOSES THE TEXT STILL SENDS THE EVENTS. Counting an empty delta let an anthropic
    // stream with no assistant text fill the whole content budget and publish as fully delivered.
    #[test]
    fn an_anthropic_delta_counts_only_when_it_carries_something() {
        let content = |delta: &str| {
            Dialect::Anthropic.sse_event_is_content(&format!(
                r#"{{"type":"content_block_delta","index":0,"delta":{delta}}}"#
            ))
        };
        for carries in [
            r#"{"type":"text_delta","text":"x"}"#,
            r#"{"type":"input_json_delta","partial_json":"{\"a\""}"#,
            r#"{"type":"thinking_delta","thinking":"hm"}"#,
        ] {
            assert!(content(carries), "{carries} is model output");
        }
        for empty in [
            r#"{"type":"text_delta","text":""}"#,
            r#"{"type":"input_json_delta","partial_json":""}"#,
            r#"{"type":"thinking_delta","thinking":""}"#,
            r#"{"type":"text_delta","text":null}"#,
            r#"{"type":"text_delta"}"#,
            r#"{}"#,
            "null",
        ] {
            assert!(!content(empty), "{empty} carries no token");
        }
        // The payload alone is not enough: the event has to be a content block's.
        assert!(!Dialect::Anthropic
            .sse_event_is_content(r#"{"type":"message_delta","delta":{"text":"x"}}"#));
    }

    // THE PRELUDE IS WHY A DELIVERY RATIO NEEDS A DENOMINATOR OF ITS OWN. A fixed frame budget is
    // spent on the head events before a single token arrives, so the most content a budget can hold
    // is the budget minus this - and the two streaming dialects differ by exactly the two the ledger
    // names.
    #[test]
    fn the_two_streaming_dialects_spend_different_budget_before_the_first_token() {
        assert_eq!(Dialect::Openai.stream_prelude_frames(), 1);
        assert_eq!(Dialect::Anthropic.stream_prelude_frames(), 2);
        assert_eq!(
            Dialect::Anthropic.stream_prelude_frames() - Dialect::Openai.stream_prelude_frames(),
            1,
            "the head difference; the tails differ by one more, which the budget never reaches"
        );
    }

    // The names the rig puts on the wire itself are DERIVED from `auth_headers`, so a dialect that
    // changes how it authenticates cannot leave the duplicate-header rule guarding a stale name.
    #[test]
    fn the_rig_owned_header_names_are_exactly_what_the_dialect_sends() {
        for d in Dialect::INGRESS {
            let sent: Vec<String> = d
                .auth_headers("tok")
                .into_iter()
                .map(|(n, _)| n.to_ascii_lowercase())
                .collect();
            assert_eq!(d.rig_owned_header_names(), sent, "{d}");
        }
        assert!(Dialect::Openai
            .rig_owned_header_names()
            .contains(&"authorization".to_string()));
        assert!(Dialect::Anthropic
            .rig_owned_header_names()
            .contains(&"x-api-key".to_string()));
    }

    // The mock's own envelopes (mock/src/main.rs), verbatim: what every correct gateway relays.
    const MOCK_OK: [(Dialect, &str); 6] = [
        (
            Dialect::Openai,
            r#"{"id":"chatcmpl-x","object":"chat.completion","created":1,"model":"mock","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}"#,
        ),
        (
            Dialect::OpenaiResponses,
            r#"{"id":"resp_x","object":"response","status":"completed","output":[{"type":"message","id":"msg_x","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":[]}]}],"error":null,"incomplete_details":null}"#,
        ),
        (
            Dialect::Anthropic,
            r#"{"id":"msg_x","type":"message","role":"assistant","model":"mock","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":2}}"#,
        ),
        (
            Dialect::Gemini,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":10}}"#,
        ),
        (
            Dialect::Cohere,
            r#"{"id":"x","finish_reason":"COMPLETE","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]},"usage":{"tokens":{"input_tokens":10,"output_tokens":2}}}"#,
        ),
        (
            Dialect::Bedrock,
            r#"{"output":{"message":{"role":"assistant","content":[{"text":"ok"}]}},"stopReason":"end_turn","usage":{"inputTokens":10}}"#,
        ),
    ];

    #[test]
    fn every_dialects_own_valid_response_is_accepted() {
        for (d, body) in MOCK_OK {
            assert_eq!(d.nonstream_response_problem(body.as_bytes()), None, "{d}");
        }
    }

    #[test]
    fn a_2xx_without_assistant_text_or_carrying_an_error_is_rejected() {
        for (d, _) in MOCK_OK {
            for bad in [
                "<!doctype html><html>Dashboard</html>",
                "ok",
                "[]",
                "{}",
                r#"{"error":{"message":"denied"}}"#,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"x"}}"#,
                r#"{"choices":[]}"#,
                r#"{"choices":[{"message":{"role":"assistant","content":""}}]}"#,
                r#"{"content":[]}"#,
                r#"{"content":null}"#,
            ] {
                assert!(
                    !d.valid_nonstream_response(bad.as_bytes()),
                    "{d} accepted {bad}"
                );
            }
        }
        // A valid body of one dialect handed to a client of ANOTHER is not an answer it can read.
        for (d, _) in MOCK_OK {
            for (other, body) in MOCK_OK {
                if d != other {
                    assert!(
                        !d.valid_nonstream_response(body.as_bytes()),
                        "{d} accepted a {other} body"
                    );
                }
            }
        }
        // An error object rejects even when content is present beside it.
        let failed = br#"{"error":{"message":"failed"},"output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]}]}"#;
        assert!(!Dialect::OpenaiResponses.valid_nonstream_response(failed));
    }

    #[test]
    fn an_explicit_null_error_is_not_an_error() {
        let body = br#"{"object":"response","status":"completed","error":null,"output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]}"#;
        assert!(Dialect::OpenaiResponses.valid_nonstream_response(body));
        let anthropic =
            br#"{"type":"message","content":[{"type":"text","text":"ok"}],"error":null}"#;
        assert!(Dialect::Anthropic.valid_nonstream_response(anthropic));
    }

    // The exact bodies the 2026-11-09 field run published as served (evidence-served-body-check.json).
    #[test]
    fn the_field_runs_hollow_served_bodies_are_rejected() {
        // litellm-python anthropic>openai: an anthropic message with no content blocks.
        let litellm = r#"{"id":"resp_bGl0ZWxsbTpjdXN0b21fbGxtX3Byb3ZpZGVyOm9wZW5haTttb2RlbF9pZDo2MTk3ZDQ1OWNlMzc1OTE2NzVlMTIyMTg3ZDAwOTViNzIyNDhmMTRmYTUwNzQzMDZkMzFlMzlhODkzMTM2OWQ4O3Jlc3BvbnNlX2lkOmNoYXRjbXBsLXg=","type":"message","role":"assistant","model":"gpt-4o-mini","stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":2},"content":[],"stop_reason":"end_turn","stop_details":null}"#;
        assert!(!Dialect::Anthropic.valid_nonstream_response(litellm.as_bytes()));
        // higress anthropic>cohere: content null, explicit null error.
        let higress_anthropic = r#"{"id":"","type":"message","role":"assistant","content":null,"model":"","stop_reason":null,"stop_sequence":null,"usage":{},"error":null}"#;
        assert!(!Dialect::Anthropic.valid_nonstream_response(higress_anthropic.as_bytes()));
        // higress openai>cohere: the raw cohere v1 upstream body handed to an openai client.
        let higress_openai = r#"{"response_id":"x","generation_id":"x","text":"ok","finish_reason":"COMPLETE","meta":{"api_version":{"version":"1"},"tokens":{"input_tokens":10,"output_tokens":2},"billed_units":{"input_tokens":10,"output_tokens":2}}}"#;
        assert!(!Dialect::Openai.valid_nonstream_response(higress_openai.as_bytes()));
        assert!(!Dialect::Cohere.valid_nonstream_response(higress_openai.as_bytes()));
    }
}
