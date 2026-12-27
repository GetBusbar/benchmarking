// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// DID THE GATEWAY ACTUALLY TRANSLATE, OR DID IT JUST FORWARD OUR BYTES?
//
// This is not a metric. It is an ANTI-FALSE-POSITIVE GUARD, and it exists because of one property of
// the rig: the mock answers all six dialects BY PATH. A gateway that proxies the client's ingress
// path verbatim to the upstream - doing no translation whatsoever - still gets a plausible 200 back
// from the mock's canned response for that path, and `probe_cell` has no way to tell that apart from
// a real translation. The cell would then publish `served: true` for, say, anthropic->openai: a
// translation capability the gateway does not have, asserted by us, about somebody's product. A false
// negative embarrasses the board; a false POSITIVE that flatters a gateway is the error this project
// exists to not make.
//
// THE MOCK ALREADY OWNS THE DETECTION. While its recorder is on it records, per dialect, how many
// requests landed on that dialect's endpoint and whether the LAST body passed that dialect's own
// request-shape check (`request_shape_ok`), plus the path and a body snippet as evidence.
// `GET /__mock/state` returns the record and `POST /__mock/reset` clears it. So the whole of this
// module is: clear the recorder, drive exactly one request through the gateway, and read back which
// dialect the mock saw and whether the body was that dialect's shape.
//
// RECORDING IS TURNED ON FOR THIS ONE REQUEST AND OFF AGAIN AFTERWARDS, and that is a
// measurement-integrity requirement rather than tidiness. A recorded request takes a process-wide
// lock in the mock, and the mock's own throughput is the reference every gateway's number is judged
// against: a slower mock means every gateway measured against it looks slower, and a rig regression
// that shifts the reference is the worst kind, because every number stays internally consistent
// while all of them move together.
//
// The earlier version of this comment described the consequence as cells "having their real, honest
// throughput SUPPRESSED as mock-bound" within 10% of the ceiling, citing `rigbound::is_rig_bound`.
// That suppression mechanism was deleted - `rigbound.rs`'s own header records why, and the function
// named here no longer exists - so nothing is suppressed today; a slow mock now simply understates
// every gateway. The requirement below is unchanged, but the reason it protects is a different one,
// and leaving the old reason in place would have a reader looking for a threshold that is gone.
//
// So the invariant is: recording is off for every load window, on for exactly one request per cell.
// It applies to the gateway's windows AND to the mock's own reference window, which is what keeps
// both sides of the mock-bound comparison on identical mock behaviour - if the reference were taken
// against a recording mock and the gateway's number against a quiet one, the two would be different
// instruments and the verdict between them would mean nothing.
//
// THREE ANSWERS, NOT TWO. `Some(true)` is proof of translation. `Some(false)` is proof of ITS ABSENCE
// - the mock saw the request and it was not the egress dialect's shape. `None` is "not checked", and
// it is a first-class answer rather than a failure: a diagonal cell has no translation to prove, a
// mock whose recorder did not come on cannot answer at all, and a mock we could not reach tells us
// nothing about the gateway. Collapsing any of those three into `false` would convict a gateway on
// our own configuration, which is the same class of error in the opposite direction.

use crate::cell::CellId;
use crate::http::{self, Outcome};
use crate::ingress::Dialect;
use crate::run::{path_for, RunConfig};
use std::time::Duration;

/// How long the control-plane calls and the single re-verification request may take. Generous
/// relative to what they do (one loopback round trip each): this runs once per served cell and a
/// timeout here costs an unchecked cell, so the deadline is set to outlast a busy box rather than to
/// be tight.
const REVERIFY_TIMEOUT: Duration = Duration::from_secs(10);

/// The verdict, and the evidence behind it.
///
/// `verified` and `note` travel together because neither is usable alone: a bare `false` says a
/// gateway failed a check without saying what was seen instead, and a bare note is prose nothing can
/// act on. `note` is `None` only for the one case that needs no explanation - a proven translation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Reverified {
    pub verified: Option<bool>,
    pub note: Option<String>,
}

impl Reverified {
    /// Not checked, for a stated reason. Never `false`: "we did not ask" and "we asked and it failed"
    /// are different claims and only one of them is about the gateway.
    fn unchecked(note: impl Into<String>) -> Self {
        Reverified {
            verified: None,
            note: Some(note.into()),
        }
    }

    fn proven() -> Self {
        Reverified {
            verified: Some(true),
            note: None,
        }
    }

    fn refuted(note: impl Into<String>) -> Self {
        Reverified {
            verified: Some(false),
            note: Some(note.into()),
        }
    }
}

/// One dialect's row out of `/__mock/state`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DialectState {
    pub count: u64,
    pub body_ok: bool,
    pub last_path: String,
    pub last_snippet: String,
}

/// The mock's recorder, as read back off `/__mock/state`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MockState {
    /// Whether the mock's recorder is on. Served in both states
    /// precisely so a caller can tell "recording off" from "no requests arrived" - two documents that
    /// would otherwise be byte-identical and mean opposite things.
    pub recording: bool,
    pub dialects: std::collections::BTreeMap<String, DialectState>,
}

