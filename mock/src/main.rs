// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// Deterministic, blazing-fast mock upstream for the gateway benchmark. Answers a 200 with a valid,
// minimal response body for EVERY wire protocol a gateway might forward in - chosen by request path -
// so any gateway works against it regardless of which provider API it speaks upstream:
//
//   /chat/completions      -> OpenAI chat.completion
//   /responses             -> OpenAI Responses
//   /messages              -> Anthropic Messages
//   …:generateContent      -> Google Gemini
//   /model/…/invoke        -> AWS Bedrock InvokeModel (Anthropic-on-Bedrock message)
//   /converse | /model/…   -> AWS Bedrock (Converse)
//   /v2/chat -> Cohere v2, /v1/chat -> Cohere v1
//   (anything else)        -> OpenAI chat.completion (safe default)
//
// It is deliberately dumb and deliberately fast: hyper on a multi-threaded tokio runtime, static
// response bytes, the request body drained but never processed. A throughput benchmark must find the
// GATEWAY's ceiling, so the mock must never be the ceiling - this sustains 100s of k RPS, and the
// harness records the mock's own ceiling each run so mock-boundedness can't hide.
//
//   mock -port 8000                    # instant responses
//   MOCK_TTFT_MS=20 mock -port 8000    # add a fixed delay (latency-isolation runs)
//
// RECORDING (matrix suite): the mock can record, per protocol dialect, how many requests arrived on
// that dialect's endpoint and whether the LAST request body looked like that dialect's request shape
// (loose marker check). GET /__mock/state returns the record as JSON; POST /__mock/reset zeroes it.
// This lets the matrix runner prove a request actually round-tripped through the gateway to the
// intended egress dialect.
//
// RECORDING IS RUNTIME-TOGGLABLE, AND THAT IS A MEASUREMENT-INTEGRITY DECISION, not a convenience.
// MOCK_RECORD=1 sets the STARTING state; POST /__mock/record with `{"on":true|false}` changes it
// while the mock runs, and GET /__mock/state reports it.
//
// The reason is what recording costs and what that cost would do to the published board. This mock's
// own throughput is the reference every gateway's number is judged against, so anything that slows the
// mock down understates EVERY gateway measured against it - and it does so consistently, which is what
// makes it dangerous: all the numbers stay internally plausible while all of them move together.
//
// This paragraph used to say a result within 10% of the mock's ceiling was "suppressed as mock-bound"
// via `is_rig_bound`. That suppression mechanism and that function were both deleted (see
// `rigbound.rs`'s own header); nothing is suppressed today. It was the third copy of the same stale
// claim - `run.rs` and `reverify.rs` carried the other two - which is what a fact repeated in three
// comments instead of stated in one place does when the code beneath it changes. A recorded request takes a process-wide lock, and the harness
// needs the record for exactly ONE request per cell while it drives millions through the same
// process for the throughput and memory windows.
//
// With the toggle the harness turns recording on around its one re-verification request and off for
// every load window, so every published number is taken against the same mock behaviour the perf
// suites have always run against - INCLUDING the mock's own reference ceiling, which is measured
// with this same process and would otherwise be a different instrument from the one the gateway was
// measured against.
//
// The unrecorded path is still one branch on an atomic load, and the recorded path now does its
// shape check and its allocations OUTSIDE the critical section, so the lock is held for a handful of
// moves rather than for a substring scan over the body plus two heap allocations.
//
// STREAMING: every provider dialect streams in that provider's own framing - an opening, then N
// content deltas paced at a fixed interval, then the closing events. A request asks for it the way the
// provider's API does: `"stream":true` in the body for OpenAI, Responses, Anthropic and Cohere, and the
// PATH for the other two (`:streamGenerateContent?alt=sse`, `/converse-stream`,
// `/invoke-with-response-stream`). OpenAI, Responses, Anthropic, Gemini and Cohere v2 are SSE; Cohere v1
// is newline-delimited JSON; Bedrock is AWS's binary event stream (eventstream.rs), which is not SSE.
// The pacing is the "model generating tokens" and is identical in all of them; the stream suite
// measures what a gateway ADDS on top of it. Knobs:
//   MOCK_STREAM_CHUNKS=64        content-delta frames per stream
//   MOCK_STREAM_INTERVAL_MS=20   pause before each content delta after the first
//   MOCK_STREAM_CHUNK_BYTES=16   text payload bytes per content delta
// No client-only dialect (AG-UI, the Vercel UI Message Stream) is served: this stands in for model
// providers, and a gateway that forwarded one here unchanged must not be answered as if it had
// translated it.
//
// HTTPS AND CATCH-ALL DNS (engine v1.2, opt-in by flag): `--tls-port 443` adds a TLS 1.3 listener
// serving these same handlers (tls.rs), and `--dns 127.0.0.1:53` answers every A query with that
// address (dns.rs). The plain listener above is unchanged. GET /__mock/ca returns the run's CA
// certificate so the engine can make the gateway trust it.

mod dns;
mod eventstream;
mod mcp;
mod tls;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use tokio::net::TcpListener;
use tokio_stream::wrappers::ReceiverStream;

const OPENAI: &[u8] = br#"{"id":"chatcmpl-x","object":"chat.completion","created":1,"model":"mock","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}"#;
const RESPONSES: &[u8] = br#"{"id":"resp_x","object":"response","created_at":1,"status":"completed","model":"mock","output":[{"type":"message","id":"msg_x","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":[]}]}],"usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens":2,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":12},"error":null,"incomplete_details":null,"instructions":null,"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","temperature":1.0,"top_p":1.0,"metadata":{},"previous_response_id":null,"truncation":"disabled","max_output_tokens":null,"store":false}"#;
const ANTHROPIC: &[u8] = br#"{"id":"msg_x","type":"message","role":"assistant","model":"mock","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":2}}"#;
const GEMINI: &[u8] = br#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":2,"totalTokenCount":12}}"#;
// InvokeModel for an Anthropic model on Bedrock answers the Anthropic Messages document as its raw
// body.
const BEDROCK_INVOKE: &[u8] = br#"{"id":"msg_bdrk_x","type":"message","role":"assistant","model":"mock","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":2}}"#;
const BEDROCK: &[u8] = br#"{"output":{"message":{"role":"assistant","content":[{"text":"ok"}]}},"stopReason":"end_turn","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12},"metrics":{"latencyMs":1}}"#;
const COHERE: &[u8] = br#"{"id":"x","finish_reason":"COMPLETE","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]},"usage":{"tokens":{"input_tokens":10,"output_tokens":2}}}"#;
// Cohere v1 adapters read top-level text and meta.tokens, not the v2 message envelope.
const COHERE_V1: &[u8] = br#"{"response_id":"x","generation_id":"x","text":"ok","finish_reason":"COMPLETE","meta":{"api_version":{"version":"1"},"tokens":{"input_tokens":10,"output_tokens":2},"billed_units":{"input_tokens":10,"output_tokens":2}}}"#;
// GET .../models - a model list, discovered at boot by gateways that register routable models by
// calling the upstream's /models. PROVIDER-SPECIFIC (keyed off the request path, see models_for): a
// catalog shared across providers would let a gateway that routes by bare model name register the
// same name under multiple providers and pick one arbitrarily, so each base advertises only its own.
const MODELS_OPENAI: &[u8] = br#"{"object":"list","data":[{"id":"gpt-4o-mini","object":"model","created":1,"owned_by":"openai"},{"id":"gpt-4o","object":"model","created":1,"owned_by":"openai"},{"id":"gpt-3.5-turbo","object":"model","created":1,"owned_by":"openai"}]}"#;
const MODELS_ANTHROPIC: &[u8] = br#"{"data":[{"id":"claude-3-5-sonnet","type":"model","display_name":"Claude 3.5 Sonnet"},{"id":"claude-3-5-haiku","type":"model","display_name":"Claude 3.5 Haiku"}],"has_more":false}"#;
const MODELS_GEMINI: &[u8] = br#"{"models":[{"name":"models/gemini-1.5-pro","displayName":"Gemini 1.5 Pro"},{"name":"models/gemini-1.5-flash","displayName":"Gemini 1.5 Flash"}]}"#;
const MODELS_COHERE: &[u8] = br#"{"models":[{"name":"command-r","endpoints":["chat"]},{"name":"command-r-plus","endpoints":["chat"]}]}"#;

/// The model-list body for a .../models request. All provider base URLs point at this one mock, so
/// the provider is inferred from the request PATH: a gateway configured for the anthropic/gemini/
/// cohere base uses that provider's models path shape, which carries a distinguishing marker. Order
/// matters: match the specific provider markers before the generic openai /v1/models fallback.
///
/// Anthropic's own path is that same bare /v1/models, so `handle` tells it apart by the
/// `anthropic-version` header its API requires.
fn models_for(path: &str) -> &'static [u8] {
    if path.contains("/v1beta/") || path.contains("generateContent") {
        MODELS_GEMINI
    } else if path.contains("/anthropic") || path.contains("/v1/messages") {
        MODELS_ANTHROPIC
    } else if path.contains("/v2/") || path.contains("/cohere") {
        MODELS_COHERE
    } else {
        MODELS_OPENAI
    }
}

/// Bedrock InvokeModel (`POST /model/{modelId}/invoke`), as opposed to Converse on the same prefix.
/// The streaming variant is the same request, answered as an event stream (`stream_lane`).
fn is_bedrock_invoke(path: &str) -> bool {
    path.contains("/model/")
        && (path.ends_with("/invoke") || path.ends_with("/invoke-with-response-stream"))
}

/// Gemini's generate routes, streaming or not (`:streamGenerateContent` capitalises the G).
fn is_gemini(path: &str) -> bool {
    path.contains("generateContent")
        || path.contains("streamGenerateContent")
        || path.contains("/v1beta/")
}

/// Pick the response body from the request path - protocol detection, ordered so specific paths win.
fn body_for(path: &str) -> &'static [u8] {
    if path.ends_with("/models") || path.contains("/models?") {
        models_for(path)
    } else if is_bedrock_invoke(path) {
        BEDROCK_INVOKE
    } else if path.contains("/chat/completions") {
        OPENAI
    } else if path.contains("/responses") {
        RESPONSES
    } else if path.contains("/messages") {
        ANTHROPIC
    } else if is_gemini(path) {
        GEMINI
    } else if path.contains("/converse") || path.contains("/model/") || path.contains("/invoke") {
        BEDROCK
    } else if path.contains("/v2/chat") {
        COHERE
    } else if path.contains("/v1/chat") {
        COHERE_V1
    } else {
        OPENAI
    }
}

/// The dialect NAME a request path lands on - same routing as body_for, but only for paths that
/// unambiguously belong to a dialect. The fallback default ("anything else answers OPENAI") is
/// deliberately NOT reported as openai here: the matrix runner needs "the gateway posted to the
/// openai chat endpoint" to mean exactly that, so unrecognized paths record under "other".
fn dialect_for(path: &str) -> &'static str {
    if path.ends_with("/models") || path.contains("/models?") {
        // A gateway's model discovery or refresh (`GET /v1beta/models`, `/v1/models`) is not a
        // request on any dialect's endpoint. Recorded under a dialect it bumped that dialect's count
        // and overwrote its body_ok with false (an empty GET body has no request shape).
        "other"
    } else if is_bedrock_invoke(path) {
        "bedrock"
    } else if path.contains("/chat/completions") {
        "openai"
    } else if path.contains("/responses") {
        "openai-responses"
    } else if path.contains("/messages") {
        "anthropic"
    } else if is_gemini(path) {
        "gemini"
    } else if path.contains("/converse") || path.contains("/model/") || path.contains("/invoke") {
        "bedrock"
    } else if path.contains("/v2/chat") || path.contains("/v1/chat") {
        "cohere"
    } else {
        "other"
    }
}

/// The dialect a request is COUNTED under: `dialect_for` its path, for a POST. Every chat endpoint is
/// one, so any other method on a matching path (a single-model lookup, `GET /v1beta/models/{id}`) is
/// not a request on the dialect, and counting it would overwrite the record of the one that was.
fn recorded_dialect(is_post: bool, path: &str) -> &'static str {
    if is_post {
        dialect_for(path)
    } else {
        "other"
    }
}

/// Loose request-shape marker check per dialect: does the body carry the fields a client of that
/// dialect must send? Most dialects use shallow substring markers; Converse parses its content
/// blocks so JSON formatting cannot change the verdict. This runs only while recording is enabled.
fn request_shape_ok(dialect: &str, body: &[u8]) -> bool {
    let has = |needle: &str| body.windows(needle.len()).any(|w| w == needle.as_bytes());
    match dialect {
        "openai" => has("\"messages\""),
        // Bedrock Converse: the body carries `messages` whose content is an ARRAY of content BLOCKS
        // ({"text":…}), not OpenAI's `"content":"<string>"`. Checking the PARSED content blocks
        // rejects a raw OpenAI chat body forwarded to /converse without being translated into the
        // Converse shape, and accepts a real Converse body whatever whitespace its serializer emits
        // (the old substring markers missed `"content": [`).
        "bedrock" => serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v["messages"].as_array().cloned())
            .is_some_and(|messages| {
                !messages.is_empty()
                    && messages.iter().all(|message| {
                        message["content"].as_array().is_some_and(|blocks| {
                            !blocks.is_empty()
                                && blocks.iter().all(|block| block["text"].is_string())
                        })
                    })
            }),
        // Cohere: v2 chat carries `messages`; v1 chat carries `message`/`chat_history`.
        //
        // KNOWN WEAK, AND SAID SO RATHER THAN IMPLIED. A cohere v2 body and an OpenAI chat body are
        // near-identical at this depth - both are `{"model":…,"messages":[{"role","content"}]}` - so a
        // gateway that forwarded the client's OpenAI body VERBATIM to the cohere endpoint would satisfy
        // this arm. `reverify` still catches the common case, because it checks WHICH ENDPOINT the
        // request landed on and a verbatim forward hits the ingress dialect's own path (that is what
        // caught aisix's openai-responses>openai cell). What this arm cannot catch is a gateway that
        // routes correctly and translates nothing, and pretending otherwise would be worse than saying
        // it. Compare the `bedrock` arm above, which CAN discriminate because Converse genuinely
        // reshapes the body into content blocks.
        "cohere" => has("\"messages\"") || has("\"message\"") || has("\"chat_history\""),
        "openai-responses" => has("\"input\"") || has("\"instructions\""),
        // Anthropic: `max_tokens` is REQUIRED here where OpenAI treats it as optional, so requiring
        // both is the strongest marker available at this depth. Same caveat as `cohere`: the OpenAI
        // probe body carries a `max_tokens` too, so a verbatim forward would satisfy this arm and is
        // caught by the ENDPOINT check rather than by this one.
        "anthropic" => has("\"messages\"") && has("\"max_tokens\""),
        "gemini" => has("\"contents\""),
        _ => false,
    }
}