/// Parse `/__mock/state`'s document.
///
/// A free function over bytes so the whole verdict below it can be tested against real documents (and
/// against malformed ones) with no mock, no socket and no gateway - the same reason
/// `run::sustained_gate_passes` is a free function rather than logic inside a probe.
pub fn parse_state(body: &[u8]) -> Result<MockState, String> {
    let v: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| format!("the mock's state document did not parse: {e}"))?;
    // A MISSING `recording` KEY IS NOT `false`. False is the mock telling us it was not recording;
    // missing means this is not the document we think it is, and reading it as "not recording" would
    // publish a parse failure of ours as a configuration fact about the run.
    let recording = v
        .get("recording")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| "the mock's state document carries no `recording` flag".to_string())?;
    let mut dialects = std::collections::BTreeMap::new();
    if let Some(map) = v.get("dialects").and_then(serde_json::Value::as_object) {
        for (name, row) in map {
            // THE SAME RULE AS `recording`, per row. `count` and `body_ok` are what the verdict
            // rests on, and a missing or mistyped one used to read as 0 / false - so a renamed field
            // or a mock of another build turned a correctly translating gateway into a published
            // refutation ("body is not the request shape"), an accusation drawn from our own parse.
            let count = row
                .get("count")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| {
                    format!("the mock's state row for {name:?} carries no numeric `count`")
                })?;
            let body_ok = row
                .get("body_ok")
                .and_then(serde_json::Value::as_bool)
                .ok_or_else(|| {
                    format!("the mock's state row for {name:?} carries no boolean `body_ok`")
                })?;
            dialects.insert(
                name.clone(),
                DialectState {
                    count,
                    body_ok,
                    last_path: row
                        .get("last_path")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    last_snippet: row
                        .get("last_snippet")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                },
            );
        }
    }
    Ok(MockState {
        recording,
        dialects,
    })
}

/// The gateway refreshing its model list by itself (`GET /v1/models`), which the mock files under
/// `other`. It happens beside the cell's request and says nothing about where that request went.
/// ONE request only: `last_path` describes the last, so in a longer row the cell's own may be hidden.
fn is_model_discovery(name: &str, row: &DialectState) -> bool {
    name == "other" && row.count == 1 && row.last_path.contains("/models")
}

/// THE VERDICT ITSELF, over an already-read recorder state. Pure.
///
/// Separate from the driving below so it can be tested without a rig:
/// every branch here is a claim the board publishes about somebody's product, and none of them can be
/// reached on demand from a fixture where one loopback server plays both the gateway and the mock.
///
/// `ingress` is needed even though only `egress` is being proven, because WHICH WRONG DIALECT the
/// request landed on is the difference between two findings: the ingress dialect's own endpoint means
/// the gateway forwarded our bytes verbatim, which is precisely the passthrough this guard exists to
/// catch, and any other endpoint means it translated to something that is not what this cell claims.
pub fn verdict(state: &MockState, ingress: Dialect, egress: Dialect) -> Reverified {
    if !state.recording {
        return Reverified::unchecked(
            "the mock reports it was not recording for this request, so it recorded nothing and cannot \
             say which dialect the gateway spoke upstream",
        );
    }
    let row = state
        .dialects
        .get(egress.as_str())
        .cloned()
        .unwrap_or_default();
    if row.count > 0 {
        return if row.body_ok {
            Reverified::proven()
        } else {
            Reverified::refuted(format!(
                "a request reached the mock's {} endpoint at {:?}, but its body is not the {} request shape: {:?}",
                egress.as_str(),
                row.last_path,
                egress.as_str(),
                row.last_snippet
            ))
        };
    }

    // Nothing arrived on the egress endpoint. WHERE IT DID ARRIVE is the finding.
    let elsewhere: Vec<(&String, &DialectState)> = state
        .dialects
        .iter()
        .filter(|(n, d)| d.count > 0 && !is_model_discovery(n, d))
        .collect();
    if elsewhere.is_empty() {
        // The mock saw nothing at all. This says nothing about the gateway: the request may have been
        // answered from a cache, refused before the upstream call, or never have left. Publishing
        // `false` here would convict on an absence of evidence.
        return Reverified::unchecked(format!(
            "no request reached the mock on any dialect while re-verifying {}>{}, so what the gateway \
             emitted upstream was never observed",
            ingress.as_str(),
            egress.as_str()
        ));
    }
    let names: Vec<String> = elsewhere
        .iter()
        .map(|(n, d)| format!("{n} (count {}, last path {:?})", d.count, d.last_path))
        .collect();
    let forwarded_verbatim = elsewhere
        .iter()
        .any(|(n, _)| n.as_str() == ingress.as_str());
    Reverified::refuted(if forwarded_verbatim {
        format!(
            "the request arrived on the mock's {} endpoint - the client's own ingress dialect - and \
             nothing arrived on {}, so the gateway forwarded the ingress request rather than \
             translating it: {}",
            ingress.as_str(),
            egress.as_str(),
            names.join(", ")
        )
    } else {
        format!(
            "nothing arrived on the mock's {} endpoint; the request landed on {}, so this cell's \
             egress dialect was not what the gateway emitted",
            egress.as_str(),
            names.join(", ")
        )
    })
}

/// Drive the re-verification for one served cell: clear the recorder, send exactly ONE request
/// through the gateway, read the recorder back.
///
/// ONE request, not the load window's thousands. The recorder keeps only the LAST body per dialect,
/// so a window would make `body_ok` a statement about whichever request happened to land last, and a
/// single request is all the proof this needs anyway: translation is a property of the code path, not
/// of how many times it ran.
///
/// Run BEFORE the metrics on a cell rather than after, because the metrics drive millions of requests
/// through the same recorder and the reset would then be racing an eight-minute memory window.
pub fn reverify_cell(cfg: &RunConfig, id: &CellId, ingress: Dialect) -> Reverified {
    let Ok(egress) = id.egress.parse::<Dialect>() else {
        return Reverified::unchecked(format!(
            "the egress dialect {:?} is not one this build knows, so there is no request shape to prove",
            id.egress
        ));
    };
    // A DIAGONAL CELL HAS NOTHING TO PROVE. Ingress and egress are the same dialect, so "the gateway
    // forwarded our bytes" and "the gateway translated openai to openai" are the same wire, and no
    // observation of the mock can separate them. `false` here would mark every passthrough cell in the
    // grid as a failed translation it was never asked to perform.
    if ingress == egress {
        return Reverified::unchecked(format!(
            "{}>{} is a same-dialect cell: there is no translation to prove, so a request-shape check \
             upstream cannot distinguish a translating gateway from a forwarding one",
            ingress.as_str(),
            egress.as_str()
        ));
    }

    if let Some(why) = control_failed(http::post_json(
        cfg.mock_addr,
        "/__mock/reset",
        b"",
        &[],
        REVERIFY_TIMEOUT,
    )) {
        return Reverified::unchecked(format!("the mock's recorder could not be cleared, so anything it holds may predate this cell: {why}"));
    }
    // FAIL CLOSED. A toggle that could not be set means the recorder's state is unknown, and the only
    // two ways to be wrong here are both unacceptable: assuming it is ON yields a refutation drawn
    // from an empty record, and assuming it is OFF leaves recording enabled for every load window
    // that follows. Reporting unchecked, with the reason, is the answer that asserts neither.
    //
    // ONE ENABLE, ONE DISABLE, AND NOTHING RETURNS BETWEEN THEM. The failure is a VALUE from here on,
    // never a `return`: every way this can go wrong used to leave the function on its own line, and a
    // gateway that merely timed out on this single request therefore left the recorder ON for its own
    // load windows and for every cell after it - a slower mock under the rest of the grid, with
    // nothing in the artifact saying so. `drive_and_read` hands its failures back instead, so the
    // disable below is the only way out.
    let outcome = match set_recording(cfg, true) {
        Some(why) => Err(Reverified::unchecked(format!(
            "the mock's recorder could not be enabled for this cell, so what the gateway emitted upstream was never observed: {why}"
        ))),
        // The enable answered badly, and a toggle that answered badly may still have TAKEN, so this
        // arm falls through to the same disable the success path does rather than returning here.
        None => drive_and_read(cfg, id, ingress),
    };

    // OFF AGAIN BEFORE ANYTHING ELSE RUNS, including before this function's own return path decides
    // anything: every load window on this cell happens after this point, and the guarantee they rely
    // on is that the mock is quiet by the time they start. Unconditional, and the only exit from this
    // function is past it.
    let disabled = set_recording(cfg, false);
    // A recorder that could not be turned back off has left every window that follows measuring a
    // slower mock, which is a claim about the RIG's state and belongs beside this cell's verdict even
    // though the verdict itself is sound. So it is written INTO the verdict's note - the one place
    // the artifact carries for this cell - as well as to stderr; `verified` itself is unchanged.
    let result = match outcome {
        Ok(state) => verdict(&state, ingress, egress),
        Err(unchecked) => unchecked,
    };
    note_disable_failure(result, disabled, ingress, egress)
}

/// Append a failed recorder disable to the verdict's note, leaving `verified` untouched: the
/// verdict is about the gateway and stays sound; the note is about the rig state the windows that
/// follow were taken in.
fn note_disable_failure(
    mut result: Reverified,
    disabled: Option<String>,
    ingress: Dialect,
    egress: Dialect,
) -> Reverified {
    if let Some(why) = disabled {
        let rig = format!(
            "the mock's recorder could not be disabled after {}>{}, so the windows that follow are \
             taken against a recording mock: {why}",
            ingress.as_str(),
            egress.as_str()
        );
        eprintln!("reverify: {rig}");
        result.note = Some(match result.note.take() {
            Some(note) => format!("{note}; {rig}"),
            None => rig,
        });
    }
    result
}