/// The shape check for a request at `path`: Bedrock InvokeModel carries a different body from
/// Converse on the same dialect, so it is told apart by path; every other request is checked
/// exactly as `request_shape_ok` always has.
fn request_shape_ok_at(dialect: &str, path: &str, body: &[u8]) -> bool {
    if dialect == "bedrock" && is_bedrock_invoke(path) {
        invoke_shape_ok(body)
    } else {
        request_shape_ok(dialect, body)
    }
}

/// Anthropic-on-Bedrock InvokeModel request: `anthropic_version` names a Bedrock version (Bedrock
/// rejects the body without it), `max_tokens` is a number, and `messages` is a non-empty array whose
/// every entry has a role and content that is a string or an array of typed blocks. A raw OpenAI chat
/// body forwarded to /invoke fails on the version; a Converse body fails on the version and on its
/// untyped `{"text":…}` blocks. Parsed, so JSON formatting cannot change the verdict.
fn invoke_shape_ok(body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    v["anthropic_version"]
        .as_str()
        .is_some_and(|s| s.starts_with("bedrock-"))
        && v["max_tokens"].is_u64()
        && v["messages"].as_array().is_some_and(|messages| {
            !messages.is_empty()
                && messages.iter().all(|m| {
                    m["role"].is_string()
                        && (m["content"].is_string()
                            || m["content"].as_array().is_some_and(|blocks| {
                                !blocks.is_empty() && blocks.iter().all(|b| b["type"].is_string())
                            }))
                })
        })
}

const DIALECTS: [&str; 7] = [
    "openai",
    "openai-responses",
    "anthropic",
    "gemini",
    "cohere",
    "bedrock",
    "other",
];

/// Per-dialect request record (recording only): request count, whether the last body passed the
/// dialect's shape check, and the last path + a body snippet as evidence.
#[derive(Default, Clone)]
struct DialectRecord {
    count: u64,
    body_ok: bool,
    last_path: String,
    last_snippet: String,
}

type Recorder = std::sync::Mutex<std::collections::HashMap<&'static str, DialectRecord>>;

/// Whether recording is on RIGHT NOW. An atomic rather than the plain `bool` this used to be, because
/// the state is no longer fixed at boot: `/__mock/record` flips it while requests are in flight, and
/// the unrecorded hot path must still pay nothing more than a relaxed load to find that out.
type RecordFlag = std::sync::atomic::AtomicBool;