/// Drive the one re-verification request and read the recorder back.
///
/// SEPARATED SO THE DISABLE CANNOT BE SKIPPED, which is the same reason `parse_state` and `verdict`
/// above are free functions: what is left in the caller is sequencing, and sequencing with one exit
/// cannot forget a step. Its caller has turned the mock's recorder ON and owes the run a matching
/// turn-off, so every failure in here is an `Err(Reverified)` the caller carries PAST that turn-off
/// rather than a `return` that jumps over it. A new failure mode added here inherits that for free.
fn drive_and_read(cfg: &RunConfig, id: &CellId, ingress: Dialect) -> Result<MockState, Reverified> {
    // THE SAME REQUEST THE PROBE SENT: same path, same headers, and - the part that was wrong - the
    // same MODEL.
    //
    // This sent `cfg.model`, the gateway's base model name, while the path and headers were built for
    // `id.egress`. On every gateway whose upstreams are selected BY MODEL NAME - which is most of
    // them, and is exactly how this harness configures them - the base name routes to the openai
    // upstream no matter which egress the cell is about. So the gateway did the right thing, the mock
    // recorded /v1/chat/completions, and this concluded "the gateway forwarded the ingress request
    // rather than translating it".
    //
    // It said that about 18 cells across 6 gateways in the 2026-07-28 field run, including
    // litellm-python, whose entire product is protocol translation. The verdict is an accusation
    // published about someone else's software, and it was being made from a request that asked for
    // the wrong upstream. `model_for` is what every probe and load window in `run.rs` uses; using
    // anything else here means re-verifying a wire the cell never measured.
    let path = path_for(cfg, ingress, &id.egress);
    let body = ingress.body(&crate::run::model_for(cfg, &id.egress));
    let headers = crate::run::headers_for(cfg, ingress, &id.egress);
    let driven = http::post_json(
        cfg.gateway_addr,
        &path,
        body.as_bytes(),
        &headers,
        REVERIFY_TIMEOUT,
    );
    // A non-2xx from the GATEWAY is its answer, not a rig fault, and it is never a refutation:
    // there was no successful translation to observe upstream, so the cell is unchecked. The note
    // says which it was, because "produced no answer" is only true of a connection failure or a
    // timeout.
    if let Outcome::Response(r) = &driven {
        if !(200..300).contains(&r.status) {
            return Err(Reverified::unchecked(format!(
                "the gateway answered the re-verification request with HTTP {}, so there was no \
                 successful translation to observe upstream",
                r.status
            )));
        }
    }
    if let Some(why) = control_failed(driven) {
        return Err(Reverified::unchecked(format!(
            "the re-verification request to the gateway produced no answer, so nothing was driven upstream to observe: {why}"
        )));
    }

    match http::get(cfg.mock_addr, "/__mock/state", &[], REVERIFY_TIMEOUT) {
        Outcome::Response(r) => parse_state(r.body()).map_err(|e| {
            Reverified::unchecked(format!("the mock's recorder could not be read: {e}"))
        }),
        other => Err(Reverified::unchecked(format!(
            "the mock's recorder could not be read: {}",
            control_failed(other).unwrap_or_else(|| "no response".to_string())
        ))),
    }
}

/// Turn the mock's recorder on or off, returning why it could not be done.
///
/// Its own function because BOTH directions have to be checked and neither may be assumed: the
/// enable is what the verdict rests on, and the disable is what every load window after this cell
/// rests on.
fn set_recording(cfg: &RunConfig, on: bool) -> Option<String> {
    let body = format!("{{\"on\":{on}}}");
    control_failed(http::post_json(
        cfg.mock_addr,
        "/__mock/record",
        body.as_bytes(),
        &[],
        REVERIFY_TIMEOUT,
    ))
}

/// Leave the mock's recorder OFF before a run's measurements begin.
///
/// The field boots the mock quiet, so this is normally a no-op that costs one request. It is kept
/// because the mock also honours MOCK_RECORD=1 as a starting state for local debugging, and because
/// a mock left recording by a previous run's crash would otherwise taint this one: the
/// box-qualification window runs before the first cell is ever re-verified, so the run's very first
/// load window - the one whose rate becomes the baseline every later run on this box is judged
/// against - would be taken against a recording mock while every window after it is not.
///
/// Best effort by design: a mock that will not answer this is a rig fault the suite reports through
/// its own per-cell verdicts, not a reason to refuse a run that may still produce honest numbers.
pub fn quiesce_recorder(cfg: &RunConfig) -> Option<String> {
    set_recording(cfg, false)
}

/// Why a control-plane call is unusable, or `None` if it answered. A non-2xx from the MOCK's own
/// control plane is a rig fault, never a gateway one, so it reads the same way a connection failure
/// does here rather than becoming evidence about the cell.
fn control_failed(outcome: Outcome) -> Option<String> {
    match outcome {
        Outcome::Response(r) if (200..300).contains(&r.status) => None,
        Outcome::Response(r) => Some(format!("HTTP {}", r.status)),
        Outcome::ConnectionFailed(e) => Some(format!("no connection: {e}")),
        Outcome::RigExhausted(e) => Some(format!(
            "this host could not open a connection (ephemeral ports or descriptors exhausted): {e}"
        )),
        Outcome::TimedOut => Some("timed out".to_string()),
        // Nothing came back at all: the peer closed the connection, so there was nothing to parse.
        Outcome::Malformed { seen, message } if seen.is_empty() => Some(format!(
            "the connection closed without answering: {message}"
        )),
        Outcome::Malformed { message, .. } => Some(format!("unparseable response: {message}")),
        // OUR OWN REFUSAL, and it lands here rather than anywhere near the cell's verdict for exactly
        // the reason this function exists: everything it returns is a RIG fault that makes the
        // re-verification unusable, never evidence about a gateway. The re-verify lane composes the
        // same manifest headers the load lane does, and until `http::unsendable_request` was applied
        // to `send` it was the lane that still interpolated them raw.
        Outcome::RigRefused(why) => Some(format!(
            "the rig refused to send this control-plane request: {why}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(recording: bool, rows: &[(&str, u64, bool)]) -> MockState {
        let mut dialects = std::collections::BTreeMap::new();
        for (name, count, body_ok) in rows {
            dialects.insert(
                (*name).to_string(),
                DialectState {
                    count: *count,
                    body_ok: *body_ok,
                    last_path: format!("/{name}"),
                    last_snippet: format!("{{\"seen\":\"{name}\"}}"),
                },
            );
        }
        MockState {
            recording,
            dialects,
        }
    }

    // ── the document ────────────────────────────────────────────────────────────────────────────

    // The exact shape mock/src/main.rs's `state_json` writes, pinned here rather than approximated:
    // this is a cross-binary contract, and the mock's own tests cannot see this side of it.
    #[test]
    fn the_mocks_own_state_document_parses_into_the_shape_the_verdict_reads() {
        let doc = br#"{"recording":true,"dialects":{"openai":{"count":2,"body_ok":true,"last_path":"/v1/chat/completions","last_snippet":"{\"messages\":[]}"},"anthropic":{"count":0,"body_ok":false,"last_path":"","last_snippet":""}}}"#;
        let s = parse_state(doc).expect("the mock's own document must parse");
        assert!(s.recording);
        let openai = s.dialects.get("openai").expect("the openai row");
        assert_eq!(openai.count, 2);
        assert!(openai.body_ok);
        assert_eq!(openai.last_path, "/v1/chat/completions");
        assert_eq!(openai.last_snippet, "{\"messages\":[]}");
        assert_eq!(s.dialects.get("anthropic").map(|d| d.count), Some(0));
    }

    // A document with no `recording` key is not a mock state document. Reading it as "not recording"
    // would turn a parse failure of ours into a claim about how the run was configured.
    #[test]
    fn a_document_without_the_recording_flag_is_an_error_not_a_silent_false() {
        assert!(parse_state(br#"{"dialects":{}}"#).is_err());
        assert!(parse_state(b"not json at all").is_err());
    }

    // ── the verdict ─────────────────────────────────────────────────────────────────────────────

    #[test]
    fn a_request_in_the_egress_dialects_own_shape_proves_the_translation() {
        let v = verdict(
            &state(true, &[("anthropic", 1, true)]),
            Dialect::Openai,
            Dialect::Anthropic,
        );
        assert_eq!(v.verified, Some(true));
        assert_eq!(v.note, None, "a proven translation needs no explanation");
    }

    // THE DEFECT THIS WHOLE MODULE EXISTS FOR: the gateway forwarded the client's own ingress request
    // verbatim, the mock answered its canned body by path, and the probe saw a 200. Without this the
    // cell publishes a translation the gateway never performed.
    #[test]
    fn a_request_forwarded_verbatim_to_the_ingress_endpoint_is_refuted_with_what_was_seen() {
        let v = verdict(
            &state(true, &[("openai", 1, true)]),
            Dialect::Openai,
            Dialect::Anthropic,
        );
        assert_eq!(v.verified, Some(false));
        let note = v.note.unwrap_or_default();
        assert!(
            note.contains("openai"),
            "the note must name the endpoint that was actually hit: {note}"
        );
        assert!(
            note.contains("forwarded"),
            "the finding is a forward, not a mistranslation: {note}"
        );
        assert!(
            note.contains("/openai"),
            "the last path is the evidence and must travel: {note}"
        );
    }

    // Arrived on the right endpoint, wrong shape: the mock's own `request_shape_ok` said no. Still a
    // refutation, but a different one, and the note must not claim a verbatim forward.
    #[test]
    fn a_request_on_the_right_endpoint_in_the_wrong_shape_is_refuted_with_the_body_it_sent() {
        let v = verdict(
            &state(true, &[("anthropic", 1, false)]),
            Dialect::Openai,
            Dialect::Anthropic,
        );
        assert_eq!(v.verified, Some(false));
        let note = v.note.unwrap_or_default();
        assert!(note.contains("not the anthropic request shape"), "{note}");
        assert!(
            note.contains("seen"),
            "the body snippet is the evidence and must travel: {note}"
        );
    }

    // Landed on a third dialect entirely: not a verbatim forward, but still not this cell's egress.
    #[test]
    fn a_request_that_lands_on_some_other_dialect_is_refuted_without_calling_it_a_forward() {
        let v = verdict(
            &state(true, &[("gemini", 3, true)]),
            Dialect::Openai,
            Dialect::Anthropic,
        );
        assert_eq!(v.verified, Some(false));
        let note = v.note.unwrap_or_default();
        assert!(note.contains("gemini"), "{note}");
        assert!(
            !note.contains("forwarded"),
            "nothing was forwarded verbatim here: {note}"
        );
    }

    // ── the three ways this is UNCHECKED, none of which may read as a failed gateway ─────────────

    #[test]
    fn a_mock_that_was_never_recording_is_unchecked_never_false() {
        let v = verdict(&state(false, &[]), Dialect::Openai, Dialect::Anthropic);
        assert_eq!(
            v.verified, None,
            "a mock that was not recording says nothing about the gateway"
        );
        // The note must say the RECORDER was off, not that the gateway did anything wrong. The field
        // boots the mock quiet on purpose and the engine toggles recording around this one request,
        // so reaching here means the toggle did not take - a rig fault, and the note has to read as
        // one or a reader will take it for a gateway defect.
        let note = v.note.unwrap_or_default();
        assert!(
            note.contains("recording"),
            "the note must name the recorder as the reason: {note}"
        );
    }

    // A gateway refreshing its model list while the cell's own request never went upstream (a cached
    // answer, say) shows one row under `other`. That is not where the request landed.
    #[test]
    fn a_background_model_listing_is_not_where_the_request_landed() {
        let mut s = state(true, &[("other", 1, false)]);
        s.dialects
            .get_mut("other")
            .expect("the row above")
            .last_path = "/v1/models".into();
        let v = verdict(&s, Dialect::Openai, Dialect::Anthropic);
        assert_eq!(v.verified, None, "{:?}", v.note);
        assert!(v.note.unwrap_or_default().contains("never observed"));

        let mut two = s.clone();
        two.dialects.get_mut("other").expect("the row above").count = 2;
        assert_eq!(
            verdict(&two, Dialect::Openai, Dialect::Anthropic).verified,
            Some(false),
            "the listing was only the last of two, and the other one went somewhere"
        );

        let elsewhere = state(true, &[("other", 1, false)]);
        assert_eq!(
            verdict(&elsewhere, Dialect::Openai, Dialect::Anthropic).verified,
            Some(false),
            "any other path under `other` is still where the request went"
        );
    }

    // NOTHING ARRIVED is an absence of evidence, not evidence of absence. Publishing `false` here
    // would convict a gateway because our own observation failed.
    #[test]
    fn a_recorder_that_saw_nothing_at_all_is_unchecked_never_false() {
        let v = verdict(
            &state(true, &[("openai", 0, false)]),
            Dialect::Openai,
            Dialect::Anthropic,
        );
        assert_eq!(v.verified, None);
        assert!(v.note.unwrap_or_default().contains("never observed"));
    }

    // The mock records `body_ok: false` for every dialect it has not seen, so a recorder that saw
    // nothing must not be read off that flag: `count` is what says whether there is a verdict to
    // read at all. This is the exact confusion that would turn an unconfigured run into a field of
    // gateways that all "failed to translate".
    #[test]
    fn an_untouched_dialects_default_body_ok_false_is_never_read_as_a_refutation() {
        let mut s = state(true, &[]);
        for d in [
            "openai",
            "openai-responses",
            "anthropic",
            "gemini",
            "cohere",
            "bedrock",
            "other",
        ] {
            s.dialects.insert(d.to_string(), DialectState::default());
        }
        assert_eq!(
            verdict(&s, Dialect::Openai, Dialect::Anthropic).verified,
            None
        );
    }

    // ── the diagonal ────────────────────────────────────────────────────────────────────────────

    // A same-dialect cell has no translation to prove: forwarding and translating produce the SAME
    // bytes upstream, so no observation of the mock can separate them. `None` with a reason is the
    // honest answer; `false` would mark every passthrough cell in the grid as a failure.
    #[test]
    fn a_same_dialect_cell_is_unchecked_because_there_is_nothing_to_prove() {
        let cfg = crate::run::test_fixture(
            "127.0.0.1:1"
                .parse()
                .expect("a literal loopback address parses"),
            "127.0.0.1:2"
                .parse()
                .expect("a literal loopback address parses"),
        );
        let v = reverify_cell(&cfg, &CellId::new("openai", "openai"), Dialect::Openai);
        assert_eq!(v.verified, None);
        let note = v.note.unwrap_or_default();
        assert!(note.contains("same-dialect"), "{note}");
        // And it never touched the network: the mock address above is a dead port, so a check that
        // tried to reach it would have come back with a connection failure in the note instead.
        assert!(!note.contains("connection"), "{note}");
    }

    // A minimal stand-in for the mock's control plane: tracks whether `/__mock/record` last turned
    // recording on or off, and answers `/__mock/reset` and `/__mock/state` well enough for
    // `reverify_cell` to drive its whole sequence against it. No `Content-Length` framing subtlety
    // beyond what `reverify_cell` itself sends, since this is standing in for the mock, not testing
    // this client's HTTP parsing (that is `http.rs`'s own job).
    fn fake_mock(recording: std::sync::Arc<std::sync::atomic::AtomicBool>) -> std::net::SocketAddr {
        fake_mock_having_seen(recording, "{}")
    }

    /// `fake_mock`, reporting `dialects` as the JSON object of rows its recorder holds.
    fn fake_mock_having_seen(
        recording: std::sync::Arc<std::sync::atomic::AtomicBool>,
        dialects: &'static str,
    ) -> std::net::SocketAddr {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port to pick one");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let recording = std::sync::Arc::clone(&recording);
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    // Read until the head/body this test ever sends has fully arrived: reset and
                    // record bodies are a handful of bytes, so one read is enough in practice, but
                    // loop for robustness against a split read.
                    loop {
                        match c.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let text = String::from_utf8_lossy(&buf);
                    let first_line = text.lines().next().unwrap_or("");
                    let body = text.rsplit("\r\n\r\n").next().unwrap_or("");
                    let json = if first_line.contains("/__mock/record") {
                        recording.store(
                            body.contains("\"on\":true"),
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        "{}".to_string()
                    } else if first_line.contains("/__mock/reset") {
                        "{}".to_string()
                    } else if first_line.contains("/__mock/state") {
                        format!(
                            "{{\"recording\":{},\"dialects\":{dialects}}}",
                            recording.load(std::sync::atomic::Ordering::SeqCst)
                        )
                    } else {
                        "{}".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                        json.len(),
                        json
                    );
                    let _ = c.write_all(resp.as_bytes());
                });
            }
        });
        addr
    }

    // THE DEFECT THIS PINS: if the single re-verification request to the GATEWAY fails (here,
    // nothing is listening on the gateway address at all, the cheapest way to force
    // `control_failed` to fire on the send at reverify.rs:302-308), `reverify_cell` returns early at
    // line 309-313 without ever reaching the `set_recording(cfg, false)` call at line 319. The
    // recorder the mock was told to turn ON at line 278 is left ON, so every load window the suite
    // runs on this cell (and any cell after it, until some later re-verify happens to succeed) is
    // measured against a recording - and therefore slower - mock.
    #[test]
    fn a_failed_gateway_request_must_not_leave_the_mocks_recorder_on() {
        let recording = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mock_addr = fake_mock(std::sync::Arc::clone(&recording));
        // Nothing listens here: the gateway leg of the re-verification request fails to connect,
        // which is `control_failed`'s cheapest, fastest-to-trigger branch.
        let dead_gateway: std::net::SocketAddr = "127.0.0.1:1".parse().expect("literal");
        let cfg = crate::run::test_fixture(dead_gateway, mock_addr);

        let v = reverify_cell(&cfg, &CellId::new("openai", "anthropic"), Dialect::Openai);

        assert_eq!(
            v.verified, None,
            "an unreachable gateway must not be published as a failed translation"
        );
        assert!(
            !recording.load(std::sync::atomic::Ordering::SeqCst),
            "the mock's recorder must be turned back OFF once the re-verification request to the \
             gateway fails, so every load window that follows measures against a quiet mock; it is \
             still ON"
        );
    }

    // A gateway that ANSWERS, but with an error, is unchecked - never a refutation, which is what
    // the run's retry gate withholds on - and the note names the status instead of claiming the
    // gateway produced no answer. The recorder is still turned back off.
    #[test]
    fn a_non_2xx_reverify_answer_is_unchecked_with_its_status_never_refuted() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let gateway = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let mut chunk = [0u8; 4096];
                let _ = c.read(&mut chunk);
                let _ = c.write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
                );
            }
        });
        let recording = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mock_addr = fake_mock(std::sync::Arc::clone(&recording));
        let cfg = crate::run::test_fixture(gateway, mock_addr);

        let v = reverify_cell(&cfg, &CellId::new("openai", "anthropic"), Dialect::Openai);

        assert_eq!(v.verified, None, "a gateway error is not a refutation");
        let note = v.note.unwrap_or_default();
        assert!(note.contains("HTTP 502"), "{note}");
        assert!(!note.contains("no answer"), "{note}");
        assert!(!recording.load(std::sync::atomic::Ordering::SeqCst));
    }

    // A state row missing (or mistyping) `count` or `body_ok` is a parse failure - unchecked - and
    // never a 0 / false the verdict would read as "the body was not the request shape".
    #[test]
    fn a_state_row_without_count_or_body_ok_is_an_error_not_a_default() {
        assert!(
            parse_state(br#"{"recording":true,"dialects":{"anthropic":{"body_ok":true}}}"#)
                .is_err()
        );
        assert!(
            parse_state(br#"{"recording":true,"dialects":{"anthropic":{"count":1}}}"#).is_err()
        );
        assert!(parse_state(
            br#"{"recording":true,"dialects":{"anthropic":{"count":"1","body_ok":true}}}"#
        )
        .is_err());
    }

    // A recorder that could not be turned back off is written into the verdict's evidence, beside
    // whatever the verdict already said, and does not change the verdict itself.
    #[test]
    fn a_failed_recorder_disable_is_noted_in_the_verdict_without_changing_it() {
        let proven = Reverified {
            verified: Some(true),
            note: None,
        };
        let v = note_disable_failure(
            proven,
            Some("timed out".into()),
            Dialect::Openai,
            Dialect::Anthropic,
        );
        assert_eq!(v.verified, Some(true));
        let note = v.note.unwrap_or_default();
        assert!(
            note.contains("could not be disabled") && note.contains("timed out"),
            "{note}"
        );

        let refuted = Reverified {
            verified: Some(false),
            note: Some("forwarded verbatim".into()),
        };
        let v = note_disable_failure(
            refuted,
            Some("HTTP 500".into()),
            Dialect::Openai,
            Dialect::Anthropic,
        );
        assert_eq!(v.verified, Some(false));
        let note = v.note.unwrap_or_default();
        assert!(note.starts_with("forwarded verbatim; "), "{note}");

        let quiet = note_disable_failure(
            Reverified::unchecked("x"),
            None,
            Dialect::Openai,
            Dialect::Anthropic,
        );
        assert_eq!(quiet.note.as_deref(), Some("x"));
    }

    /// A fake GATEWAY that records the request body it was handed, and answers 200.
    ///
    /// The mock-side fake above cannot see this: the re-verification request goes to the GATEWAY
    /// address, and what this module has to get right is which model name it puts on that wire. So the
    /// only way to test it is to be the gateway.
    fn fake_gateway(seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> std::net::SocketAddr {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port to pick one");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let seen = std::sync::Arc::clone(&seen);
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        match c.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let body = text.rsplit("\r\n\r\n").next().unwrap_or("").to_string();
                    seen.lock().expect("seen lock").push(body);
                    let _ = c.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
                    );
                });
            }
        });
        addr
    }

    // THE MODEL NAME THAT ACTUALLY GOES ON THE WIRE, not the one a helper would have returned.
    //
    // Naming the base model routes a model-routed gateway to its
    // OPENAI upstream, so the mock records openai, the egress under test is never exercised, and the
    // cell publishes "the gateway forwarded rather than translated" about a translation that was never
    // requested. It did that to 18 cells across 6 gateways in the 2026-07-28 field run.
    //
    // So this one is the gateway, and reads the body off the socket.
    #[test]
    fn the_body_sent_to_the_gateway_names_the_cells_own_egress_model() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let gateway = fake_gateway(std::sync::Arc::clone(&seen));
        let recording = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mock_addr = fake_mock(std::sync::Arc::clone(&recording));
        let mut cfg = crate::run::test_fixture(gateway, mock_addr);
        cfg.model = "gpt-4o-mini".into();
        cfg.egress_models = [("anthropic".to_string(), "gpt-4o-mini-anthropic".to_string())]
            .into_iter()
            .collect();

        let _ = reverify_cell(&cfg, &CellId::new("openai", "anthropic"), Dialect::Openai);

        let bodies = seen.lock().expect("seen lock").clone();
        assert!(
            !bodies.is_empty(),
            "the re-verification request never reached the gateway, so this test proves nothing"
        );
        let sent = bodies.join("\n");
        assert!(
            sent.contains("gpt-4o-mini-anthropic"),
            "the body on the wire must name the CELL'S egress model - the anthropic upstream is what \
             this cell claims to translate to, and re-verifying any other route says nothing about \
             it. Sent: {sent}"
        );
        // And specifically NOT the base name on its own, which is the openai upstream's model and the
        // shape of the original defect.
        assert!(
            !sent.contains("\"model\":\"gpt-4o-mini\""),
            "the base model name routes a model-routed gateway to its OPENAI upstream, so the cell \
             would re-verify a route it never measured. Sent: {sent}"
        );
    }

    // THE VERDICT IS WIRED TO THE RIGHT ROWS. Driven through the whole sequence: a request recorded on
    // the EGRESS endpoint proves the translation, and one on the client's own INGRESS endpoint refutes it.
    #[test]
    fn the_egress_row_proves_a_translation_and_the_ingress_row_refutes_one() {
        for (dialects, verified) in [
            (r#"{"anthropic":{"count":1,"body_ok":true}}"#, Some(true)),
            (r#"{"openai":{"count":1,"body_ok":true}}"#, Some(false)),
        ] {
            let gateway = fake_gateway(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
            let recording = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mock_addr = fake_mock_having_seen(std::sync::Arc::clone(&recording), dialects);
            let cfg = crate::run::test_fixture(gateway, mock_addr);
            let v = reverify_cell(&cfg, &CellId::new("openai", "anthropic"), Dialect::Openai);
            assert_eq!(v.verified, verified, "{dialects}: {:?}", v.note);
        }
    }

    // A peer that hung up sent nothing to parse, and the reason says so.
    #[test]
    fn a_connection_closed_without_an_answer_is_not_called_unparseable() {
        let why = |seen: &[u8]| {
            control_failed(Outcome::Malformed {
                seen: seen.to_vec(),
                message: "connection reset".into(),
            })
            .expect("neither is an answer")
        };
        assert!(
            why(b"").contains("closed without answering"),
            "{}",
            why(b"")
        );
        assert!(why(b"garbage").contains("unparseable response"));
    }

    // An unreachable mock is a rig fault. It must not be published as the gateway failing to
    // translate, which is the same inversion `probe.rs` exists to prevent for the served verdict.
    #[test]
    fn an_unreachable_mock_is_unchecked_never_false() {
        let cfg = crate::run::test_fixture(
            "127.0.0.1:1"
                .parse()
                .expect("a literal loopback address parses"),
            "127.0.0.1:2"
                .parse()
                .expect("a literal loopback address parses"),
        );
        let v = reverify_cell(&cfg, &CellId::new("openai", "anthropic"), Dialect::Openai);
        assert_eq!(
            v.verified, None,
            "a rig failure must never convict the gateway"
        );
        assert!(v
            .note
            .unwrap_or_default()
            .contains("recorder could not be cleared"));
    }
}