/// Does the control body ask for recording on or off? `None` for a body that says neither, which is
/// a request the caller got wrong and must be refused rather than defaulted: silently reading an
/// unparseable body as "off" would leave a harness believing it had enabled the recorder it is about
/// to draw a conclusion from, and the conclusion it draws from an empty recorder is about somebody's
/// product.
fn wants_recording(body: &[u8]) -> Option<bool> {
    let has = |needle: &str| body.windows(needle.len()).any(|w| w == needle.as_bytes());
    match (
        has("\"on\":true"),
        has("\"on\": true"),
        has("\"on\":false"),
        has("\"on\": false"),
    ) {
        (true, _, false, false) | (_, true, false, false) => Some(true),
        (false, false, true, _) | (false, false, _, true) => Some(false),
        _ => None,
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// What the v1.2 egress additions share with the handler: the run CA's certificate (when the TLS
/// listener is on) and how many requests per dialect arrived over TLS. Only the TLS listener ever
/// increments these; the plain listener's hot path does not touch them.
#[derive(Default)]
struct Egress {
    ca_pem: Option<String>,
    spki_json: Option<String>,
    tls_requests: [std::sync::atomic::AtomicU64; DIALECTS.len()],
    mcp: mcp::McpState,
}

impl Egress {
    fn count_tls(&self, dialect: &str) {
        if let Some(i) = DIALECTS.iter().position(|d| *d == dialect) {
            self.tls_requests[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

fn state_json(rec: &Recorder, recording: bool, egress: &Egress) -> String {
    let map = rec.lock().unwrap();
    let mut out = format!("{{\"recording\":{recording},\"dialects\":{{");
    for (i, d) in DIALECTS.iter().enumerate() {
        let r = map.get(d).cloned().unwrap_or_default();
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "\"{}\":{{\"count\":{},\"body_ok\":{},\"last_path\":\"{}\",\"last_snippet\":\"{}\"}}",
            d,
            r.count,
            r.body_ok,
            json_escape(&r.last_path),
            json_escape(&r.last_snippet)
        ));
    }
    // Requests per dialect that arrived on the TLS listener, counted whether or not recording is on
    // (a relaxed increment on the TLS path only). The engine reads it before and after a cell's
    // probe to record how the gateway reached the mock (`upstream_transport`).
    out.push_str("},\"tls_requests\":{");
    for (i, d) in DIALECTS.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let n = egress.tls_requests[i].load(std::sync::atomic::Ordering::Relaxed);
        out.push_str(&format!("\"{d}\":{n}"));
    }
    out.push_str("}}");
    out
}

/// One dialect's stream, prebuilt once at boot (Bytes clones are refcount bumps). `head` goes out
/// immediately, then each `delta` after an interval sleep (first delta is unpaced so direct-to-mock
/// TTFT stays near zero), then `tail`.
///
/// The deltas are prebuilt as a VECTOR of `chunks` distinct frames, one per index, with the frame
/// index embedded in the padding text so no two consecutive content frames are byte-identical. This
/// costs nothing on the hot path (still a refcount bump per send) but keeps every gateway fair: a
/// gateway with a repetition/loop guard (e.g. one gateway aborts a stream on identical consecutive
/// chunks) is not tripped by synthetic identical tokens the way a single reused delta would trip it.
struct Lane {
    content_type: &'static str,
    head: Vec<Bytes>,
    deltas: Vec<Bytes>,
    tail: Vec<Bytes>,
}

const SSE: &str = "text/event-stream";

/// Every stream this mock can send, and the one pace they all share.
struct StreamFrames {
    openai: Arc<Lane>,
    responses: Arc<Lane>,
    anthropic: Arc<Lane>,
    gemini: Arc<Lane>,
    cohere: Arc<Lane>,
    cohere_v1: Arc<Lane>,
    bedrock: Arc<Lane>,
    bedrock_invoke: Arc<Lane>,
    chunks: u32,
    interval: Duration,
}

/// `data: <json>` and the blank line that dispatches it.
fn sse_data(json: &str) -> Bytes {
    Bytes::from(format!("data: {json}\n\n"))
}

/// The same with an `event:` line, for the protocols that name their events.
fn sse_event(name: &str, json: &str) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {json}\n\n"))
}

/// An Anthropic Messages stream event by event, as (type, json): the direct API sends it as SSE and
/// Bedrock's InvokeModelWithResponseStream wraps the same documents in its own framing.
fn anthropic_events(id: &str, pads: &[String], chunks: u32) -> [Vec<(&'static str, String)>; 3] {
    [
        vec![
            ("message_start", format!(r#"{{"type":"message_start","message":{{"id":"{id}","type":"message","role":"assistant","model":"mock","content":[],"stop_reason":null,"usage":{{"input_tokens":10,"output_tokens":0}}}}}}"#)),
            ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.to_string()),
        ],
        pads.iter()
            .map(|pad| ("content_block_delta", format!(r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{pad}"}}}}"#)))
            .collect(),
        vec![
            ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#.to_string()),
            ("message_delta", format!(r#"{{"type":"message_delta","delta":{{"stop_reason":"end_turn"}},"usage":{{"output_tokens":{chunks}}}}}"#)),
            ("message_stop", r#"{"type":"message_stop"}"#.to_string()),
        ],
    ]
}

impl StreamFrames {
    fn build(chunks: u32, interval_ms: u64, chunk_bytes: usize) -> Self {
        let width = chunk_bytes.max(1);
        // One distinct payload per frame index: the index (as decimal) followed by 'x' padding to
        // `width` bytes, so frame i differs from frame i-1 but every frame is the same size.
        let pads: Vec<String> = (0..chunks.max(1))
            .map(|i| {
                let tag = i.to_string();
                if tag.len() >= width {
                    // The LOW digits, which always differ between consecutive indices. Keeping the
                    // leading ones made frames 10..19 identical at width 1.
                    tag[tag.len() - width..].to_string()
                } else {
                    let mut s = tag;
                    s.push_str(&"x".repeat(width - s.len()));
                    s
                }
            })
            .collect();
        let each =
            |f: &dyn Fn(&str) -> Bytes| -> Vec<Bytes> { pads.iter().map(|p| f(p)).collect() };
        // What the client receives in total. The closing Responses events repeat it in full.
        let text: String = pads
            .iter()
            .take(chunks as usize)
            .map(String::as_str)
            .collect();

        let [a_head, a_deltas, a_tail] = anthropic_events("msg_x", &pads, chunks);
        let [i_head, i_deltas, i_tail] = anthropic_events("msg_bdrk_x", &pads, chunks);
        let named = |v: Vec<(&'static str, String)>| -> Vec<Bytes> {
            v.iter().map(|(name, json)| sse_event(name, json)).collect()
        };
        let wrapped = |v: Vec<(&'static str, String)>| -> Vec<Bytes> {
            v.iter()
                .map(|(_, json)| eventstream::invoke_chunk(json))
                .collect()
        };

        // The Responses sequence_number counts every event of the stream from 0: four opening events,
        // then the deltas, then the closing four.
        let r_event = |name: &str, seq: usize, rest: &str| {
            sse_event(
                name,
                &format!(r#"{{"type":"{name}","sequence_number":{seq},{rest}}}"#),
            )
        };
        let r_response = |status: &str, output: &str, usage: &str| {
            format!(
                r#""response":{{"id":"resp_x","object":"response","created_at":1,"status":"{status}","model":"mock","output":[{output}],"usage":{usage},"error":null,"incomplete_details":null,"instructions":null,"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","temperature":1.0,"top_p":1.0,"metadata":{{}},"previous_response_id":null,"truncation":"disabled","max_output_tokens":null,"store":false}}"#
            )
        };
        let r_item = |status: &str, content: &str| {
            format!(
                r#"{{"type":"message","id":"msg_x","status":"{status}","role":"assistant","content":[{content}]}}"#
            )
        };
        let r_part =
            |text: &str| format!(r#"{{"type":"output_text","text":"{text}","annotations":[]}}"#);
        let r_at = r#""item_id":"msg_x","output_index":0,"content_index":0"#;
        let r_end = 4 + chunks as usize;
        let r_done = r_item("completed", &r_part(&text));
        let r_usage = format!(
            r#"{{"input_tokens":10,"input_tokens_details":{{"cached_tokens":0,"cache_write_tokens":0}},"output_tokens":{chunks},"output_tokens_details":{{"reasoning_tokens":0}},"total_tokens":{}}}"#,
            u64::from(chunks) + 10
        );

        let gemini = |text: &str, finish: &str, usage: &str| {
            sse_data(&format!(
                r#"{{"candidates":[{{"content":{{"role":"model","parts":[{{"text":"{text}"}}]}}{finish},"index":0}}]{usage},"modelVersion":"mock"}}"#
            ))
        };
        let ndjson = |json: String| Bytes::from(json + "\n");

        StreamFrames {
            openai: Arc::new(Lane {
                content_type: SSE,
                head: vec![sse_data(
                    r#"{"id":"chatcmpl-x","object":"chat.completion.chunk","created":1,"model":"mock","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#,
                )],
                deltas: each(&|pad| {
                    sse_data(&format!(
                        r#"{{"id":"chatcmpl-x","object":"chat.completion.chunk","created":1,"model":"mock","choices":[{{"index":0,"delta":{{"content":"{pad}"}},"finish_reason":null}}]}}"#
                    ))
                }),
                tail: vec![
                    sse_data(
                        r#"{"id":"chatcmpl-x","object":"chat.completion.chunk","created":1,"model":"mock","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                    ),
                    sse_data("[DONE]"),
                ],
            }),
            responses: Arc::new(Lane {
                content_type: SSE,
                head: vec![
                    r_event(
                        "response.created",
                        0,
                        &r_response("in_progress", "", "null"),
                    ),
                    r_event(
                        "response.in_progress",
                        1,
                        &r_response("in_progress", "", "null"),
                    ),
                    r_event(
                        "response.output_item.added",
                        2,
                        &format!(r#""output_index":0,"item":{}"#, r_item("in_progress", "")),
                    ),
                    r_event(
                        "response.content_part.added",
                        3,
                        &format!(r#"{r_at},"part":{}"#, r_part("")),
                    ),
                ],
                deltas: pads
                    .iter()
                    .enumerate()
                    .map(|(i, pad)| {
                        r_event(
                            "response.output_text.delta",
                            4 + i,
                            &format!(r#"{r_at},"delta":"{pad}","logprobs":[]"#),
                        )
                    })
                    .collect(),
                tail: vec![
                    r_event(
                        "response.output_text.done",
                        r_end,
                        &format!(r#"{r_at},"text":"{text}","logprobs":[]"#),
                    ),
                    r_event(
                        "response.content_part.done",
                        r_end + 1,
                        &format!(r#"{r_at},"part":{}"#, r_part(&text)),
                    ),
                    r_event(
                        "response.output_item.done",
                        r_end + 2,
                        &format!(r#""output_index":0,"item":{r_done}"#),
                    ),
                    r_event(
                        "response.completed",
                        r_end + 3,
                        &r_response("completed", &r_done, &r_usage),
                    ),
                ],
            }),
            anthropic: Arc::new(Lane {
                content_type: SSE,
                head: named(a_head),
                deltas: named(a_deltas),
                tail: named(a_tail),
            }),
            // Gemini has no opening event: its first chunk already carries text.
            gemini: Arc::new(Lane {
                content_type: SSE,
                head: Vec::new(),
                deltas: each(&|pad| gemini(pad, "", "")),
                tail: vec![gemini(
                    "",
                    r#","finishReason":"STOP""#,
                    &format!(
                        r#","usageMetadata":{{"promptTokenCount":10,"candidatesTokenCount":{chunks},"totalTokenCount":{}}}"#,
                        u64::from(chunks) + 10
                    ),
                )],
            }),
            cohere: Arc::new(Lane {
                content_type: SSE,
                head: vec![
                    sse_event(
                        "message-start",
                        r#"{"type":"message-start","id":"x","delta":{"message":{"role":"assistant","content":[],"tool_plan":"","tool_calls":[],"citations":[]}}}"#,
                    ),
                    sse_event(
                        "content-start",
                        r#"{"type":"content-start","index":0,"delta":{"message":{"content":{"type":"text","text":""}}}}"#,
                    ),
                ],
                deltas: each(&|pad| {
                    sse_event(
                        "content-delta",
                        &format!(
                            r#"{{"type":"content-delta","index":0,"delta":{{"message":{{"content":{{"text":"{pad}"}}}}}}}}"#
                        ),
                    )
                }),
                tail: vec![
                    sse_event("content-end", r#"{"type":"content-end","index":0}"#),
                    sse_event(
                        "message-end",
                        &format!(
                            r#"{{"type":"message-end","delta":{{"finish_reason":"COMPLETE","usage":{{"billed_units":{{"input_tokens":10,"output_tokens":{chunks}}},"tokens":{{"input_tokens":10,"output_tokens":{chunks}}}}}}}}}"#
                        ),
                    ),
                ],
            }),
            cohere_v1: Arc::new(Lane {
                content_type: "application/stream+json",
                head: vec![ndjson(
                    r#"{"is_finished":false,"event_type":"stream-start","generation_id":"x"}"#
                        .to_string(),
                )],
                deltas: each(&|pad| {
                    ndjson(format!(
                        r#"{{"is_finished":false,"event_type":"text-generation","text":"{pad}"}}"#
                    ))
                }),
                tail: vec![ndjson(format!(
                    r#"{{"is_finished":true,"event_type":"stream-end","finish_reason":"COMPLETE","response":{{"response_id":"x","generation_id":"x","text":"{text}","finish_reason":"COMPLETE","meta":{{"api_version":{{"version":"1"}},"tokens":{{"input_tokens":10,"output_tokens":{chunks}}},"billed_units":{{"input_tokens":10,"output_tokens":{chunks}}}}}}}}}"#
                ))],
            }),
            // A real ConverseStream opens a text block with its first delta; contentBlockStart is for
            // tool use.
            bedrock: Arc::new(Lane {
                content_type: eventstream::CONTENT_TYPE,
                head: vec![eventstream::event(
                    "messageStart",
                    r#"{"role":"assistant"}"#,
                )],
                deltas: each(&|pad| {
                    eventstream::event(
                        "contentBlockDelta",
                        &format!(r#"{{"contentBlockIndex":0,"delta":{{"text":"{pad}"}}}}"#),
                    )
                }),
                tail: vec![
                    eventstream::event("contentBlockStop", r#"{"contentBlockIndex":0}"#),
                    eventstream::event("messageStop", r#"{"stopReason":"end_turn"}"#),
                    eventstream::event(
                        "metadata",
                        &format!(
                            r#"{{"usage":{{"inputTokens":10,"outputTokens":{chunks},"totalTokens":{}}},"metrics":{{"latencyMs":1}}}}"#,
                            u64::from(chunks) + 10
                        ),
                    ),
                ],
            }),
            bedrock_invoke: Arc::new(Lane {
                content_type: eventstream::CONTENT_TYPE,
                head: wrapped(i_head),
                deltas: wrapped(i_deltas),
                tail: wrapped(i_tail),
            }),
            chunks,
            interval: Duration::from_millis(interval_ms),
        }
    }
}

/// The stream this request asked for, or `None` for a request that wants one JSON document.
///
/// Asked the way each provider's own API is asked, so the routing mirrors `body_for`: the path decides
/// for Gemini and Bedrock, the body's `stream` flag for the rest. Gemini without `alt=sse` answers a
/// JSON array on the real API; no gateway in the field asks for that, so it gets the plain document.
fn stream_lane<'a>(
    frames: &'a StreamFrames,
    path: &str,
    query: Option<&str>,
    body: &[u8],
) -> Option<&'a Arc<Lane>> {
    if path.ends_with("/models") || path.contains("/models?") {
        return None;
    }
    let asked = wants_stream(body);
    match dialect_for(path) {
        "bedrock" if path.ends_with("/invoke-with-response-stream") => Some(&frames.bedrock_invoke),
        "bedrock" => path
            .ends_with("/converse-stream")
            .then_some(&frames.bedrock),
        "gemini" => {
            let sse = query.is_some_and(|q| q.split('&').any(|p| p == "alt=sse"));
            (sse && path.ends_with(":streamGenerateContent")).then_some(&frames.gemini)
        }
        "openai-responses" => asked.then_some(&frames.responses),
        "anthropic" => asked.then_some(&frames.anthropic),
        "cohere" if path.contains("/v2/chat") => asked.then_some(&frames.cohere),
        "cohere" => asked.then_some(&frames.cohere_v1),
        // The openai chat path, and the unrecognized paths `body_for` answers as openai.
        _ => asked.then_some(&frames.openai),
    }
}

/// Does the request body ask for streaming? Cheap substring scan - no JSON parse on the hot path -
/// that takes whatever whitespace JSON allows around the colon.
fn wants_stream(body: &[u8]) -> bool {
    const KEY: &[u8] = b"\"stream\"";
    body.windows(KEY.len()).enumerate().any(|(i, w)| {
        w == KEY
            && body[i + KEY.len()..]
                .trim_ascii_start()
                .strip_prefix(b":")
                .is_some_and(|v| v.trim_ascii_start().starts_with(b"true"))
    })
}

// Same cap engine/src/http.rs enforces on the client side (MAX_BODY_BYTES there). A gateway (or a
// bug in one) sending an enormous body must not exhaust this process's memory across an 8-hour run.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

type OutBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

// How long the spawned SSE writer waits on a single tx.send before giving up on a stalled peer.
// A peer whose TCP connection stalls without closing never drains the channel, so an unbounded
// .send().await would leak this task for the rest of the 8-hour run. Overridable in test builds so
// the timeout test doesn't need to burn the production duration.
#[cfg(not(test))]
const SSE_SEND_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const SSE_SEND_TIMEOUT: Duration = Duration::from_millis(50);

/// Send one SSE frame, giving up after SSE_SEND_TIMEOUT. Returns false on either a closed receiver
/// (peer gone, the pre-existing case) or a timed-out send (peer stalled without closing, the new
/// case) - both mean the caller must stop writing rather than block this task forever.
async fn send_frame(
    tx: &tokio::sync::mpsc::Sender<Result<Frame<Bytes>, Infallible>>,
    frame: Bytes,
) -> bool {
    matches!(
        tokio::time::timeout(SSE_SEND_TIMEOUT, tx.send(Ok(Frame::data(frame)))).await,
        Ok(Ok(()))
    )
}

/// Send one lane, pacing its deltas at `interval`.
fn stream_response(
    lane: Arc<Lane>,
    chunks: u32,
    interval: Duration,
    ttft_ms: u64,
) -> Response<OutBody> {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(8);
    let content_type = lane.content_type;
    tokio::spawn(async move {
        if ttft_ms > 0 {
            tokio::time::sleep(Duration::from_millis(ttft_ms)).await;
        }
        for f in &lane.head {
            if !send_frame(&tx, f.clone()).await {
                return;
            }
        }
        // `chunks` of 0 sends none of the (never empty) delta vector. The frames are distinct per
        // index (index embedded in the pad) so a gateway repeat-guard is fair.
        for (i, delta) in lane.deltas.iter().take(chunks as usize).enumerate() {
            if i > 0 {
                tokio::time::sleep(interval).await;
            }
            if !send_frame(&tx, delta.clone()).await {
                return;
            }
        }
        for f in &lane.tail {
            if !send_frame(&tx, f.clone()).await {
                return;
            }
        }
    });
    Response::builder()
        .header("content-type", content_type)
        .header("cache-control", "no-cache")
        .body(StreamBody::new(ReceiverStream::new(rx)).boxed())
        .unwrap()
}

async fn handle(
    req: Request<Incoming>,
    ttft_ms: u64,
    frames: Arc<StreamFrames>,
    recorder: Arc<Recorder>,
    recording: Arc<RecordFlag>,
    egress: Arc<Egress>,
    over_tls: bool,
) -> Result<Response<OutBody>, Infallible> {
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let is_post = req.method() == hyper::Method::POST;
    if over_tls {
        egress.count_tls(recorded_dialect(is_post, &path));
    }
    // The run CA's certificate, for the engine to add to the gateway's trust bundle. 404 when the
    // TLS listener is off, so a caller can tell "no HTTPS on this mock" from an empty answer.
    if path == "/__mock/ca" {
        return Ok(match &egress.ca_pem {
            Some(pem) => Response::builder()
                .header("content-type", "application/x-pem-file")
                .body(Full::new(Bytes::from(pem.clone())).boxed())
                .unwrap(),
            None => Response::builder()
                .status(hyper::StatusCode::NOT_FOUND)
                .body(Full::new(Bytes::from_static(b"no tls listener")).boxed())
                .unwrap(),
        });
    }
    if path == "/__mock/spki" {
        return Ok(match &egress.spki_json {
            Some(spki) => Response::builder()
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(spki.clone())).boxed())
                .unwrap(),
            None => Response::builder()
                .status(hyper::StatusCode::NOT_FOUND)
                .body(Full::new(Bytes::from_static(b"no tls listener")).boxed())
                .unwrap(),
        });
    }
    // Matrix-runner control endpoints - served whether or not recording is on, so the runner can tell
    // recording apart from "no requests arrived" (state carries a `recording` flag).
    if path == "/__mock/state" {
        let on = recording.load(std::sync::atomic::Ordering::Relaxed);
        let is_mcp_query = query
            .as_deref()
            .is_some_and(|q| q.split('&').any(|p| p == "suite=mcp"));
        let doc = if is_mcp_query {
            let base = state_json(&recorder, on, &egress);
            let trimmed = base.strip_suffix('}').unwrap_or(&base);
            format!("{trimmed},\"mcp\":{}}}", egress.mcp.state_fragment_json())
        } else {
            state_json(&recorder, on, &egress)
        };
        return Ok(Response::builder()
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(doc)).boxed())
            .unwrap());
    }
    if path == "/__mock/reset" {
        recorder.lock().unwrap().clear();
        egress.mcp.reset();
        return Ok(Response::builder()
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(b"{\"ok\":true}")).boxed())
            .unwrap());
    }
    // TURN RECORDING ON AND OFF WHILE THE MOCK RUNS. The harness needs the recorder for one request
    // per cell and drives millions more through this process for its load windows; leaving recording
    // on for those would slow the mock, and the mock's own throughput is the reference every
    // gateway's number is judged against, so it would understate every published number, with nothing
    // to flag it. A body that says neither on nor off is REFUSED rather than defaulted: a caller who
    // believes it enabled the recorder and did not would read an empty record as a gateway failing to
    // translate.
    if path == "/__mock/record" {
        let body = match Limited::new(req.into_body(), MAX_BODY_BYTES)
            .collect()
            .await
        {
            Ok(c) => c.to_bytes(),
            Err(_) => Bytes::new(),
        };
        return Ok(match wants_recording(&body) {
            Some(on) => {
                recording.store(on, std::sync::atomic::Ordering::Relaxed);
                Response::builder()
                    .header("content-type", "application/json")
                    .body(Full::new(Bytes::from(format!("{{\"ok\":true,\"recording\":{on}}}"))).boxed())
                    .unwrap()
            }
            None => Response::builder()
                .status(hyper::StatusCode::BAD_REQUEST)
                .header("content-type", "application/json")
                .body(
                    Full::new(Bytes::from_static(
                        b"{\"ok\":false,\"error\":\"body must say {\\\"on\\\":true} or {\\\"on\\\":false}\"}",
                    ))
                    .boxed(),
                )
                .unwrap(),
        });
    }
    if mcp::is_mcp_path(&path) {
        let method = req.method().clone();
        let headers = req.headers().clone();
        let reqbody = match Limited::new(req.into_body(), MAX_BODY_BYTES)
            .collect()
            .await
        {
            Ok(c) => c.to_bytes(),
            Err(_) => {
                return Ok(Response::builder()
                    .status(hyper::StatusCode::PAYLOAD_TOO_LARGE)
                    .header("content-type", "application/json")
                    .body(
                        Full::new(Bytes::from_static(b"{\"error\":\"payload too large\"}")).boxed(),
                    )
                    .unwrap());
            }
        };
        return Ok(mcp::handle_mcp(
            &method,
            &path,
            query.as_deref(),
            &headers,
            &reqbody,
            &egress.mcp,
            mcp::McpConfig {
                ttft_ms,
                stream_chunks: frames.chunks,
                stream_interval: frames.interval,
            },
        )
        .await);
    }
    let body = if path.ends_with("/v1/models") && req.headers().contains_key("anthropic-version") {
        MODELS_ANTHROPIC
    } else {
        body_for(&path)
    };
    // Drain the request body so the connection stays keep-alive; only the stream flag is looked at.
    // Capped at MAX_BODY_BYTES: an unbounded read here lets one oversized (or buggy) gateway request
    // exhaust this process's memory over an 8-hour run.
    let reqbody = match Limited::new(req.into_body(), MAX_BODY_BYTES)
        .collect()
        .await
    {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return Ok(Response::builder()
                .status(hyper::StatusCode::PAYLOAD_TOO_LARGE)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(b"{\"error\":\"payload too large\"}")).boxed())
                .unwrap());
        }
    };
    if recording.load(std::sync::atomic::Ordering::Relaxed) {
        // THE SHAPE CHECK AND THE ALLOCATIONS HAPPEN OUTSIDE THE LOCK. They used to happen inside it,
        // which held a process-wide mutex across a substring scan of the body plus two heap
        // allocations on every request - a serialization point in the one process whose throughput is
        // the reference every gateway's number is judged against. The critical section is now three
        // moves.
        let d = recorded_dialect(is_post, &path);
        let body_ok = request_shape_ok_at(d, &path, &reqbody);
        let last_path = path.clone();
        let last_snippet = String::from_utf8_lossy(&reqbody[..reqbody.len().min(200)]).into_owned();
        let mut map = recorder.lock().unwrap();
        let r = map.entry(d).or_default();
        r.count += 1;
        r.body_ok = body_ok;
        r.last_path = last_path;
        r.last_snippet = last_snippet;
    }
    if let Some(lane) = stream_lane(&frames, &path, query.as_deref(), &reqbody) {
        return Ok(stream_response(
            lane.clone(),
            frames.chunks,
            frames.interval,
            ttft_ms,
        ));
    }
    if ttft_ms > 0 {
        tokio::time::sleep(Duration::from_millis(ttft_ms)).await;
    }
    Ok(Response::builder()
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from_static(body)).boxed())
        .unwrap())
}

/// A numeric env knob: unset or blank takes the default, a value is trimmed (the engine trims the
/// same knobs), and a value that is set but does not parse refuses to start.
fn env_knob<T: std::str::FromStr>(name: &str, default: T) -> T
where
    T::Err: std::fmt::Display,
{
    match std::env::var(name) {
        Err(_) => default,
        Ok(v) if v.trim().is_empty() => default,
        Ok(v) => match v.trim().parse() {
            Ok(n) => n,
            Err(e) => refuse_knob(name, &v, &e.to_string()),
        },
    }
}

/// Exit non-zero on a setting the mock cannot honour, before it binds or serves anything.
fn refuse_knob(name: &str, value: &str, why: &str) -> ! {
    eprintln!("mock: {name}={value:?} is not usable ({why}); refusing to start on a setting it cannot honour");
    std::process::exit(2)
}

/// The listen(2) backlog the mock asks for. `TcpListener::bind` asks for 1024, and a gateway that
/// does not pool upstream connections opens about one mock connection per in-flight request, so at
/// high concurrency a 1024 queue overflows and the dropped SYNs are charged to the gateway. The
/// kernel caps this at net.core.somaxconn, which the rig raises to the same value and records.
const LISTEN_BACKLOG: u32 = 65_535;

/// Bind with SO_REUSEADDR (as `TcpListener::bind` does on unix) and an explicit LISTEN_BACKLOG.
fn bind_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = if addr.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    socket.listen(LISTEN_BACKLOG)
}

/// The plain listener's port: `-port`/`--port`, or 8000 when neither is given. A flag with no value,
/// or one that is not a port, is the caller's to refuse (the value and why): defaulting it left the
/// mock listening where nobody looks for it, and so would 0, which asks the kernel to pick one.
fn port_arg(args: &[String]) -> Result<u16, (&str, String)> {
    let Some(i) = args.iter().position(|a| a == "-port" || a == "--port") else {
        return Ok(8000);
    };
    let Some(v) = args.get(i + 1) else {
        return Err(("", "a value is required".to_string()));
    };
    match v.trim().parse::<u16>() {
        Ok(p) if p != 0 => Ok(p),
        Ok(_) => Err((v.as_str(), "port 0".to_string())),
        Err(e) => Err((v.as_str(), e.to_string())),
    }
}

/// Concurrent streams allowed on one HTTP/2 connection. hyper's default is 200, and a gateway that
/// multiplexes everything onto one connection queues the rest inside itself, which publishes the
/// mock's cap as the gateway's ceiling. Above the host's own connection ceiling (32,768), so it never
/// binds; a number rather than no limit, because a client told of no limit may assume a low one.
const MAX_H2_STREAMS: u32 = 65_536;

/// The one connection builder behind both listeners.
fn conn_builder() -> auto::Builder<TokioExecutor> {
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder.http2().max_concurrent_streams(MAX_H2_STREAMS);
    builder
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    // The tree this binary was built from, from the same build.rs stamp as the engine.
    if args.len() == 2 && args[1] == "build-commit" {
        println!("{}", env!("OTB_SOURCE_COMMIT"));
        return;
    }
    if args.len() == 2 && args[1] == "engine-commit" {
        println!("{}", env!("OTB_ENGINE_COMMIT"));
        return;
    }
    let port = port_arg(&args).unwrap_or_else(|(v, why)| refuse_knob("--port", v, &why));
    // TRIMMED, for the reason the block below spells out at length: this knob sat three lines above a
    // comment explaining that exact bug for its neighbours and did not have the fix itself. A value
    // carrying whitespace - a shell export, a CI variable, a generated env file's trailing newline -
    // made `parse()` fail, `.ok()` swallow it, and the mock silently keep 0 while the operator believed
    // the TTFT they set was in effect.
    //
    // AND STRICT: a value that is set but does not parse refuses to start (env_knob) instead of
    // `.ok()` swallowing it into the default, which ran the mock at a pace nobody asked for.
    let ttft_ms: u64 = env_knob("MOCK_TTFT_MS", 0);
    // TRIMMED, BECAUSE THE ENGINE TRIMS. These knobs are read on BOTH sides of the measurement: the
    // mock paces frames by them, and the engine reads MOCK_STREAM_INTERVAL_MS to know what pace to
    // judge a stall against. The engine's reader is `v.trim().parse()`; this one was `v.parse()`, so a
    // value carrying any whitespace - trivially easy through a shell export or a CI variable - made the
    // mock silently keep its DEFAULT while the engine believed the new number. Nothing reports that:
    // the two sides simply measure against different cadences, and every streaming rung is then judged
    // by a pace nothing is producing. One truth read two ways is the drift this repo keeps finding.
    let s_chunks: u32 = env_knob("MOCK_STREAM_CHUNKS", 64);
    let s_interval: u64 = env_knob("MOCK_STREAM_INTERVAL_MS", 20);
    let s_bytes: usize = env_knob("MOCK_STREAM_CHUNK_BYTES", 16);
    let frames = Arc::new(StreamFrames::build(s_chunks, s_interval, s_bytes));
    // The STARTING state only. `/__mock/record` changes it at runtime, which is how the harness keeps
    // its load windows running against exactly the mock behaviour every previously published number
    // was taken against.
    let recording: Arc<RecordFlag> = Arc::new(RecordFlag::new(
        std::env::var("MOCK_RECORD")
            .map(|v| v == "1")
            .unwrap_or(false),
    ));
    let recorder: Arc<Recorder> = Arc::new(Recorder::default());

    // v1.2 egress: both off unless asked for, so a mock started the v1.1 way is the v1.1 mock.
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .map(|i| match args.get(i + 1) {
                Some(v) => v.clone(),
                None => refuse_knob(name, "", "a value is required"),
            })
    };
    let tls_port: Option<u16> = flag("--tls-port").map(|v| match v.trim().parse::<u16>() {
        Ok(p) if p != 0 => p,
        Ok(_) => refuse_knob("--tls-port", &v, "port 0"),
        Err(e) => refuse_knob("--tls-port", &v, &e.to_string()),
    });
    let dns_addr: Option<SocketAddr> = flag("--dns").map(|v| match v.trim().parse() {
        Ok(a) => a,
        Err(e) => refuse_knob("--dns", &v, &format!("{e}")),
    });
    let run_ca = match tls_port {
        None => None,
        Some(_) => match tls::RunCa::generate() {
            Ok(ca) => Some(Arc::new(ca)),
            Err(e) => refuse_knob("--tls-port", "", &e),
        },
    };
    let egress = Arc::new(Egress {
        ca_pem: run_ca.as_ref().map(|ca| ca.ca_pem().to_string()),
        spki_json: run_ca.as_ref().map(|ca| ca.spki_json()),
        ..Egress::default()
    });

    // Bind 0.0.0.0 (not just loopback) so container-networked gateways (Arch via host.docker.internal,
    // Envoy AI via the kind bridge IP) can reach the mock; the loopback path 127.0.0.1 that the
    // --network-host and native gateways use is unchanged.
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    // Retry the bind for up to 20s on failure: the harness may relaunch the mock (after pkill'ing the
    // previous one) before the old process has released the port, so a transient EADDRINUSE here must
    // not be fatal on the first try. THIS RETRY IS THE DEFENCE: the runner kills the old mock and
    // sleeps a second, and nothing waits for the port itself. Still fatal if the port never frees
    // within the deadline.
    let listener = bind_retrying(addr).await;
    eprintln!("mock listening on {addr} (ttft={ttft_ms}ms, proto=h1+h2c, stream={s_chunks}x{s_bytes}B@{s_interval}ms on stream:true) - OpenAI/Responses/Anthropic/Gemini/Bedrock/Cohere");
    // Backstop against unbounded in-flight connections over an 8-hour run (a leak or a runaway
    // client), not a tight operational limit.
    //
    // THE OLD JUSTIFICATION IS VOID AND THE CAP CAN NOW BIND. It read "OTB_MAX_CONC's own ceiling
    // elsewhere in this repo defaults to 512, so this is set far above anything the benchmark's own
    // concurrency produces". That default is gone: `otb.rs` now defaults max_conc to
    // `host_connection_ceiling()`, which on the bench box (ip_local_port_range 16384-65535) is 32,768 -
    // above this cap, not far below it.
    //
    // Why that matters here rather than being a tidy-up: a gateway that does NOT pool upstream
    // connections opens roughly one mock connection per in-flight request. At the top of the ladder
    // that exceeds 20,000, the accept loop parks on `acquire_owned().await`, and every further connect
    // either stalls until CONNECT_BUDGET or completes seconds late - and the load generator charges all
    // of that to the GATEWAY. A cap on the reference instrument that binds during a measurement stops
    // being a backstop and becomes part of the number.
    //
    // Raised to sit above the host's own connection ceiling so it is once again the thing it claims to
    // be: reachable only by a leak, never by the benchmark running as designed.
    let conn_permits = Arc::new(tokio::sync::Semaphore::new(40_000));
    if let Some(dns) = dns_addr {
        if let Err(e) = dns::start(dns).await {
            refuse_knob("--dns", &dns.to_string(), &e);
        }
    }
    if let (Some(port), Some(ca)) = (tls_port, run_ca) {
        let config = match tls::server_config(ca) {
            Ok(c) => Arc::new(c),
            Err(e) => refuse_knob("--tls-port", &port.to_string(), &e),
        };
        let tls_addr = SocketAddr::from(([0, 0, 0, 0], port));
        let tls_listener = bind_retrying(tls_addr).await;
        eprintln!("mock tls listening on {tls_addr} (TLS 1.3, per-SNI certificates from this run's CA, same routes)");
        tokio::spawn(serve_tls(
            tls_listener,
            tokio_rustls::TlsAcceptor::from(config),
            conn_permits.clone(),
            ttft_ms,
            frames.clone(),
            recorder.clone(),
            recording.clone(),
            egress.clone(),
        ));
    }
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                // Back off briefly: a persistent accept error (EMFILE/ENFILE) returns at once, and
                // retrying immediately spins a core the gateway under test is competing for.
                eprintln!("mock: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        // Wait for a permit before accepting further work: caps concurrent in-flight connections so
        // a leak or a runaway client can't accumulate unboundedly over an 8-hour run. acquire_owned
        // only fails if the semaphore is closed, which never happens here.
        let permit = match conn_permits.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => continue,
        };
        let _ = stream.set_nodelay(true);
        let io = TokioIo::new(stream);
        let frames = frames.clone();
        let recorder = recorder.clone();
        let recording = recording.clone();
        let egress = egress.clone();
        tokio::spawn(async move {
            // Held for the life of the connection; dropped (releasing the permit) when this task ends.
            let _permit = permit;
            // auto::Builder sniffs the HTTP/2 preface and serves h2c to clients that speak it, h1 to
            // those that don't - so gateways that multiplex to the upstream (like a real HTTP/2
            // provider) exercise that path, while h1-only gateways are served exactly as before. No
            // TLS: keeps the mock cheap so it stays off the critical path. (An opt-in TLS+ALPN variant
            // can be added later for a separate full-realism column.)
            let _ = conn_builder()
                .serve_connection(
                    io,
                    service_fn(move |r| {
                        handle(
                            r,
                            ttft_ms,
                            frames.clone(),
                            recorder.clone(),
                            recording.clone(),
                            egress.clone(),
                            false,
                        )
                    }),
                )
                .await;
        });
    }
}

/// Bind with the plain listener's retry: the harness may relaunch the mock before the old process
/// has released the port. Fatal if the port never frees within 20s.
async fn bind_retrying(addr: SocketAddr) -> TcpListener {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match bind_listener(addr) {
            Ok(l) => break l,
            Err(e) if std::time::Instant::now() < deadline => {
                eprintln!("mock: bind {addr} failed ({e}); the previous mock may still hold the port - retrying");
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            Err(e) => panic!("mock: could not bind {addr} within 20s: {e}"),
        }
    }
}

/// How long a TLS client gets to complete its handshake before the connection is dropped, so a peer
/// that connects and stalls cannot hold a permit for the rest of the run.
const TLS_HANDSHAKE_BUDGET: Duration = Duration::from_secs(10);

/// The TLS listener's accept loop: the plain loop's shape, with a handshake in front and the same
/// handler behind it (flagged `over_tls` so its requests are counted).
#[allow(clippy::too_many_arguments)]
async fn serve_tls(
    listener: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    conn_permits: Arc<tokio::sync::Semaphore>,
    ttft_ms: u64,
    frames: Arc<StreamFrames>,
    recorder: Arc<Recorder>,
    recording: Arc<RecordFlag>,
    egress: Arc<Egress>,
) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("mock tls: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let permit = match conn_permits.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => continue,
        };
        let _ = stream.set_nodelay(true);
        let acceptor = acceptor.clone();
        let frames = frames.clone();
        let recorder = recorder.clone();
        let recording = recording.clone();
        let egress = egress.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let tls =
                match tokio::time::timeout(TLS_HANDSHAKE_BUDGET, acceptor.accept(stream)).await {
                    Ok(Ok(t)) => t,
                    // Said, because a gateway refusing our certificate shows up here first (its own
                    // error then reaches the cell's evidence through the gateway's answer).
                    Ok(Err(e)) => {
                        eprintln!("mock tls: handshake from {peer} failed: {e}");
                        return;
                    }
                    Err(_) => {
                        eprintln!("mock tls: handshake from {peer} timed out");
                        return;
                    }
                };
            let _ = conn_builder()
                .serve_connection(
                    TokioIo::new(tls),
                    service_fn(move |r| {
                        handle(
                            r,
                            ttft_ms,
                            frames.clone(),
                            recorder.clone(),
                            recording.clone(),
                            egress.clone(),
                            true,
                        )
                    }),
                )
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        body_for, conn_builder, dialect_for, handle, invoke_shape_ok, is_bedrock_invoke,
        json_escape, models_for, port_arg, request_shape_ok, request_shape_ok_at, send_frame,
        state_json, stream_lane, stream_response, wants_recording, wants_stream, Arc, BodyExt,
        Bytes, Duration, Egress, Frame, Lane, RecordFlag, Recorder, StreamFrames, ANTHROPIC,
        BEDROCK_INVOKE, DIALECTS, MAX_BODY_BYTES, OPENAI, SSE_SEND_TIMEOUT,
    };
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// `handle` on a loopback port, behind the same connection builder `main` serves it with.
    async fn serve_mock(ttft_ms: u64, recording: bool) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let frames = Arc::new(StreamFrames::build(1, 0, 1));
        let recorder: Arc<Recorder> = Arc::default();
        let recording = Arc::new(RecordFlag::new(recording));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let frames = frames.clone();
                let recorder = recorder.clone();
                let recording = recording.clone();
                tokio::spawn(async move {
                    let _ = conn_builder()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |r| {
                                handle(
                                    r,
                                    ttft_ms,
                                    frames.clone(),
                                    recorder.clone(),
                                    recording.clone(),
                                    Arc::default(),
                                    false,
                                )
                            }),
                        )
                        .await;
                });
            }
        });
        addr
    }

    /// One HTTP/1.1 request on its own connection, returning the raw response.
    async fn call(addr: std::net::SocketAddr, method: &str, path: &str, body: &str) -> String {
        call_with(addr, method, path, "", body).await
    }

    /// `call` with extra header lines, each ending in CRLF.
    async fn call_with(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        headers: &str,
        body: &str,
    ) -> String {
        let mut c = match TcpStream::connect(addr).await {
            Ok(c) => c,
            Err(e) => panic!("test client connect must succeed: {e}"),
        };
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        if let Err(e) = c.write_all(req.as_bytes()).await {
            panic!("writing the request must succeed: {e}");
        }
        let mut resp = Vec::new();
        if let Err(e) = c.read_to_end(&mut resp).await {
            panic!("reading the response must succeed: {e}");
        }
        String::from_utf8_lossy(&resp).into_owned()
    }

    // The mock must serve every dialect identically and the matrix's leg-3 body_ok must PROVE the
    // gateway spoke that dialect's request shape. These tests pin request_shape_ok per dialect,
    // including rejecting an unconverted OpenAI body on the bedrock/cohere legs.

    #[test]
    fn openai_accepts_messages() {
        assert!(request_shape_ok(
            "openai",
            br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#
        ));
        assert!(!request_shape_ok(
            "openai",
            br#"{"model":"m","input":"hi"}"#
        ));
    }

    #[test]
    fn bedrock_requires_converse_content_blocks_not_raw_openai() {
        // real Converse egress (the harness's bedrock ingress probe shape): messages with {"text":…}
        // content BLOCKS -> ok
        assert!(request_shape_ok(
            "bedrock",
            br#"{"messages":[{"role":"user","content":[{"text":"hello"}]}]}"#
        ));
        // an inferenceConfig marker also proves Converse
        assert!(request_shape_ok(
            "bedrock",
            br#"{"messages":[{"role":"user","content":[{"text":"x"}]}],"inferenceConfig":{"maxTokens":16}}"#
        ));
        // a RAW OpenAI chat body forwarded to /converse without building the Converse shape:
        // messages present but content is a plain string -> must be REJECTED
        assert!(!request_shape_ok(
            "bedrock",
            br#"{"model":"m","messages":[{"role":"user","content":"hello"}]}"#
        ));
    }

    #[test]
    fn bedrock_request_validation_ignores_json_whitespace() {
        assert!(request_shape_ok(
            "bedrock",
            br#"{ "messages": [ { "role": "user", "content": [ { "text": "hello" } ] } ] }"#
        ));
        // an inferenceConfig alone does not make plain-string content Converse
        assert!(!request_shape_ok(
            "bedrock",
            br#"{"messages":[{"content":"hello"}],"inferenceConfig":{"maxTokens":16}}"#
        ));
    }

    #[test]
    fn cohere_accepts_v2_and_v1_shapes() {
        assert!(request_shape_ok(
            "cohere",
            br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#
        )); // v2 chat
        assert!(request_shape_ok(
            "cohere",
            br#"{"message":"hi","chat_history":[]}"#
        )); // v1 chat
        assert!(!request_shape_ok("cohere", br#"{"input":"hi"}"#));
    }

    #[test]
    fn anthropic_requires_messages_and_max_tokens() {
        assert!(request_shape_ok(
            "anthropic",
            br#"{"model":"m","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#
        ));
        assert!(!request_shape_ok(
            "anthropic",
            br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#
        ));
    }

    #[test]
    fn responses_and_gemini_markers() {
        assert!(request_shape_ok("openai-responses", br#"{"input":"hi"}"#));
        assert!(request_shape_ok(
            "openai-responses",
            br#"{"instructions":"be brief"}"#
        ));
        assert!(request_shape_ok(
            "gemini",
            br#"{"contents":[{"parts":[{"text":"hi"}]}]}"#
        ));
        assert!(!request_shape_ok("gemini", br#"{"messages":[]}"#));
    }

    #[test]
    fn unknown_dialect_never_ok() {
        assert!(!request_shape_ok("other", br#"{"messages":[]}"#));
    }

    // ── response-body routing ───────────────────────────────────────────────────────────────────
    //
    // Every provider base URL points at this one mock, so the PATH is the only thing that says which
    // dialect a gateway forwarded in. Answering the wrong dialect's JSON is not a visible failure:
    // the gateway gets a 200 and either forwards a body its client cannot parse, or errors on the
    // parse and the cell is published as a gateway defect that is really ours.

    #[test]
    fn every_dialect_endpoint_is_answered_in_its_own_shape() {
        // Markers unique to each dialect's response body, so this checks the ROUTING and not just
        // that some JSON came back.
        for (path, marker) in [
            ("/v1/chat/completions", "chat.completion"),
            ("/v1/responses", "\"output\":["),
            ("/v1/messages", "\"stop_reason\":\"end_turn\""),
            ("/v1beta/models/m:generateContent", "candidates"),
            ("/model/m/converse", "stopReason"),
            ("/v2/chat", "\"message\":{"),
            ("/v1/chat", "\"meta\":{\"api_version\":{\"version\":\"1\"}"),
        ] {
            let body = String::from_utf8_lossy(body_for(path)).into_owned();
            assert!(
                body.contains(marker),
                "{path} must answer its own dialect, got {body}"
            );
        }
    }

    // Responses adapters deserialize usage detail objects and the full response envelope; a body
    // without them is a mock defect that would be published as a gateway conversion failure.
    #[test]
    fn the_responses_body_carries_usage_details_and_the_full_envelope() {
        let body = String::from_utf8_lossy(body_for("/v1/responses")).into_owned();
        for field in [
            "\"input_tokens_details\"",
            "\"output_tokens_details\"",
            "\"tool_choice\"",
            "\"truncation\"",
        ] {
            assert!(body.contains(field), "responses body lacks {field}: {body}");
        }
    }

    // `metrics.latencyMs` is a documented member of a Converse response; a gateway that decodes
    // strictly refuses a reply without it, and the cell is charged to the gateway.
    #[test]
    fn the_converse_body_carries_its_documented_members() {
        let v: serde_json::Value =
            serde_json::from_slice(body_for("/model/m/converse")).expect("valid json");
        assert_eq!(v["output"]["message"]["content"][0]["text"], "ok");
        assert_eq!(v["stopReason"], "end_turn");
        assert_eq!(v["usage"]["totalTokens"], 12);
        assert!(v["metrics"]["latencyMs"].is_u64());
    }

    // An UNRECOGNIZED path still gets a valid answer rather than a broken one, because a gateway
    // whose egress path we did not anticipate must not be published as failing against the mock.
    // The safe default is the openai body, which is why dialect_for reports "other" instead: the
    // matrix runner must not read this fallback as proof the gateway posted openai.
    #[test]
    fn an_unrecognized_path_falls_back_to_a_valid_body_that_is_not_recorded_as_openai() {
        assert!(String::from_utf8_lossy(body_for("/totally/unknown")).contains("chat.completion"));
        assert_eq!(dialect_for("/totally/unknown"), "other");
    }

    // A .../models request must be answered BEFORE the chat routing, and per provider: a shared
    // catalog listing every provider's models under one base would let a gateway that routes by bare
    // model name register the same name under several providers and silently measure the wrong pairing.
    #[test]
    fn a_model_list_is_provider_specific_and_never_advertises_another_provider() {
        for (path, mine, theirs) in [
            ("/v1/models", "gpt-4o-mini", "claude"),
            ("/anthropic/v1/models", "claude-3-5-sonnet", "gpt-4o"),
            ("/v1beta/models", "gemini-1.5-pro", "gpt-4o"),
            ("/v2/models", "command-r", "claude"),
        ] {
            let body = String::from_utf8_lossy(models_for(path)).into_owned();
            assert!(
                body.contains(mine),
                "{path} must advertise its own models, got {body}"
            );
            assert!(
                !body.contains(theirs),
                "{path} must not advertise another provider's models, got {body}"
            );
            // And the chat router must hand a models path to the model list, not to a chat body.
            assert_eq!(
                body_for(path),
                models_for(path),
                "{path} must route to the model list"
            );
        }
        // The query-string form, which is how some clients ask.
        assert!(String::from_utf8_lossy(body_for("/v1/models?limit=100")).contains("gpt-4o-mini"));
    }

    // Anthropic and OpenAI list models on the same path; an Anthropic client says which it is.
    #[tokio::test]
    async fn an_anthropic_client_on_the_shared_models_path_gets_anthropics_list() {
        let addr = serve_mock(0, false).await;
        let version = "anthropic-version: 2023-06-01\r\n";
        let r = call_with(addr, "GET", "/v1/models?limit=100", version, "").await;
        assert!(
            r.contains("claude-3-5-sonnet") && !r.contains("gpt-4o"),
            "{r}"
        );
        let r = call(addr, "GET", "/v1/models?limit=100", "").await;
        assert!(r.contains("gpt-4o-mini") && !r.contains("claude"), "{r}");
    }

    // ── stream detection ────────────────────────────────────────────────────────────────────────

    // The whole streaming suite hangs off this one substring scan. A false negative answers plain
    // JSON to a request that asked for a stream, and the gateway's streaming lane then measures a
    // non-stream; a false positive opens an SSE stream to a client waiting for a JSON document,
    // which reads as a gateway timeout. Both directions publish a wrong number rather than an error.
    #[test]
    fn a_stream_request_is_detected_whatever_whitespace_surrounds_the_colon() {
        for body in [
            r#"{"model":"m","stream":true,"messages":[]}"#,
            r#"{"model":"m","stream": true,"messages":[]}"#,
            r#"{"model":"m","stream" : true,"messages":[]}"#,
            r#"{"model":"m","stream" :true}"#,
            "{\n\t\"stream\"\r\n\t:\n\t\ttrue\n}",
            // The first match of the key is not the one that carries the flag.
            r#"{"tags":["stream"],"stream":  true}"#,
        ] {
            assert!(wants_stream(body.as_bytes()), "{body}");
        }
    }

    #[test]
    fn a_non_stream_request_is_never_mistaken_for_a_stream() {
        assert!(!wants_stream(
            br#"{"model":"m","stream":false,"messages":[]}"#
        ));
        assert!(!wants_stream(br#"{"model":"m","messages":[]}"#));
        assert!(!wants_stream(
            br#"{"stream_options":{"include_usage":true}}"#
        ));
        for body in [
            r#"{"stream" : false}"#,
            r#"{"stream":"true"}"#,
            r#"{"stream":null,"store":true}"#,
            r#"{"tags":["stream"],"store":true}"#,
            // Shorter than the marker, or cut off inside it: the scan must not run past the end.
            "",
            "{}",
            r#"{"stream""#,
            r#"{"stream": "#,
        ] {
            assert!(!wants_stream(body.as_bytes()), "{body}");
        }
    }

    /// Every lane by name, so a test that must hold for all of them cannot forget one.
    fn lanes(f: &StreamFrames) -> [(&'static str, &Arc<Lane>); 8] {
        [
            ("openai", &f.openai),
            ("responses", &f.responses),
            ("anthropic", &f.anthropic),
            ("gemini", &f.gemini),
            ("cohere", &f.cohere),
            ("cohere_v1", &f.cohere_v1),
            ("bedrock", &f.bedrock),
            ("bedrock_invoke", &f.bedrock_invoke),
        ]
    }

    // Each provider's stream is asked for the way that provider's API is asked, and answered in its
    // own framing; the same endpoint without the ask still answers one JSON document.
    #[test]
    fn every_provider_dialect_streams_when_asked_its_own_way_and_only_then() {
        let f = StreamFrames::build(2, 0, 16);
        let on = br#"{"stream":true}"#;
        let off = br#"{"messages":[]}"#;
        let lane = |path: &str, query: Option<&str>, body: &[u8]| {
            stream_lane(&f, path, query, body).map(|got| {
                lanes(&f)
                    .into_iter()
                    .find(|(_, l)| Arc::ptr_eq(l, got))
                    .expect("a known lane")
                    .0
            })
        };
        for (path, want) in [
            ("/v1/chat/completions", "openai"),
            // Google's OpenAI-compatible route is OpenAI's wire under Gemini's prefix.
            ("/v1beta/openai/chat/completions", "openai"),
            ("/v1/responses", "responses"),
            ("/v1/messages", "anthropic"),
            ("/v2/chat", "cohere"),
            ("/v1/chat", "cohere_v1"),
        ] {
            assert_eq!(lane(path, None, on), Some(want), "{path}");
            assert_eq!(
                lane(path, None, off),
                None,
                "{path} was not asked to stream"
            );
        }
        for (path, query, want) in [
            (
                "/v1beta/models/m:streamGenerateContent",
                Some("alt=sse"),
                "gemini",
            ),
            (
                "/v1/projects/p/models/m:streamGenerateContent",
                Some("key=k&alt=sse"),
                "gemini",
            ),
            ("/model/m/converse-stream", None, "bedrock"),
            (
                "/model/m/invoke-with-response-stream",
                None,
                "bedrock_invoke",
            ),
        ] {
            assert_eq!(lane(path, query, off), Some(want), "{path}");
        }
        for (path, query) in [
            ("/v1beta/models/m:generateContent", Some("alt=sse")),
            ("/v1beta/models/m:streamGenerateContent", None),
            ("/model/m/converse", None),
            ("/model/m/invoke", None),
            ("/v1/models", None),
        ] {
            assert_eq!(lane(path, query, on), None, "{path}");
        }
        // The streaming routes are recorded under the dialect they belong to.
        assert_eq!(
            dialect_for("/v1/projects/p/models/m:streamGenerateContent"),
            "gemini"
        );
        assert_eq!(dialect_for("/model/m/converse-stream"), "bedrock");
        // No provider speaks these, so they are neither streamed as themselves nor recorded as a
        // dialect: a gateway forwarding one unchanged is caught by both.
        for path in ["/v1/ag-ui/m", "/v1/ui-message-stream/m"] {
            assert_eq!(dialect_for(path), "other");
            assert_eq!(body_for(path), OPENAI);
        }
    }

    /// What a client of each framing reads out of a whole stream: every event's JSON document.
    fn documents(name: &str, lane: &Lane) -> Vec<serde_json::Value> {
        use super::eventstream;
        let bytes: Vec<u8> = [&lane.head, &lane.deltas, &lane.tail]
            .into_iter()
            .flatten()
            .flat_map(|b| b.to_vec())
            .collect();
        let parse = |s: &str| {
            serde_json::from_str::<serde_json::Value>(s)
                .unwrap_or_else(|e| panic!("{name}: {e} in {s}"))
        };
        if lane.content_type == eventstream::CONTENT_TYPE {
            return eventstream::decode(&bytes)
                .into_iter()
                .map(|(kind, payload)| {
                    let mut v = parse(&String::from_utf8(payload).expect("utf8"));
                    v["event"] = kind.into();
                    v
                })
                .collect();
        }
        let text = String::from_utf8(bytes).expect("utf8");
        if name == "cohere_v1" {
            return text.lines().map(parse).collect();
        }
        assert_eq!(lane.content_type, "text/event-stream", "{name}");
        text.split("\n\n")
            .filter(|e| !e.is_empty())
            .filter_map(|e| {
                let mut lines = e.lines();
                let first = lines.next().expect("a line");
                // A named event's name must be the one its document carries.
                let (named, data) = match first.strip_prefix("event: ") {
                    Some(n) => (Some(n), lines.next().expect("a data line")),
                    None => (None, first),
                };
                let data = data.strip_prefix("data: ").expect("a data line");
                if data == "[DONE]" {
                    return None;
                }
                let v = parse(data);
                if let Some(n) = named {
                    assert_eq!(v["type"], n, "{name}");
                }
                Some(v)
            })
            .collect()
    }

    // EVERY FRAME OF EVERY LANE IS WELL-FORMED, AND THE TEXT AND TERMINATOR ARE WHERE THAT PROVIDER
    // PUTS THEM. The frames are assembled with format!, so a stray brace would fail every gateway on
    // this column in a way that reads as the gateway failing to translate.
    #[test]
    fn every_lane_is_that_providers_own_stream_from_its_first_event_to_its_last() {
        const CHUNKS: usize = 3;
        let f = StreamFrames::build(CHUNKS as u32, 0, 8);
        let want = "0xxxxxxx1xxxxxxx2xxxxxxx";
        for (name, lane) in lanes(&f) {
            let docs = documents(name, lane);
            let text = |pointer: &str| {
                docs.iter()
                    .filter_map(|d| d.pointer(pointer).and_then(|t| t.as_str()))
                    .collect::<String>()
            };
            let (first, last) = (&docs[0], docs.last().expect("an event"));
            match name {
                "openai" => {
                    assert_eq!(text("/choices/0/delta/content"), want);
                    assert_eq!(first["choices"][0]["delta"]["role"], "assistant");
                    assert_eq!(last["choices"][0]["finish_reason"], "stop");
                    assert_eq!(&lane.tail[1][..], b"data: [DONE]\n\n");
                }
                "responses" => {
                    let deltas: String = docs
                        .iter()
                        .filter(|d| d["type"] == "response.output_text.delta")
                        .filter_map(|d| d["delta"].as_str())
                        .collect();
                    assert_eq!(deltas, want);
                    assert_eq!(first["type"], "response.created");
                    assert_eq!(last["type"], "response.completed");
                    let done = &last["response"];
                    assert_eq!(done["status"], "completed");
                    assert_eq!(done["output"][0]["content"][0]["text"], want);
                    assert_eq!(done["usage"]["output_tokens"], CHUNKS);
                    for (i, d) in docs.iter().enumerate() {
                        assert_eq!(d["sequence_number"], i, "one gapless sequence");
                    }
                }
                "anthropic" => {
                    assert_eq!(text("/delta/text"), want);
                    assert_eq!(first["type"], "message_start");
                    assert_eq!(last["type"], "message_stop");
                }
                "gemini" => {
                    assert_eq!(text("/candidates/0/content/parts/0/text"), want);
                    assert_eq!(last["candidates"][0]["finishReason"], "STOP");
                    assert_eq!(last["usageMetadata"]["candidatesTokenCount"], CHUNKS);
                }
                "cohere" => {
                    assert_eq!(text("/delta/message/content/text"), want);
                    assert_eq!(first["type"], "message-start");
                    assert_eq!(last["type"], "message-end");
                    assert_eq!(last["delta"]["usage"]["tokens"]["output_tokens"], CHUNKS);
                }
                "cohere_v1" => {
                    assert_eq!(text("/text"), want);
                    assert_eq!(first["event_type"], "stream-start");
                    assert_eq!(last["is_finished"], true);
                    assert_eq!(last["response"]["text"], want);
                }
                "bedrock" => {
                    assert_eq!(text("/delta/text"), want);
                    assert_eq!(first["event"], "messageStart");
                    assert_eq!(last["event"], "metadata");
                    assert_eq!(last["usage"]["outputTokens"], CHUNKS);
                }
                "bedrock_invoke" => {
                    assert!(docs.iter().all(|d| d["event"] == "chunk"));
                    assert!(docs.iter().all(|d| d["bytes"].is_string()));
                    assert_eq!(docs.len(), 2 + CHUNKS + 3);
                }
                other => panic!("{other} has no assertions"),
            }
        }
    }

    // The writer sends the whole lane, in order, under the lane's own content type.
    #[tokio::test]
    async fn a_streamed_response_carries_every_frame_of_its_lane() {
        let f = StreamFrames::build(3, 0, 8);
        for (name, lane) in lanes(&f) {
            let r = stream_response(lane.clone(), f.chunks, f.interval, 0);
            assert_eq!(r.headers()["content-type"], lane.content_type, "{name}");
            let body = r.into_body().collect().await.expect("body").to_bytes();
            let want: Vec<u8> = [&lane.head, &lane.deltas, &lane.tail]
                .into_iter()
                .flatten()
                .flat_map(|b| b.to_vec())
                .collect();
            assert_eq!(&body[..], &want[..], "{name}");
        }
    }

    // THE PACE IS PART OF THE INSTRUMENT. Every stall and frames/sec figure is judged against the
    // cadence this writer keeps, so it must wait out the first token and every gap after it.
    #[tokio::test]
    async fn a_streamed_response_waits_out_the_ttft_and_every_interval() {
        const TTFT: Duration = Duration::from_millis(120);
        const GAP: Duration = Duration::from_millis(40);
        let f = StreamFrames::build(4, 0, 8);
        let start = tokio::time::Instant::now();
        let ttft_ms = TTFT.as_millis() as u64;
        let mut body = stream_response(f.openai.clone(), f.chunks, GAP, ttft_ms).into_body();
        let mut at = Vec::new();
        while let Some(frame) = body.frame().await {
            assert!(frame.is_ok());
            at.push(start.elapsed());
        }
        let head = f.openai.head.len();
        assert_eq!(at.len(), head + 4 + f.openai.tail.len());
        assert!(at[0] >= TTFT, "{at:?}");
        for i in 0..4 {
            assert!(at[head + i] >= TTFT + GAP * i as u32, "delta {i}: {at:?}");
        }
    }

    // ── stream frames ───────────────────────────────────────────────────────────────────────────

    // NO TWO CONSECUTIVE CONTENT FRAMES MAY BE BYTE-IDENTICAL. A gateway with a repetition or loop
    // guard aborts a stream whose chunks repeat, so a single reused delta would fail that gateway on
    // a property of our synthetic tokens rather than of its behaviour, and every frame must still be
    // the same SIZE or the per-frame timings stop being comparable between gateways.
    #[test]
    fn consecutive_stream_deltas_differ_in_content_but_not_in_size() {
        let f = StreamFrames::build(8, 0, 16);
        for (name, lane) in lanes(&f) {
            assert_eq!(lane.deltas.len(), 8, "one prebuilt frame per chunk index");
            for w in lane.deltas.windows(2) {
                assert_ne!(
                    w[0], w[1],
                    "{name}: consecutive deltas must differ or a repeat-guard trips"
                );
                // A Responses event also carries its sequence number, whose width grows with it.
                if name != "responses" {
                    assert_eq!(
                        w[0].len(),
                        w[1].len(),
                        "{name}: every delta must be the same size"
                    );
                }
            }
        }
    }

    // A caller can ask for a payload narrower than the frame index's own decimal width. Truncating
    // rather than overflowing keeps every frame the requested size; a subtraction on the untruncated
    // path would underflow instead.
    #[test]
    fn a_chunk_payload_narrower_than_the_frame_index_is_truncated_not_overflowed() {
        let f = StreamFrames::build(200, 0, 1);
        let sizes: std::collections::BTreeSet<usize> =
            f.openai.deltas.iter().map(|d| d.len()).collect();
        assert_eq!(
            sizes.len(),
            1,
            "a one byte payload must give every frame the same size, got {sizes:?}"
        );
        // AND STILL DISTINCT FROM ITS NEIGHBOUR. Truncation kept the LEADING digits, so frames 10..19
        // were all "1" at width 1 and a gateway's repeat-guard saw identical consecutive tokens.
        for (_, lane) in lanes(&f) {
            for w in lane.deltas.windows(2) {
                assert_ne!(w[0], w[1], "consecutive deltas must differ even at width 1");
            }
        }
    }

    // A zero-chunk stream must still build: `chunks.max(1)` keeps the delta vectors non-empty, and
    // the writer then sends none of them.
    #[test]
    fn a_zero_chunk_stream_still_builds_a_non_empty_delta_vector() {
        let f = StreamFrames::build(0, 0, 16);
        for (name, lane) in lanes(&f) {
            assert!(!lane.deltas.is_empty(), "{name}");
        }
    }

    // ── the recorded state document ─────────────────────────────────────────────────────────────

    // The state document is hand-assembled with format!, so a body snippet carrying a quote, a
    // backslash or a newline (every request body has quotes) would produce INVALID JSON and the
    // matrix runner would read a parse error as "the request never arrived" rather than as a bug in
    // this escaper. That inverts a proof of a working round trip into evidence of a broken one.
    #[test]
    fn a_body_snippet_full_of_json_metacharacters_still_escapes_to_valid_json() {
        let nasty = "{\"a\":\"b\\c\"}\n\r\t\u{1}";
        let escaped = json_escape(nasty);
        let doc = format!("{{\"s\":\"{escaped}\"}}");
        let parsed: serde_json::Value = match serde_json::from_str(&doc) {
            Ok(v) => v,
            Err(e) => panic!("the escaped snippet must be valid JSON: {e} in {doc}"),
        };
        assert_eq!(
            parsed["s"],
            serde_json::Value::String(nasty.to_string()),
            "escaping must round trip exactly"
        );
    }

    // Every dialect is present in the document whether or not it was hit, so a runner can tell "no
    // request arrived on this dialect" (count 0) apart from "this dialect is not a thing the mock
    // knows about" (key missing). And `body_ok` on an untouched dialect must be false, never a
    // default that reads as a passed shape check.
    #[test]
    fn the_state_document_lists_every_dialect_even_untouched_ones() {
        let rec: Recorder = Recorder::default();
        let doc = state_json(&rec, true, &Egress::default());
        let parsed: serde_json::Value = match serde_json::from_str(&doc) {
            Ok(v) => v,
            Err(e) => panic!("the state document must be valid JSON: {e} in {doc}"),
        };
        assert_eq!(parsed["recording"], serde_json::Value::Bool(true));
        for d in DIALECTS {
            assert_eq!(
                parsed["dialects"][d]["count"], 0,
                "{d} must be present with a zero count"
            );
            assert_eq!(
                parsed["dialects"][d]["body_ok"], false,
                "{d} must not claim a passed shape check"
            );
        }
    }

    // The `recording` flag is what lets a runner tell a mock that was never asked to record apart
    // from one that recorded nothing. Collapsing the two turns a misconfigured run into what looks
    // like a gateway that never forwarded a request.
    #[test]
    fn the_state_document_reports_whether_it_was_recording_at_all() {
        let rec: Recorder = Recorder::default();
        assert!(state_json(&rec, false, &Egress::default()).contains("\"recording\":false"));
        assert!(state_json(&rec, true, &Egress::default()).contains("\"recording\":true"));
    }

    // A recorded dialect must carry its count, its shape verdict and the evidence for both. The
    // snippet and path are what let an operator see WHY body_ok came out false, and without them a
    // failed leg-3 check is an assertion with nothing behind it.
    #[test]
    fn a_recorded_dialect_carries_its_count_and_the_evidence_for_its_verdict() {
        let rec: Recorder = Recorder::default();
        {
            let mut map = match rec.lock() {
                Ok(m) => m,
                Err(e) => panic!("fresh mutex must lock: {e}"),
            };
            let r = map.entry("anthropic").or_default();
            r.count = 3;
            r.body_ok = request_shape_ok("anthropic", br#"{"max_tokens":16,"messages":[]}"#);
            r.last_path = "/v1/messages".to_string();
            r.last_snippet = "{\"messages\":[]}".to_string();
        }
        let parsed: serde_json::Value =
            match serde_json::from_str(&state_json(&rec, true, &Egress::default())) {
                Ok(v) => v,
                Err(e) => panic!("the state document must be valid JSON: {e}"),
            };
        assert_eq!(parsed["dialects"]["anthropic"]["count"], 3);
        assert_eq!(parsed["dialects"]["anthropic"]["body_ok"], true);
        assert_eq!(parsed["dialects"]["anthropic"]["last_path"], "/v1/messages");
        assert_eq!(
            parsed["dialects"]["anthropic"]["last_snippet"],
            "{\"messages\":[]}"
        );
        // An untouched dialect in the same document is unaffected.
        assert_eq!(parsed["dialects"]["openai"]["count"], 0);
    }

    // ── the recording toggle ────────────────────────────────────────────────────────────────────

    // The toggle exists so the harness's LOAD WINDOWS never pay for recording. This mock's own
    // throughput is the reference every gateway's number is judged against, so a slower mock
    // understates every one of them by the same amount, which nothing downstream can see.
    #[test]
    fn the_record_control_reads_on_and_off_in_both_json_spacings() {
        assert_eq!(wants_recording(br#"{"on":true}"#), Some(true));
        assert_eq!(wants_recording(br#"{"on": true}"#), Some(true));
        assert_eq!(wants_recording(br#"{"on":false}"#), Some(false));
        assert_eq!(wants_recording(br#"{"on": false}"#), Some(false));
    }

    // A BODY THAT SAYS NEITHER IS REFUSED, never defaulted. A caller that believes it enabled the
    // recorder and did not would read the resulting empty record as a gateway failing to translate,
    // which is a false accusation produced entirely by a defaulted control message.
    #[test]
    fn a_record_control_body_that_says_neither_is_refused_rather_than_defaulted() {
        for body in [
            &b""[..],
            b"{}",
            b"true",
            b"not json",
            br#"{"recording":true}"#,
            br#"{"on":"yes"}"#,
        ] {
            assert_eq!(
                wants_recording(body),
                None,
                "{:?} must be refused",
                String::from_utf8_lossy(body)
            );
        }
        // Contradictory is also refused: there is no way to know which the caller meant.
        assert_eq!(
            wants_recording(br#"{"on":true,"off":true,"on":false}"#),
            None
        );
    }

    // The whole point of the toggle, over a real connection: recording starts off, `/__mock/record`
    // turns it on, `/__mock/state` reports it, and a request that arrives while recording is OFF is
    // not recorded at all. That last clause is what guarantees a load window costs nothing - it is
    // the difference between "the guard is implemented" and "the guard did not cost us the
    // measurements it was meant to protect".
    #[tokio::test]
    async fn a_request_that_arrives_while_recording_is_off_is_never_recorded() {
        // Starts OFF, which is what a box that never exported MOCK_RECORD looks like.
        let addr = serve_mock(0, false).await;

        // A load window's worth of traffic while recording is off leaves the recorder untouched.
        let chat = r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        for _ in 0..3 {
            let r = call(addr, "POST", "/v1/chat/completions", chat).await;
            assert!(
                r.contains("chat.completion"),
                "the mock must still answer normally: {r}"
            );
        }
        let state = call(addr, "GET", "/__mock/state", "").await;
        assert!(state.contains("\"recording\":false"), "{state}");
        assert!(
            state.contains("\"openai\":{\"count\":0"),
            "a request that arrived while recording was off must not be recorded: {state}"
        );

        // Turn it on, drive ONE request, and the record appears with its evidence.
        let on = call(addr, "POST", "/__mock/record", r#"{"on":true}"#).await;
        assert!(on.contains("\"recording\":true"), "{on}");
        let _ = call(addr, "POST", "/v1/chat/completions", chat).await;
        let state = call(addr, "GET", "/__mock/state", "").await;
        assert!(state.contains("\"recording\":true"), "{state}");
        assert!(
            state.contains("\"openai\":{\"count\":1,\"body_ok\":true"),
            "{state}"
        );
        assert!(
            state.contains("/v1/chat/completions"),
            "the evidence must travel: {state}"
        );

        // And off again: the count stops moving, so the windows that follow pay nothing.
        let off = call(addr, "POST", "/__mock/record", r#"{"on":false}"#).await;
        assert!(off.contains("\"recording\":false"), "{off}");
        let _ = call(addr, "POST", "/v1/chat/completions", chat).await;
        let state = call(addr, "GET", "/__mock/state", "").await;
        assert!(
            state.contains("\"openai\":{\"count\":1,"),
            "the count must not have moved: {state}"
        );

        // A control body that says neither is refused, and leaves the flag where it was.
        let bad = call(addr, "POST", "/__mock/record", "{}").await;
        assert!(
            bad.contains("400"),
            "an unparseable control body must be refused: {bad}"
        );
        let state = call(addr, "GET", "/__mock/state", "").await;
        assert!(
            state.contains("\"recording\":false"),
            "a refused control must not flip the flag: {state}"
        );
    }

    // A MODEL LOOKUP IS NOT A CHAT REQUEST. `GET /v1beta/models/{id}` matches the gemini route, so
    // after a correct generateContent it left {count: 2, body_ok: false} and the cell was refuted.
    #[tokio::test]
    async fn only_a_post_is_recorded_under_a_dialect() {
        let addr = serve_mock(0, true).await;
        let model = "/v1beta/models/gemini-1.5-flash";
        let generate = format!("{model}:generateContent");
        let _ = call(addr, "POST", &generate, r#"{"contents":[]}"#).await;
        let _ = call(addr, "GET", model, "").await;
        let state = call(addr, "GET", "/__mock/state", "").await;
        assert!(
            state.contains("\"gemini\":{\"count\":1,\"body_ok\":true"),
            "{state}"
        );
        assert!(state.contains("\"other\":{\"count\":1,"), "{state}");
    }

    #[test]
    fn dialect_routing_is_unambiguous() {
        assert_eq!(dialect_for("/v1/chat/completions"), "openai");
        assert_eq!(dialect_for("/v1/responses"), "openai-responses");
        assert_eq!(dialect_for("/v1/messages"), "anthropic");
        assert_eq!(dialect_for("/model/m/converse"), "bedrock");
        assert_eq!(dialect_for("/v2/chat"), "cohere");
        assert_eq!(dialect_for("/v1beta/models/m:generateContent"), "gemini");
        assert_eq!(dialect_for("/something/else"), "other");
        // A model discovery call is not a request on a dialect's endpoint: recorded under gemini it
        // bumped that count and overwrote body_ok with false (an empty GET has no request shape).
        assert_eq!(dialect_for("/v1beta/models"), "other");
        assert_eq!(dialect_for("/v1/models"), "other");
        assert_eq!(dialect_for("/v1/models?limit=100"), "other");
    }

    // The explicit-backlog bind must still give a listener that accepts (the kernel clamps the
    // backlog to somaxconn rather than refusing it).
    #[tokio::test]
    async fn the_explicit_backlog_listener_binds_and_accepts() {
        let listener = match super::bind_listener("127.0.0.1:0".parse().unwrap()) {
            Ok(l) => l,
            Err(e) => panic!("loopback bind with LISTEN_BACKLOG must succeed: {e}"),
        };
        let addr = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr);
        let (accepted, connected) = tokio::join!(listener.accept(), client);
        assert!(accepted.is_ok() && connected.is_ok());
    }

    // Unset and blank take the default; a set value is trimmed like the engine trims it. (A value
    // that does not parse exits the process, so it is not exercised in-process.)
    #[test]
    fn env_knob_defaults_when_unset_or_blank_and_trims_a_set_value() {
        assert_eq!(super::env_knob("OTB_MOCK_TEST_KNOB_UNSET", 7u64), 7);
        std::env::set_var("OTB_MOCK_TEST_KNOB_BLANK", "  ");
        assert_eq!(super::env_knob("OTB_MOCK_TEST_KNOB_BLANK", 7u64), 7);
        std::env::set_var("OTB_MOCK_TEST_KNOB_SET", " 42\n");
        assert_eq!(super::env_knob("OTB_MOCK_TEST_KNOB_SET", 7u64), 42);
    }

    // The one flag that used to default on a value it could not read: `--port 80800` listened on 8000
    // with nothing said.
    #[test]
    fn a_port_that_cannot_be_read_is_refused_rather_than_defaulted() {
        let args = |rest: &[&str]| -> Vec<String> {
            ["mock"].iter().chain(rest).map(|s| s.to_string()).collect()
        };
        assert_eq!(port_arg(&args(&[])), Ok(8000));
        assert_eq!(port_arg(&args(&["--port", "9001"])), Ok(9001));
        assert_eq!(port_arg(&args(&["-port", " 9001\n"])), Ok(9001));
        for bad in [
            &["--port", "80800"][..],
            &["--port", "x"],
            &["--port", ""],
            &["--port", "0"],
            &["--port", "--tls-port", "443"],
            &["--port"],
        ] {
            assert!(port_arg(&args(bad)).is_err(), "{bad:?}");
        }
    }

    // ONE HTTP/2 CONNECTION CARRIES AS MANY STREAMS AS A GATEWAY PUTS ON IT. At hyper's default the
    // 201st concurrent stream was refused, so a multiplexing gateway queued behind the mock. Spoken
    // as raw frames because the crate has no HTTP/2 client.
    #[tokio::test]
    async fn one_h2_connection_carries_more_streams_than_hypers_default_cap() {
        const STREAMS: u32 = 300;
        // RFC 9113 frame types, and END_STREAM | END_HEADERS.
        const HEADERS: u8 = 1;
        const RST_STREAM: u8 = 3;
        const SETTINGS: u8 = 4;
        const WHOLE_REQUEST: u8 = 0x5;
        fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
            let mut f = (payload.len() as u32).to_be_bytes()[1..].to_vec();
            f.extend([kind, flags]);
            f.extend(stream.to_be_bytes());
            f.extend(payload);
            f
        }
        // A first byte slow enough that every stream is open at once.
        let addr = serve_mock(500, false).await;
        let mut c = TcpStream::connect(addr).await.expect("connect");
        let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        out.extend(frame(SETTINGS, 0, 0, &[]));
        for n in 0..STREAMS {
            // HPACK's static table: `:method: POST`, `:scheme: http`, `:path: /`.
            let block = [0x83u8, 0x86, 0x84];
            out.extend(frame(HEADERS, WHOLE_REQUEST, 2 * n + 1, &block));
        }
        c.write_all(&out).await.expect("write the requests");
        let every_stream_is_answered = async {
            let mut answered = 0;
            while answered < STREAMS {
                let mut head = [0u8; 9];
                c.read_exact(&mut head).await.expect("a frame header");
                let len = u32::from_be_bytes([0, head[0], head[1], head[2]]);
                let mut payload = vec![0u8; len as usize];
                c.read_exact(&mut payload).await.expect("a frame payload");
                assert_ne!(head[3], RST_STREAM, "refused after {answered} answers");
                answered += u32::from(head[3] == HEADERS);
            }
        };
        tokio::time::timeout(Duration::from_secs(20), every_stream_is_answered)
            .await
            .expect("every stream must be answered");
    }

    // ── request body cap ────────────────────────────────────────────────────────────────────────

    // A gateway (or a bug in one) sending a body past MAX_BODY_BYTES must get a real 413, not have
    // this process read the whole thing into memory unbounded. Drives handle() over a real loopback
    // connection - the cap lives in how handle() wraps the incoming body, so a test against Limited
    // in isolation would not prove the wrapping actually happened.
    #[tokio::test]
    async fn a_request_body_over_the_cap_gets_413_instead_of_being_read_unbounded() {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) => panic!("loopback bind must succeed in a test sandbox: {e}"),
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(e) => panic!("bound listener must report its local addr: {e}"),
        };
        let frames = Arc::new(StreamFrames::build(1, 0, 1));
        let recorder: Arc<Recorder> = Arc::new(Recorder::default());
        let recording: Arc<RecordFlag> = Arc::new(RecordFlag::new(false));
        tokio::spawn(async move {
            let (stream, _) = match listener.accept().await {
                Ok(s) => s,
                Err(e) => panic!("test server accept must succeed: {e}"),
            };
            let io = TokioIo::new(stream);
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |r| {
                        handle(
                            r,
                            0,
                            frames.clone(),
                            recorder.clone(),
                            recording.clone(),
                            Arc::default(),
                            false,
                        )
                    }),
                )
                .await;
        });

        let mut client = match TcpStream::connect(addr).await {
            Ok(c) => c,
            Err(e) => panic!("test client connect must succeed: {e}"),
        };
        let oversized = vec![b'a'; MAX_BODY_BYTES + 1024];
        let req_head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            oversized.len()
        );
        if let Err(e) = client.write_all(req_head.as_bytes()).await {
            panic!("writing the request head must succeed: {e}");
        }
        if let Err(e) = client.write_all(&oversized).await {
            panic!("writing the oversized body must succeed: {e}");
        }

        let mut resp = Vec::new();
        if let Err(e) = client.read_to_end(&mut resp).await {
            panic!("reading the response must succeed: {e}");
        }
        let status_line = String::from_utf8_lossy(&resp[..resp.len().min(32)]).into_owned();
        assert!(
            status_line.contains("413"),
            "a body over the cap must get 413, got: {status_line}"
        );
    }

    // And a body at exactly the cap is served, so the bound `handle` applies is the documented one: a
    // lower one would answer 413 to a gateway's legitimate request and charge it with the failure.
    #[tokio::test]
    async fn a_body_at_exactly_the_cap_is_still_accepted() {
        let addr = serve_mock(0, false).await;
        let body = "a".repeat(MAX_BODY_BYTES);
        let r = call(addr, "POST", "/v1/chat/completions", &body).await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    }

    // ── accept loop connection cap ──────────────────────────────────────────────────────────────

    // An accept loop holds one permit per open connection rather than accumulating them unbounded:
    // with one permit, a second client waits until the first has gone. Driven through `serve_tls`,
    // because `main`'s own loop, the same shape, is not callable from a test.
    #[tokio::test]
    async fn an_accept_loop_serves_no_more_connections_than_it_has_permits() {
        let ca = Arc::new(super::tls::RunCa::generate().expect("a run CA"));
        let connector = tls_client(ca.ca_pem());
        let config = Arc::new(super::tls::server_config(ca).expect("server config"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(super::serve_tls(
            listener,
            tokio_rustls::TlsAcceptor::from(config),
            Arc::new(tokio::sync::Semaphore::new(1)),
            0,
            Arc::new(StreamFrames::build(1, 0, 1)),
            Arc::default(),
            Arc::default(),
            Arc::default(),
        ));
        let handshake = || async {
            let tcp = TcpStream::connect(addr).await.expect("connect");
            let name = rustls::pki_types::ServerName::try_from("mock.example").expect("name");
            connector.connect(name, tcp).await.expect("handshake")
        };
        let first = handshake().await;
        let mut second = Box::pin(handshake());
        assert!(
            tokio::time::timeout(Duration::from_millis(500), &mut second)
                .await
                .is_err(),
            "the only permit is held, so nothing may be served"
        );
        drop(first);
        tokio::time::timeout(Duration::from_secs(10), second)
            .await
            .expect("a closed connection must free its permit");
    }

    // ── SSE writer send timeout ─────────────────────────────────────────────────────────────────

    // A peer that stalls the TCP connection without closing it never drains the mpsc receiver, so
    // an unbounded tx.send().await would leak the writer task for the rest of the run. Fills the
    // one-slot channel and never drains it - the receiver is kept alive (not dropped) so this proves
    // the timeout branch, not the pre-existing closed-channel branch.
    #[tokio::test]
    async fn send_frame_gives_up_on_a_stalled_but_open_receiver_instead_of_blocking_forever() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(1);
        if let Err(e) = tx.try_send(Ok(Frame::data(Bytes::from_static(b"first")))) {
            panic!("filling the one-slot buffer must succeed: {e}");
        }
        let start = tokio::time::Instant::now();
        // Bounded well above SSE_SEND_TIMEOUT so a regression back to an unbounded .send().await
        // fails this test on the assertion below rather than hanging the whole suite.
        let sent = tokio::time::timeout(
            SSE_SEND_TIMEOUT * 20,
            send_frame(&tx, Bytes::from_static(b"second")),
        )
        .await;
        let elapsed = start.elapsed();
        assert_eq!(
            sent,
            Ok(false),
            "a send into a full channel with a stalled receiver must give up, not hang"
        );
        assert!(
            elapsed >= SSE_SEND_TIMEOUT,
            "must wait out SSE_SEND_TIMEOUT before giving up, elapsed {elapsed:?}"
        );
        drop(rx);
    }

    // ── Bedrock InvokeModel (v1.2) ──────────────────────────────────────────────────────────────

    // What one-api v0.6.10's AWS adaptor sends (relay/adaptor/aws/claude: anthropic.Request copied
    // into a body with anthropic_version "bedrock-2023-05-31", content as typed blocks, no model).
    const ONE_API_INVOKE: &[u8] = br#"{"anthropic_version":"bedrock-2023-05-31","messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}],"max_tokens":16}"#;

    #[test]
    fn invoke_model_is_routed_as_bedrock_and_answered_with_an_anthropic_message() {
        let path = "/model/anthropic.claude-3-haiku-20240307-v1%3A0/invoke";
        assert!(is_bedrock_invoke(path));
        assert_eq!(dialect_for(path), "bedrock");
        assert_eq!(body_for(path), BEDROCK_INVOKE);
        let v: serde_json::Value = serde_json::from_slice(body_for(path)).expect("valid json");
        assert_eq!(v["type"], "message");
        assert_eq!(v["content"][0]["text"], "ok");
        assert!(v["usage"]["input_tokens"].is_u64() && v["usage"]["output_tokens"].is_u64());
        // Converse on the same prefix keeps its own body.
        assert!(!is_bedrock_invoke("/model/m/converse"));
        assert_ne!(body_for(path), ANTHROPIC);
    }

    #[test]
    fn invoke_model_validation_accepts_the_bedrock_anthropic_body_and_nothing_else() {
        let path = "/model/m/invoke";
        assert!(invoke_shape_ok(ONE_API_INVOKE));
        assert!(request_shape_ok_at("bedrock", path, ONE_API_INVOKE));
        assert!(invoke_shape_ok(
            br#"{ "anthropic_version" : "bedrock-2023-05-31", "max_tokens": 8, "messages": [ {"role":"user","content":"hi"} ] }"#
        ));
        for bad in [
            // a raw OpenAI chat body forwarded to /invoke
            &br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"max_tokens":16}"#[..],
            // a Converse body sent to /invoke
            br#"{"messages":[{"role":"user","content":[{"text":"hi"}]}],"inferenceConfig":{"maxTokens":16}}"#,
            // the direct Anthropic API body (wrong version marker)
            br#"{"anthropic_version":"2023-06-01","messages":[{"role":"user","content":"hi"}],"max_tokens":16}"#,
            // no max_tokens, empty messages, untyped blocks
            br#"{"anthropic_version":"bedrock-2023-05-31","messages":[{"role":"user","content":"hi"}]}"#,
            br#"{"anthropic_version":"bedrock-2023-05-31","messages":[],"max_tokens":16}"#,
            br#"{"anthropic_version":"bedrock-2023-05-31","messages":[{"role":"user","content":[{"text":"hi"}]}],"max_tokens":16}"#,
            b"not json",
        ] {
            assert!(
                !request_shape_ok_at("bedrock", path, bad),
                "{} must be refused on /invoke",
                String::from_utf8_lossy(bad)
            );
        }
        // Converse validation on /converse is exactly what it was.
        assert!(request_shape_ok_at(
            "bedrock",
            "/model/m/converse",
            br#"{"messages":[{"role":"user","content":[{"text":"hello"}]}]}"#
        ));
    }

    // ── the TLS listener (v1.2) ─────────────────────────────────────────────────────────────────

    /// A TLS client that trusts the run CA in `ca_pem` and nothing else.
    fn tls_client(ca_pem: &str) -> tokio_rustls::TlsConnector {
        use rustls::pki_types::pem::PemObject;
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from_pem_slice(ca_pem.as_bytes()).expect("pem"))
            .expect("root");
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        tokio_rustls::TlsConnector::from(Arc::new(client))
    }

    /// One HTTPS request over `stream`, returning the raw response.
    async fn https_call<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        tls: &mut S,
        path: &str,
        body: &[u8],
    ) -> String {
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        tls.write_all(head.as_bytes()).await.expect("write head");
        tls.write_all(body).await.expect("write body");
        let mut resp = Vec::new();
        let _ = tls.read_to_end(&mut resp).await;
        String::from_utf8_lossy(&resp).into_owned()
    }

    // An arbitrary SNI gets a TLS 1.3 handshake with a certificate chaining to this run's CA, the
    // request is served by the same dialect routing, it is counted as a TLS request on its dialect,
    // and a second connection resumes rather than repeating the full handshake.
    #[tokio::test]
    async fn the_tls_listener_serves_any_sni_with_a_run_ca_certificate_and_counts_it() {
        let ca = Arc::new(super::tls::RunCa::generate().expect("a run CA"));
        let ca_pem = ca.ca_pem().to_string();
        let config = Arc::new(super::tls::server_config(ca).expect("server config"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let egress = Arc::new(Egress {
            ca_pem: Some(ca_pem.clone()),
            ..Egress::default()
        });
        tokio::spawn(super::serve_tls(
            listener,
            tokio_rustls::TlsAcceptor::from(config),
            Arc::new(tokio::sync::Semaphore::new(16)),
            0,
            Arc::new(StreamFrames::build(1, 0, 1)),
            Arc::new(Recorder::default()),
            Arc::new(RecordFlag::new(false)),
            egress.clone(),
        ));

        let connector = tls_client(&ca_pem);
        let host = "bedrock-runtime.us-east-1.amazonaws.com";

        let mut kinds = Vec::new();
        for _ in 0..2 {
            let tcp = TcpStream::connect(addr).await.expect("connect");
            let name = rustls::pki_types::ServerName::try_from(host).expect("name");
            let mut tls = connector
                .connect(name, tcp)
                .await
                .expect("handshake verifies against the run CA");
            {
                let (_, conn) = tls.get_ref();
                assert_eq!(
                    conn.protocol_version(),
                    Some(rustls::ProtocolVersion::TLSv1_3)
                );
                kinds.push(conn.handshake_kind());
            }
            let r = https_call(
                &mut tls,
                "/model/anthropic.claude-3-haiku-20240307-v1%3A0/invoke",
                ONE_API_INVOKE,
            )
            .await;
            assert!(r.starts_with("HTTP/1.1 200"), "{r}");
            assert!(
                r.contains("msg_bdrk_x"),
                "the invoke body is served over TLS: {r}"
            );
        }
        assert_eq!(kinds[0], Some(rustls::HandshakeKind::Full));
        assert_eq!(
            kinds[1],
            Some(rustls::HandshakeKind::Resumed),
            "a reconnect resumes the session"
        );

        // A name the client did not trust a certificate for is still issued one - any SNI works.
        let tcp = TcpStream::connect(addr).await.expect("connect");
        let name = rustls::pki_types::ServerName::try_from("generativelanguage.googleapis.com")
            .expect("name");
        let mut tls = connector
            .connect(name, tcp)
            .await
            .expect("second name handshakes");
        let r = https_call(
            &mut tls,
            "/v1beta/models/gemini-1.5-pro:generateContent",
            br#"{"contents":[]}"#,
        )
        .await;
        assert!(r.contains("candidates"), "{r}");

        let doc: serde_json::Value =
            serde_json::from_str(&state_json(&Recorder::default(), false, &egress))
                .expect("state json");
        assert_eq!(doc["tls_requests"]["bedrock"], 2);
        assert_eq!(doc["tls_requests"]["gemini"], 1);
        assert_eq!(doc["tls_requests"]["openai"], 0);
    }

    // The plain listener never counts as TLS, and serves the CA only when TLS is on.
    #[tokio::test]
    async fn the_plain_listener_serves_the_ca_and_never_counts_tls() {
        for ca in [
            None,
            Some("-----BEGIN CERTIFICATE-----\nx\n-----END CERTIFICATE-----\n".to_string()),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let egress = Arc::new(Egress {
                ca_pem: ca.clone(),
                ..Egress::default()
            });
            let e2 = egress.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let e3 = e2.clone();
                    tokio::spawn(async move {
                        let frames = Arc::new(StreamFrames::build(1, 0, 1));
                        let recorder: Arc<Recorder> = Arc::default();
                        let recording = Arc::new(RecordFlag::new(false));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |r| {
                                    handle(
                                        r,
                                        0,
                                        frames.clone(),
                                        recorder.clone(),
                                        recording.clone(),
                                        e3.clone(),
                                        false,
                                    )
                                }),
                            )
                            .await;
                    });
                }
            });
            let mut c = TcpStream::connect(addr).await.expect("connect");
            c.write_all(b"GET /__mock/ca HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .await
                .expect("w");
            let mut resp = Vec::new();
            let _ = c.read_to_end(&mut resp).await;
            let resp = String::from_utf8_lossy(&resp);
            match &ca {
                None => assert!(resp.starts_with("HTTP/1.1 404"), "{resp}"),
                Some(pem) => assert!(resp.contains(pem.as_str()), "{resp}"),
            }
            let mut c = TcpStream::connect(addr).await.expect("connect");
            let req = "POST /model/m/invoke HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            c.write_all(req.as_bytes()).await.expect("w");
            let _ = c.read_to_end(&mut Vec::new()).await;
            assert!(egress
                .tls_requests
                .iter()
                .all(|n| n.load(std::sync::atomic::Ordering::Relaxed) == 0));
        }
    }
}
