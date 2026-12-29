// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// The suite: one gateway, start to finish, in one place.
//
// This is what the deleted shell driver did. It owns SEQUENCING only. Every decision belongs to the
// module that already owns it, so nothing here judges anything: the searches find the peaks, the
// rig-bound check decides what is publishable, the record types decide the shape, and the snapshot
// writer decides what may overwrite what.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use crate::cell::Served;
use crate::ingress::Dialect;
use crate::manifest::Manifest;
use crate::measurement::{Absent, Measurement};
use crate::record::{Cell, CellPerf, Matrix, ResultSnapshot, Served as RecServed, Upstream};
use crate::rigbound;
use crate::run::{self, RunConfig};
use crate::snapshot::{self, Paths, SnapshotError};

pub struct SuiteConfig {
    pub manifest: Manifest,
    pub mock_addr: SocketAddr,
    pub results_dir: std::path::PathBuf,
    pub dialects: Vec<Dialect>,
    pub sweep_duration_s: u64,
    pub min_conc: u32,
    pub max_conc: u32,
    /// Stamped into the artifact so a number can always be traced to the engine that produced it.
    pub measured_at: String,
    pub arch: String,
    /// WHAT THIS RAN ON, in the orchestrator's own words: instance type, core count, memory, and how
    /// the cores were split between gateway, mock and load generator.
    ///
    /// Handed in exactly like `arch`, and for the same reason: the box cannot describe the shape it
    /// was launched with. `run-on-ec2.sh` has exported it as BENCH_HARDWARE all along and
    /// `record.rs` has always had the field, but nothing connected the two - so every published
    /// snapshot carried `"hardware": null` while the harness knew the answer. A board whose whole
    /// claim is that only the gateway differs between columns should be able to say what the
    /// hardware was without asking someone to remember.
    ///
    /// `None` when it was never supplied, published as a literal null rather than a guess.
    pub hardware: Option<String>,
    /// WHICH COMMIT PRODUCED THIS RUN. Resolved orchestrator-side (the box's clone is checked out at
    /// a detached commit and the engine binary is a download, so neither can work it out on the box)
    /// and handed in like `arch` is, rather than read from the environment down here: the snapshot
    /// writer stays a pure function of its config, which is what lets the tests assert on it.
    ///
    /// `None` when the harness could not identify itself, and that is published as a literal null.
    /// The alternative - omitting the key - would make "this run is not reproducible" look exactly
    /// like "this artifact predates provenance", and the whole point of the stamp is telling those
    /// two apart when two runs disagree.
    pub engine_stamp: Option<crate::record::EngineStamp>,
    /// WHICH INSTRUMENT TOOK THE READINGS. The mock and the load generator are half the measuring
    /// apparatus, and `rig` is a MOVING release tag: two runs weeks apart can use different binaries
    /// behind the same URL, so a verdict change between them could be the instrument moving rather
    /// than the gateway, unless the run itself records which mock produced it.
    ///
    /// Resolved orchestrator-side and handed in, exactly like `engine_stamp`: the box's own rig.sh
    /// is what fetched this binary and hashed it, and the engine cannot re-derive that.
    ///
    /// The MOCK only: the load generator is `otb loadgen`, a subcommand of this engine, so
    /// `rig.engine.commit` already identifies it and a second record here would be the same fact
    /// twice.
    pub rig_mock: Option<crate::record::BinaryProvenance>,
    /// The release the rig came from, recorded beside the digests it produced.
    pub rig_release_url: Option<String>,
    /// The gateway's own directory, for resolving its config templates and mounts.
    pub gw_dir: std::path::PathBuf,
    /// The CPU list the GATEWAY is pinned to. Distinct from the generator's: the split is the
    /// comparability basis.
    pub gw_cores: String,
    /// The CPU list the load generator is pinned to. The gateway, the generator and the mock each
    /// get their own cores, and that split is what makes two gateways comparable at all.
    pub load_cores: Option<String>,
}

/// A cell's throughput, already judged against the rig.
struct Judged {
    perf: CellPerf,
}

fn empty_perf() -> CellPerf {
    CellPerf {
        added_latency_p50_us: Measurement::absent(Absent::NotMeasured),
        added_latency_p99_us: Measurement::absent(Absent::NotMeasured),
        gateway_c1_p99_us: Measurement::absent(Absent::NotMeasured),
        direct_c1_p99_us: Measurement::absent(Absent::NotMeasured),
        // The frontier is filled from the metric group's series (in `assemble_cell_measurements`), not
        // here: this is the empty shape every field starts absent in.
        frontier: Vec::new(),
        ..Default::default()
    }
}

/// Narrow a metric-surface `f64` into the artifact's published `i64`, carrying the reason and detail
/// intact when absent. Every group's numbers here are microseconds or whole counts; the metric
/// surface is f64 only because ALL groups share one type (`metric.rs`'s module doc explains why), so
/// this is the one narrowing point shared by every place a metric field becomes a record field.
fn as_i64(m: Option<&Measurement<f64>>) -> Measurement<i64> {
    match m {
        Some(m) => carry(m, |v| v as i64),
        None => {
            Measurement::absent_because(Absent::NotMeasured, "no metric group fills this field")
        }
    }
}

/// Narrow a metric-surface reading into whatever type the record publishes it as, keeping the reason
/// AND the detail when it is absent. What matters is that the absent branch goes through
/// `carry_absence` rather than through `.copied().map(...)`, which silently converts "absent, and
/// here is why" into "absent".
fn carry<T>(m: &Measurement<f64>, f: impl Fn(f64) -> T) -> Measurement<T> {
    match m.value() {
        Some(&v) => Measurement::Measured(f(v)),
        None => carry_absence(m),
    }
}

/// Measure the RIG's own STREAM ceiling on the same cell: the mock's frames/sec at the concurrency
/// the gateway's own stream number was taken at.
///
/// The reference is taken at the reading's own concurrency (see `rigbound.rs`'s header): the rig is not
/// equally fast at every concurrency, so one taken at the top of the range would systematically
/// understate how close the gateway came to it.
fn stream_rig_ceiling(_cfg: &SuiteConfig, dialect: Dialect, at_conc: u32) -> Measurement<f64> {
    // DERIVED, NOT MEASURED. See `run::mock_frame_ceiling_fps`: the direct-to-mock leg engages fewer of
    // this box's cores than the gateway leg (the loadgen drives AND reads, with the gateway's cores
    // idle), so it is systematically slower than the path it was meant to bound - and judging a gateway
    // against it discarded real numbers on seven gateway/metric pairs. We own the mock, so its ceiling
    // is arithmetic: it cannot emit frames faster than it sleeps.
    let ceiling = run::mock_frame_ceiling_fps(dialect, at_conc);
    if ceiling <= 0.0 {
        return Measurement::absent_because(
            Absent::NotMeasured,
            "the mock's declared pacing yields no frame rate to bound against".to_string(),
        );
    }
    Measurement::Measured(ceiling)
}

/// Build a cell's perf block from the metric surface.
///
/// The throughput answer is the FRONTIER, which the metric group reads off the sweep's own rungs and
/// hands over on the series, so nothing here decides anything about it (see `frontier.rs`).
fn judge_cell(
    _cfg: &SuiteConfig,
    _dialect: Dialect,
    metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>,
) -> Judged {
    let mut out = empty_perf();
    judge_added_latency(&mut out, metrics);
    judge_cost(&mut out, metrics);
    Judged { perf: out }
}

/// Fill the added-latency fields straight from the metric surface.
///
/// There is no separate rig-bound verdict to compute here: the
/// group's own two-leg comparison (gateway leg minus a direct-to-mock leg, both taken at c=1) already
/// IS the rig correction, the same way `Streaming::measure`'s `added_ttft`/`added_gap` need no second
/// rig judgement layered on top.
fn judge_added_latency(
    out: &mut CellPerf,
    metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>,
) {
    out.added_latency_p50_us = as_i64(metrics.get("added_latency_p50_us"));
    out.added_latency_p99_us = as_i64(metrics.get("added_latency_p99_us"));
    out.gateway_c1_p99_us = as_i64(metrics.get("gateway_c1_p99_us"));
    out.direct_c1_p99_us = as_i64(metrics.get("direct_c1_p99_us"));
    out.gateway_c1_samples = as_i64(metrics.get("gateway_c1_samples"));
    out.direct_c1_samples = as_i64(metrics.get("direct_c1_samples"));
    out.c1_note = c1_note(metrics);
}

/// Carry the cost group's fields onto the record.
///
/// A STRAIGHT CARRY, WITH NO JUDGEMENT APPLIED, on purpose. Every suppression this column could want
/// has already been decided where the evidence is: the metric refuses a window that had failures
/// (CPU divided by only the successes would describe the failures, not the work) and re-flags the
/// cost as a harness fault when the box was swapping. Re-deciding any of that here, away from the
/// counters, is how two rules drift apart and the artifact ends up disagreeing with itself.
fn judge_cost(
    out: &mut CellPerf,
    metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>,
) {
    let f = |k: &str| -> Measurement<f64> {
        metrics.get(k).cloned().unwrap_or_else(|| {
            Measurement::absent_because(
                Absent::NotMeasured,
                format!("the cost group published no {k} for this cell"),
            )
        })
    };
    out.cpu_us_per_request = f("cpu_us_per_request");
    out.rps_per_cpu_second = f("rps_per_cpu_second");
    out.cost_window_conc = as_i64(metrics.get("cost_window_conc"));
    out.cost_window_ok = f("cost_window_ok");
    out.cost_window_rps = f("cost_window_rps");
    out.cost_core_utilisation = f("cost_core_utilisation");
    out.cost_threads = f("cost_threads");
    out.cost_nonvol_ctxt_per_request = f("cost_nonvol_ctxt_per_request");
    out.cost_majflt = f("cost_majflt");
}

/// HOW MUCH IS BEHIND THE c=1 PERCENTILES.
///
/// `c1_note` was declared and never set. The one thing worth saying there, and the one thing nothing
/// else in the artifact says, is the SAMPLE COUNT behind each leg: a p99 over four thousand round
/// trips and a p99 over eleven are the same published field carrying completely different weight, and
/// a reader deciding whether to trust an added-latency figure has no other way to tell them apart.
///
/// `None`, not a note about zeroes, when either leg produced no count: the added-latency fields are
/// then already absent WITH the group's own reason for it, and a second sentence restating that would
/// be the same fact published twice in two wordings, which is precisely what `Measurement`'s reason
/// exists to prevent.
fn c1_note(metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>) -> Option<String> {
    let gw = metrics.get("gateway_c1_samples")?.copied()?;
    let direct = metrics.get("direct_c1_samples")?.copied()?;
    Some(format!(
        "the c=1 percentiles are taken over {gw:.0} successful gateway round trip(s) and {direct:.0} \
         direct-to-mock round trip(s), each leg a single clean window with no failures"
    ))
}

/// The published per-cell memory window, from the numbers the memory group took.
///
/// This is the field `site/gen-data.mjs` reads memory from, and it reads it from NOWHERE ELSE: its
/// own comment says memory comes solely from the per-cell window, "No fallback, and NO per-gateway
/// memory scalar". While nothing filled this, every board built from this engine published no memory
/// for any gateway, which is a headline metric missing entirely rather than a number being wrong.
///
/// Absences travel intact. A window that could not find the gateway's process tree publishes null
/// with the reason naming the identity it looked for, never a zero: a benchmark that ranks memory
/// ascending would otherwise certify the gateway it failed to measure as the winner.
fn cell_memory(
    metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>,
    series: Option<&crate::metric::Series>,
) -> crate::record::CellMemory {
    let take = |k: &str| {
        metrics.get(k).cloned().unwrap_or_else(|| {
            Measurement::absent_because(Absent::NotMeasured, "no metric group fills this field")
        })
    };
    let rss_series: Vec<crate::record::RssSample> =
        series.map(|s| s.rss.clone()).unwrap_or_default();
    let idle_rss_series: Vec<crate::record::RssSample> =
        series.map(|s| s.idle_rss.clone()).unwrap_or_default();
    // STEADY STATE, derived from the readings rather than left null. The trailing part of the window
    // is where the process has stopped growing, so its median is what the gateway actually costs
    // under sustained load, as distinct from the peak, which one spike can set. Absent when there
    // are too few readings to have a trailing part at all, because a "steady state" computed from
    // one sample would be the sample - and absent for the load's own reason when no load stands
    // behind the readings.
    //
    // ONLY THE LOAD WINDOW'S OWN READINGS. The sampler runs from before the load through the whole
    // recovery window, so `rss_series` is load THEN recovery, and taking the trailing half of the
    // WHOLE series mixes the two: on the 2026-07-29 run one-api's trailing half was 38s of load
    // against 60s of recovery, and the published figure came out 1.3 MiB under what the load window
    // measured. For a gateway that actually releases - 400 MiB under load, 50 after - the blend lands
    // between the two and is neither, while `recovered_rss_mib` beside it already answers "does it
    // give the memory back". Two fields the record deliberately distinguishes must not collapse into
    // each other.
    let load = take("memory_load_s");
    let steady = match load.copied() {
        Some(load_end) => steady_state(&rss_series, load_end),
        None => carry_absence(&load),
    };
    // The plateau verdict travels as a number across the metric surface (every group speaks f64), so
    // it is turned back into the tri-state it really is here: settled, did not settle, or could not
    // be judged. An absent verdict must stay absent rather than collapsing to false, because "it did
    // not settle" is a claim about the gateway and "we could not tell" is a claim about the window.
    //
    // AS A MEASUREMENT, not an `Option<bool>`. `.copied().map(...)` threw the group's reason away on
    // the way through, and the record field it landed in was a plain `Option` the absences map could
    // not see - so a served cell whose window could not judge the plateau published a bare `null`
    // with nothing anywhere saying why, which is the one thing every other null in this artifact
    // cannot do. Same for `load_s` below.
    let plateaued = carry(&take("memory_plateaued"), |v| v != 0.0);
    let load_s = carry(&load, |v| v as i64);
    crate::record::CellMemory {
        // `served` here means the cell was served, which is the only reason a window ran at all.
        served: true,
        // THE PROTOCOL, PUBLISHED. Every duration and every threshold a reader would need to check the
        // numbers below, in the artifact, from the constants themselves - so it cannot drift from what
        // ran. It used to say "until the trailing 60s is flat (cap 300s)", which described a load whose
        // LENGTH depended on the gateway: the flatness test ended the measurement, so a gateway that
        // looked settled early was asked a shorter question than one that looked busy, and their peaks
        // were then ranked against each other. Every cell now gets the same load.
        protocol: format!(
            "cold restart, {}s idle read at rest, then load at c={} for {}s, then {}s with the load \
             removed. `plateaued` is a verdict over the trailing {}s, taken at the END of the load: \
             steady means drift under {}% and range under {}% of the mean. The verdict does not end the \
             load - every cell is loaded for the full duration. Every reading is the SUM of VmRSS over \
             the gateway's process trees, companions included, so a page several of those processes \
             share is counted once in each of them.",
            crate::metric::MEMORY_IDLE_S,
            crate::metric::MEMORY_WINDOW_CONCURRENCY,
            crate::metric::MEMORY_LOAD_S,
            crate::metric::MEMORY_RECOVERY_S,
            crate::metric::MEMORY_PLATEAU_WINDOW_S,
            crate::metric::MEMORY_TREND_PCT,
            crate::metric::MEMORY_RANGE_PCT,
        ),
        idle_rss_mib: take("memory_idle_mib"),
        peak_rss_mib: take("memory_peak_mib"),
        peak_rss_hwm_mib: take("memory_hwm_mib"),
        recovered_rss_mib: take("memory_recovered_mib"),
        growth_rate_mib_per_min: take("memory_growth_rate_mib_per_min"),
        time_to_plateau_s: take("memory_time_to_plateau_s"),
        load_s,
        plateaued,
        // Both windows disclose their own length. idle_window_s has been null since the field was
        // declared, because idle was one instantaneous read and there was no window to name.
        idle_window_s: Some(crate::metric::MEMORY_IDLE_S as i64),
        // THE SLICE THE NUMBER CAME FROM, not the length of the wait. This published
        // `MEMORY_RECOVERY_S` (60) while `recovered_rss_mib` is the median over the trailing
        // `MEMORY_RECOVERY_MEDIAN_S` (30) - the first half still holds the descent from peak, so a median
        // across the whole minute would report a level the process never sat at. The wait is still 60 s
        // and the `protocol` string above still says so; this field names the window the published figure
        // is a median of, which is what a reader checking it needs.
        recovery_window_s: Some(crate::metric::MEMORY_RECOVERY_MEDIAN_S as i64),
        steady_state_rss_mib: steady,
        rss_series,
        idle_rss_series,
        shape: take("memory_shape"),
        idle_shape: take("memory_idle_shape"),
        idle_static: take("memory_idle_static"),
        idle_growth_rate_mib_per_min: take("memory_idle_growth_rate_mib_per_min"),
        ..Default::default()
    }
}

/// The median of the trailing half of the LOAD window's readings.
///
/// Median, not mean: one allocator spike at the end of a window would drag a mean and misreport the
/// level the process settled at. Trailing half, because the start of the window is the ramp, and
/// including the ramp measures how fast it grew rather than where it stopped.
///
/// `load_end_s` bounds which readings count. The series it is given spans the load AND the recovery
/// window that follows it, so without the bound the "trailing half" is mostly post-load samples and
/// this reports where memory settled AFTER the load stopped - which is `recovered_rss_mib`'s
/// question, not this one.
fn steady_state(series: &[crate::record::RssSample], load_end_s: f64) -> Measurement<f64> {
    let under_load: Vec<&crate::record::RssSample> = series
        .iter()
        .filter(|s| (s.t_s as f64) <= load_end_s)
        .collect();
    let tail: Vec<f64> = under_load
        .iter()
        .skip(under_load.len() / 2)
        .filter_map(|s| s.rss_mib.copied())
        .collect();
    if tail.len() < 2 {
        return Measurement::absent_because(
            Absent::NotMeasured,
            format!(
                "the window produced {} usable reading(s), too few to say where memory settled",
                tail.len()
            ),
        );
    }
    // DELEGATED RATHER THAN REPEATED. This was a hand-rolled sort-and-take-the-middle using
    // `partial_cmp(b).unwrap_or(Ordering::Equal)` - the identical comparator, and therefore the
    // identical defect, as `stats::median` had: a non-finite sample makes that comparator a non-total
    // order, which leaves the whole slice in an unspecified permutation and makes the answer depend on
    // the order the samples arrived in rather than on the samples.
    //
    // `stats::median` now refuses a non-finite input outright. Two implementations of one statistic
    // means a guard added to either is absent from the other, so the duplicate is gone instead of
    // separately patched: whatever the board's rule for a median is, there is one place it lives.
    crate::stats::median(&tail)
}

/// The published per-cell streaming block, from the numbers the streaming group took.
///
/// `stream_served` is derived from whether a difference was actually obtained, never asserted. A
/// dialect the mock cannot stream natively, or a leg that produced no frame, carries the group's own
/// reason as a STATUS rather than a `false`: `false` would say the gateway does not stream, which is
/// a claim about the gateway, and the reason we have is usually a claim about the rig.
fn cell_stream(
    cfg: &SuiteConfig,
    dialect: Dialect,
    metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>,
    series: Option<&crate::metric::Series>,
) -> crate::record::CellStream {
    // The record carries these as integer microseconds; the metric surface is f64 so every group has
    // one type. Truncation here loses at most a microsecond off a latency difference.
    let us = |k: &str| -> Measurement<i64> { as_i64(metrics.get(k)) };

    // A comparison COUNTS AS SERVED when it produced a number, and equally when the difference came
    // out below what the rig can resolve: both legs delivered frames and the comparison ran; only the
    // difference was too small to weigh. Publishing that as a status would read as "the stream did not
    // flow", the opposite of what happened.
    let flowed = |k: &str| {
        metrics
            .get(k)
            .is_some_and(|m| m.is_measured() || matches!(m.reason(), Some(Absent::BelowResolution)))
    };
    let ttft = metrics.get("added_ttft_p50_us");
    // THE VERDICT IS OVER EVERY STREAMING COMPARISON, NOT THE TTFT ONE ALONE. It read
    // `added_ttft_p50_us` and nothing else, so a cell whose gap figures measured cleanly - which can
    // only happen if frames flowed through the gateway and were timed - published `stream_served` as
    // the TTFT leg's absence token and read as a cell that did not stream, while carrying measured
    // streaming numbers two fields down.
    let (stream_served, reason, stream_error) = match ttft {
        Some(_) if flowed("added_ttft_p50_us") => {
            (crate::record::StreamServed::Bool(true), None, None)
        }
        // Probed, the TTFT half produced nothing, but the gap half did: served, with the TTFT
        // absence's own reason beside it so the partial is stated rather than implied.
        Some(m) if flowed("added_gap_p50_us") || flowed("added_gap_p99_us") => (
            crate::record::StreamServed::Bool(true),
            m.reason().map(|r| r.token().to_string()),
            m.detail().map(str::to_string),
        ),
        // Probed, and no comparison was a number. The reason travels as the status so a reader is
        // never left to infer a gateway property from a rig limit.
        Some(m) => match m.reason() {
            Some(r) => (
                crate::record::StreamServed::Status(r.token().to_string()),
                Some(r.token().to_string()),
                m.detail().map(str::to_string),
            ),
            None => (crate::record::StreamServed::default(), None, None),
        },
        None => (crate::record::StreamServed::default(), None, None),
    };

    let mut out = crate::record::CellStream {
        stream_served,
        // THE TOKEN, and the prose in the field that is for prose. `reason` carried the absence's
        // free-text detail while the identically named `Cell::reason` carries a token, so one name
        // meant two things in one artifact and a cell whose absence had no detail published a null
        // reason beside a status that plainly had one.
        reason,
        stream_error,
        added_ttft_p50_us: us("added_ttft_p50_us"),
        added_ttft_p99_us: us("added_ttft_p99_us"),
        added_gap_p50_us: us("added_gap_p50_us"),
        added_gap_p99_us: us("added_gap_p99_us"),
        stream_c1_note: stream_c1_note(metrics),
        ttft_gw_samples: as_i64(metrics.get("ttft_gw_samples")),
        ttft_direct_samples: as_i64(metrics.get("ttft_direct_samples")),
        gap_gw_samples: gap_samples(metrics, "gateway_c1_frames"),
        gap_direct_samples: gap_samples(metrics, "direct_c1_frames"),
        // THE RUNGS THE TWO STREAM SEARCHES WALKED, published whatever the verdict, for the same
        // reason `sweep_max_proxy` is: when a ceiling is suppressed as mock-bound or absent because
        // the search ran out of range, the rungs are the only thing that explains why.
        sweep_streams: series.map(|s| s.sweep_streams.clone()).unwrap_or_default(),
        ..Default::default()
    };
    judge_streams_sustained(cfg, dialect, &mut out, metrics);
    out
}

/// The inter-frame gaps one c=1 stream yielded, from its frame count: a stream of n frames has n-1
/// gaps, which is exactly the population `metric::gap_percentile_us` ranks over. Absent with the
/// frame count's own reason.
fn gap_samples(
    metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>,
    frames_key: &str,
) -> Measurement<i64> {
    as_i64(metrics.get(frames_key)).map(|f| (f - 1).max(0))
}

/// What the concurrency-1 streaming legs were actually taken over.
///
/// `stream_c1_note` was declared and never set. What is worth saying there, and is said NOWHERE else
/// in the artifact, is how many frames each of the two single streams produced: the gap p50 this
/// block publishes is a median over the intervals BETWEEN those frames, so a leg that yielded three
/// frames and one that yielded sixty-four give the same field wildly different weight, and a reader
/// looking at a suspicious gap has no other way to tell which they are holding. `None` when the group
/// took no stream at all - there is nothing to describe, and a note saying "0 frames" beside an
/// absence that already carries its own reason would be the same fact twice.
fn stream_c1_note(
    metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>,
) -> Option<String> {
    let gw = metrics.get("gateway_c1_frames")?.copied()?;
    let direct = metrics.get("direct_c1_frames")?.copied()?;
    if gw <= 0.0 && direct <= 0.0 {
        return None;
    }
    // WHAT IS ACTUALLY TRUE OF EACH PERCENTILE. This note used to end "the p99 fields are absent
    // because one stream cannot support a 99th percentile" - false of `added_ttft_p99_us` on every
    // healthy streaming cell, because that pair is taken over STREAM_TTFT_SAMPLES separate probes, not
    // over one stream. Only the added-GAP figures come from the intervals inside a single stream, and
    // even there the claim was wrong in the other direction: a stream carries STREAM_FRAME_BUDGET
    // frames, so it yields that many gaps minus one - plenty for a percentile. A reader checking either
    // statement against the artifact would have found a published p99 sitting beside a note saying it
    // could not exist.
    let ttft_n = |k: &str| {
        metrics
            .get(k)
            .and_then(|m| m.copied())
            .map(|v| format!("{v:.0}"))
            .unwrap_or_else(|| "no".to_string())
    };
    Some(format!(
        "the c=1 streaming legs read {gw:.0} frame(s) through the gateway and {direct:.0} direct to \
         the mock, out of a {} frame budget. The added-GAP figures are percentiles over the intervals \
         inside those two streams. The added-TTFT figures are percentiles over separate probes - {} \
         through the gateway and {} direct, out of {} attempted per leg - so they carry that weight \
         and no more",
        crate::metric::STREAM_FRAME_BUDGET,
        ttft_n("ttft_gw_samples"),
        ttft_n("ttft_direct_samples"),
        crate::metric::STREAM_TTFT_SAMPLES
    ))
}

/// Judge the streams-sustained ceiling against the MOCK's own frames/sec at the same concurrency.
///
/// The figure is published with its headroom beside it, never withheld for being near the mock's rate:
/// see `apply_streams_sustained_verdict`.
fn judge_streams_sustained(
    cfg: &SuiteConfig,
    dialect: Dialect,
    out: &mut crate::record::CellStream,
    metrics: &std::collections::BTreeMap<&'static str, Measurement<f64>>,
) {
    let missing =
        || Measurement::absent_because(Absent::NotMeasured, "no metric group fills this field");
    let fps = metrics
        .get("streams_sustained_fps")
        .cloned()
        .unwrap_or_else(missing);
    let conc_m = metrics
        .get("streams_sustained")
        .cloned()
        .unwrap_or_else(missing);

    let (Some(&value), Some(&conc_f)) = (fps.value(), conc_m.value()) else {
        let absent: Measurement<f64> = carry_absence(&fps);
        out.streams_sustained = carry_absence(&absent);
        out.streams_sustained_fps = absent;
        return;
    };
    let conc = conc_f as u32;
    // c == 0 is `bisect_ceiling`'s own MEASURED "nothing sustains this gate": there is no concurrency
    // to take a reference AT, and a gateway that cannot carry a single clean stream cannot have been
    // bounded by the mock, because the mock was never asked to do anything.
    if conc == 0 {
        out.streams_sustained = Measurement::Measured(0);
        out.streams_sustained_fps = Measurement::Measured(0.0);
        out.streams_sustained_mock_ceiling = None;
        out.streams_sustained_headroom = None;
        return;
    }
    apply_streams_sustained_verdict(out, value, conc, stream_rig_ceiling(cfg, dialect, conc));
}

/// Re-wrap an absence so its reason AND its detail survive a narrowing. The searches attach their
/// lower bound as prose, and flattening that to a bare null is the one place "the engine discards the
/// measurement" was literally true.
///
/// GENERIC IN THE SOURCE TYPE as well as the target, so it also serves the companion fields:
/// `rps_max_proxy_concurrency` and `conc_at_peak` beside `rps_max_proxy`, and their sustained and
/// stream equivalents. Those were built with `Measurement::absent(reason)`, which keeps the label and
/// drops the evidence - "rig_limited" with no "against a rig ceiling of N at c=M" - so a reader who
/// opened the absences map at a twin's key got strictly less than at the primary's, about a value the
/// board is refusing to publish. One absence, one story, at every key that carries it.
///
/// A measured input yields `NotMeasured`, which is unreachable from the call sites (all inside an
/// absent branch) and is the conservative answer if one ever stops being.
fn carry_absence<A, T>(m: &Measurement<A>) -> Measurement<T> {
    match (m.reason().cloned(), m.detail()) {
        (Some(r), Some(d)) => Measurement::absent_because(r, d),
        (Some(r), None) => Measurement::absent(r),
        (None, _) => Measurement::absent(Absent::NotMeasured),
    }
}

/// Fill the streams-sustained fields from the measurement and the mock's derived ceiling. PURE, and
/// separate from its judge: the suite's own fixture points the gateway and the mock at one server, so
/// a decision welded to a live reference would be untestable end to end.
///
/// MATCHING THE MOCK'S RATE IS THE GATEWAY SUCCEEDING. The mock paces its deltas at a fixed interval
/// and says so in its own header: "the pacing is the model generating tokens; the stream suite measures
/// what a gateway ADDS on top of it". So the mock's frames/sec is not a capacity it ran out of, it is
/// the TARGET RATE - c streams times one frame per interval. A gateway that forwards every frame as it
/// arrives lands at ~99% of it, which is the best available outcome, and it was suppressed as
/// rig-limited: 13 cells lost `streams_sustained` and 11 lost `cpu_fps` on the 2026-07-28 board, with
/// agentgateway keeping pace to within 0.7% and publishing nothing.
///
/// Whether it SHOULD have kept pace is what the gate decides, and the gate is about delivery - frames
/// arriving, nothing stalling, streams not erroring. That is the right question and it is asked
/// separately, so a gateway that cannot keep pace falls short there and the shortfall is published as
/// its own rather than hidden behind ours.
fn apply_streams_sustained_verdict(
    out: &mut crate::record::CellStream,
    value: f64,
    conc: u32,
    reference: Measurement<f64>,
) {
    out.streams_sustained_fps = Measurement::Measured(value);
    out.streams_sustained = Measurement::Measured(i64::from(conc));
    out.streams_sustained_mock_ceiling = reference.copied();
    out.streams_sustained_headroom = rigbound::headroom(value, &reference);
}

/// WHAT EACH PUBLISHED METRIC MEANS, built from the constants that define it.
///
/// Every entry answers the three questions a reader needs to check a number rather than trust it:
/// what quantity is this, which observations counted, and how did the measurement know to stop. The
/// third is the one this engine got wrong for a long time - a search that stopped on a chosen flatness
/// count published a smaller number as a "maximum" and said nothing about having chosen.
///
/// Formatted from the constants, never hand-written. The retired throughput gate is why: every surface
/// described it as "p99 < 1 s" while the engine enforced 20 ms - a bar 96% of the 1632 recorded rungs
/// pass, against 57% for the real one - so readers reasoned about a test that never ran.
pub fn metric_definitions() -> std::collections::BTreeMap<String, String> {
    let mut d = std::collections::BTreeMap::new();
    let bounds: Vec<String> = crate::frontier::P99_BOUNDS_US
        .iter()
        .map(|us| format!("{}ms", us / 1000))
        .collect();
    d.insert(
        "perf.cost".to_string(),
        format!(
            "WHAT A REQUEST COST, in microseconds of gateway CPU. User plus system time, summed \
             across the gateway's whole PROCESS TREE (a gateway that forks workers keeps its CPU in \
             the children, and a parent-only reading would report a busy gateway as idle), sampled \
             as the DIFFERENCE across one load window and divided by every request answered for it: \
             those completed inside it and those still running when it closed, whose CPU is in the same \
             difference. That count is `cost_window_ok`, and `cost_window_rps` is the same count over \
             the whole span between the two CPU readings, so `cost_window_rps` x `cpu_us_per_request` / \
             1e6 / `cost_core_utilisation` is the number of pinned cores. \
             \
             WHY IT EXISTS BESIDE THROUGHPUT. Peak rps is a SATURATION number: once a gateway fills \
             the cores it is pinned to, the ladder stops describing the gateway and starts describing \
             the box, and two gateways at that wall read the same however different they are. Cost per \
             request has no such ceiling - at saturation both serve the same rate by definition, and \
             the one doing less work per request still reads lower. It is also the figure that maps to \
             money, since half the CPU serves the same traffic on half the instance. \
             \
             MEASURED AT ONE CONCURRENCY, c={COST_CONC}, HELD IDENTICAL FOR EVERY GATEWAY and published \
             as `cost_window_conc`. No single concurrency is below saturation for a field spanning \
             double-digit to five-figure rps, so matched LOAD is impossible and matched CONCURRENCY is \
             the honest substitute - and it is stated rather than assumed. \
             \
             REFUSED, NOT ESTIMATED, IN THREE CASES. A window with ANY failure publishes no cost at \
             all: CPU spent refusing requests is real, but dividing it by only the successes would \
             describe the failures rather than the work. A window that completed no request, or that \
             this host could not drive as asked (no readable load generator result, or connections it \
             refused itself), has no work of the gateway's to charge the CPU to. And a window with \
             major page faults means the box was SWAPPING, so what was timed is the disk - those \
             numbers publish with `cost_majflt` non-zero and the cost itself marked a harness fault, so \
             a reader sees why the row looks wrong instead of finding a hole. \
             \
             `cost_core_utilisation` is the fraction of the PINNED cores busy across that same span. \
             It is what makes a peak interpretable: near 1.0 the gateway had filled the cores it was \
             given and its throughput number is a real ceiling; well below it, the limit is somewhere \
             else and the peak means something else. \
             \
             `cost_nonvol_ctxt_per_request` is how often the kernel took a core away from the gateway: \
             its per-thread counts, summed over every thread running at each end of the window. A \
             thread's count goes when the thread exits, so a gateway that shed threads inside the window \
             reads LOWER than it was, and when the sum fell outright the figure is absent.",
            COST_CONC = crate::metric::COST_WINDOW_CONCURRENCY
        ),
    );
    d.insert(
        "perf.frontier".to_string(),
        format!(
            "THROUGHPUT AT A TAIL LATENCY YOU ACCEPT. For each declared bound, the highest requests/sec \
             this cell carried at a concurrency whose 99th-percentile latency stayed under that bound and \
             whose failure count is zero. Bounds: {} plus one reading with no latency bound at all \
             (failures only). \
             \
             HOW A CONCURRENCY IS READ. It is driven for {} windows, and \
             each concurrency is read as the median of its windows: rps, `p99_us`, completed requests and \
             failed requests are each their own median over all of them, the windows with failures \
             included. So the `p99_us` and the `samples` of a reading need not come from one window, and \
             a minority of the windows behind it may have failed requests. A rig stop can leave two \
             windows: rps and completed requests are then the lower of the two and `p99_us` and failed \
             requests the higher, so both must hold. A window left alone stands for itself. \
             \
             ONE MEASUREMENT, READ SIX WAYS: a single concurrency sweep, published as `sweep_max_proxy`, \
             so every reading is re-derivable from the rungs rather than taken on trust. Monotone \
             non-decreasing across the bounds BY CONSTRUCTION - relaxing a bound only adds concurrencies to \
             the set a maximum is taken over - so a reading cannot exceed a looser one. \
             \
             A WINDOW WITH ONE FAILURE IS A FAILED WINDOW, with no tolerated ratio: the load generator \
             counts connections the RIG could not open separately (`rig_refused`, and those windows are \
             discarded), so a failure counted here is the gateway losing a request it had accepted. \
             \
             TERMINATION: the sweep climbs a doubling ladder from the floor and stops at the first \
             concurrency where no window served cleanly, because more concurrency cannot un-fail those \
             requests. Each reading names `first_disqualified_conc`, the lowest concurrency above it whose \
             median does not qualify - that pair is the proof it is a boundary. A reading taken at the \
             highest concurrency the sweep probed sets `lower_bound: true`: nothing above it was tested, \
             so the rate is real but is a floor rather than a ceiling. When higher concurrencies were \
             tested, still met the bound and only carried less, the rate peaked inside the range: \
             `first_disqualified_conc` is absent and `lower_bound` stays false. \
             A window in which the gateway completed no request at all is a failed rung like any \
             other. Only a RIG stop (a load this host could not run or connections it could not make, or \
             a load generator with no readable result) interrupts the sweep; its frontier is then read \
             from the windows taken before the stop. Each reading without a boundary below the stop names \
             the concurrency it stopped at and the cause in its absences, and when any reading does, every \
             published rate sets `lower_bound: true`. When every reading has its boundary below the stop, \
             the boundaries stand and the stop marks nothing. A bound no concurrency met publishes \
             `bound_not_met`. \
             \
             The `p99_us` on a reading is the tail that concurrency ACTUALLY produced, never the bound - \
             4ms under a 100ms bound is not the same finding as 99ms. It covers every request answered, the \
             ones still running when a window closed included, while rps and `samples` count only the \
             requests completed inside the windows.",
            bounds.join(", "),
            crate::search::WINDOWS_PER_RUNG,
        ),
    );
    d.insert(
        "perf.added_latency".to_string(),
        "WHAT THE GATEWAY ADDS, at concurrency 1. The gateway leg's percentile minus the same request \
         taken straight to the mock, one at a time, in two windows of the same length run back to back: \
         the gateway's, then the mock's. No search and no \
         threshold: there is nothing to stop early and nothing to decide. A proxy cannot answer faster \
         than what it proxies, so a gateway leg that reads below the mock's publishes `below_resolution` \
         - the best result the comparison can express - and every surface renders that apart from a \
         never-measured hole. An exact tie is a measured 0."
            .to_string(),
    );
    d.insert(
        "stream.streams_sustained".to_string(),
        format!(
            "THE MOST CONCURRENT SSE STREAMS THIS CELL CARRIES CLEANLY, and the frames/sec at that \
             point. A concurrency holds the gate when every expected content frame arrives (ratio \
             {:.1}, i.e. no tolerance - a proxy that drops a frame has dropped a user's token), no \
             inter-frame gap exceeds {}x the mock's own pacing interval, and under {:.1}% of streams \
             error. \
             \
             A window opens all its connections in one burst, and frames/sec divides by the whole window, \
             connection set-up included. A connection the gateway's listen queue drops is retried by the \
             kernel after a second or more, so at high counts the streams need not all be open at the same \
             instant. \
             \
             TERMINATION: a bisection looks for the boundary, taking the gate to be monotone in \
             concurrency, and the concurrency it settles on is then measured again. The published figure \
             is the highest concurrency CONFIRMED, by a majority of its {} windows. One that fails its \
             confirmation is stepped down from, so concurrencies between the published figure and the \
             lowest one that failed may not have been tested. `sweep_streams` carries \
             every rung probed. A range whose top still passed publishes an absence rather than a \
             ceiling, because the top of the range is our choice and not the gateway's answer.",
            crate::run::STREAM_MIN_DELIVERY_RATIO,
            crate::run::STREAM_STALL_MULTIPLIER,
            crate::run::STREAM_MAX_ERROR_RATIO * 100.0,
            crate::search::WINDOWS_PER_RUNG,
        ),
    );
    d.insert(
        "stream.added_ttft_and_gap".to_string(),
        "WHAT THE GATEWAY ADDS TO A STREAM, at concurrency 1: time to the first event, and the gaps \
         between frames inside one stream, each as the gateway leg minus the same stream taken straight \
         to the mock. Time-to-first-EVENT rather than first token, deliberately and by the same \
         definition on both legs: a frame budget of one is satisfied by a dialect's opening scaffolding \
         (openai sends a role delta, anthropic a `message_start`), so the quantity is the same on both \
         sides and the difference still isolates what the gateway added. No provider speaks the `ag-ui` and \
         `ui-message-stream` client protocols, so on those rows the leg taken straight to the mock is its \
         openai stream, and the figures include producing the client protocol."
            .to_string(),
    );
    // Memory's definition is the `protocol` string on the memory block itself, where it has been since
    // before this map existed. Duplicating it here would create the second place for one statement to
    // drift that this map's own doc warns about.
    d.insert(
        "memory".to_string(),
        "See each cell's `memory.protocol`, which states the durations, both plateau thresholds and how \
         a process tree is summed, formatted from the constants that ran."
            .to_string(),
    );
    d
}

/// The concurrency the box-qualification observation is taken at, and the band it must hold.
///
/// Both constants, for the same reason the memory window is: this number is compared against the
/// SAME box's previous runs, so anything that moves between runs makes the comparison meaningless.
const QUALIFY_CONCURRENCY: u32 = 32;
const QUALIFY_BAND_PCT: f64 = 20.0;

/// Parse an optional hard direct c=32 throughput floor (`OTB_QUALIFY_MIN_RPS`).
///
/// Unset or non-positive disables the floor (used by local/CI unit tests on small runners).
/// On EC2 field boxes, `run-on-ec2.sh` sets `OTB_QUALIFY_MIN_RPS=300000` (target 400k-500k on
/// m7g.4xlarge) so a slow rig rebuild can never silently seed or pass qualification.
fn qualify_min_rps_from(raw: Option<&str>) -> Option<f64> {
    raw.and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn apply_qualify_floor(
    outcome: crate::qualify::Outcome,
    observed: &Measurement<f64>,
    min_rps: Option<f64>,
) -> crate::qualify::Outcome {
    if let Some(floor) = min_rps {
        if !observed
            .value()
            .is_some_and(|&v| v.is_finite() && v >= floor)
        {
            return crate::qualify::Outcome::Fail;
        }
    }
    outcome
}

/// Qualify the BOX, before believing anything it measured about a gateway.
///
/// The observation is the rig's own throughput straight to the mock, with no gateway in the path, so
/// it is a property of the machine rather than of whatever is being benchmarked on it. Judged against
/// the median of the same observation from this box's previous runs.
///
/// `Sense::HigherIsBetter` and the one-sided band are `qualify`'s own decision, and its comment
/// explains why it must stay one-sided: a box cannot randomly get faster, so an improvement means the
/// BASELINE was the noisy run, and failing on it would terminate healthy boxes and burn the
/// replacement budget. Only degradation counts.
///
/// This takes ONE observation and judges it; `qualify_box_with_retry` decides what a Fail does to
/// the run.
fn qualify_box(cfg: &SuiteConfig, history: &[f64]) -> serde_json::Value {
    let direct = RunConfig {
        gateway_addr: cfg.mock_addr,
        mock_addr: cfg.mock_addr,
        model: cfg.manifest.model.clone(),
        // Empty for the same reason as the rig reference: this drives the MOCK, not the gateway.
        egress_models: Default::default(),
        auth: cfg.manifest.auth.clone(),
        dialects: vec![Dialect::Openai],
        sweep_duration_s: cfg.sweep_duration_s,
        probe_timeout: Duration::from_secs(10),
        load_cores: cfg.load_cores.clone(),
        gw_cores: cfg.gw_cores.clone(),
        // No gateway is in this path at all, so there is no gateway process to attribute anything to.
        static_headers: Vec::new(),
        egress_headers: Default::default(),
        runtime: crate::manifest::Runtime::Native {
            proc_match: String::new(),
        },
        companion_runtimes: Vec::new(),
        // The reference drives the MOCK directly. There is no gateway process behind it, so there is
        // nothing to restart, and a spec here would let a reference measurement bounce the gateway.
        relaunch: None,
        relaunch_companions: Vec::new(),
        relaunch_commands: Vec::new(),
        relaunch_launcher: Default::default(),
        // The reference drives the MOCK, which serves every dialect at its standard path. A
        // gateway's prefix must not follow it here or the reference would probe a path the mock
        // does not have and the ceiling would read as unmeasurable.
        declared_path: String::new(),
        // The reference drives the MOCK at its standard paths; a gateway's override must not follow.
        cell_paths: Default::default(),
        matrix: Vec::new(),
        matrix_note: String::new(),
        inbound_note: String::new(),
        untestable_cells: Vec::new(),
        untestable_note: String::new(),
    };
    let id = crate::cell::CellId::new(Dialect::Openai.as_str(), Dialect::Openai.as_str());
    let observed = run::measure_at(&direct, &id, QUALIFY_CONCURRENCY);

    let baseline = crate::qualify::rolling_baseline(history.to_vec());
    let (outcome, drift) = crate::qualify::judge(
        observed.clone(),
        baseline.clone(),
        QUALIFY_BAND_PCT,
        crate::qualify::Sense::HigherIsBetter,
    );
    let min_rps = qualify_min_rps_from(std::env::var("OTB_QUALIFY_MIN_RPS").ok().as_deref());
    let outcome = apply_qualify_floor(outcome, &observed, min_rps);

    let mut verdict = serde_json::json!({
        "outcome": outcome.token(),
        "band_pct": QUALIFY_BAND_PCT,
        "concurrency": QUALIFY_CONCURRENCY,
        "observed_rps": observed.value().copied(),
        // THE ARTIFACT'S OWN VOCABULARY, not a Rust Debug tag. Every other null in this snapshot
        // says "not_measured"; this said "NotMeasured", so a consumer branching on the published
        // token did not recognise it - and the absence's detail, the only statement of WHY the box
        // was judged, was dropped entirely.
        "observed_absent_reason": observed.reason().map(|r| r.token()),
        "observed_absent_detail": observed.detail(),
        "baseline_rps": baseline.value().copied(),
        "drift_pct": drift.value().copied(),
        "baseline_samples": history.len(),
    });
    if let Some(floor) = min_rps {
        if let Some(obj) = verdict.as_object_mut() {
            obj.insert("min_rps".to_string(), serde_json::json!(floor));
        }
    }
    verdict
}

/// How long to wait before re-taking a failed box qualification.
const QUALIFY_RETRY_PAUSE: Duration = Duration::from_secs(5);

/// Qualify the box, re-taking a Fail once, and refuse the run only if the retry fails too.
///
/// A FAIL REFUSES THE GATEWAY (`BOX_QUALIFICATION_FAILED`, the marker an orchestrator greps for): the
/// incident `qualify` exists to prevent is a whole grid measured on a bad box. But the observation
/// is a single c=32 window, and one transient bad window would otherwise throw away a gateway's whole
/// run - August drift was -3.3..+2.7 % against a 20 % band, so a real fail is a broken box and a
/// broken box fails twice. So a Fail is re-taken once after `pause`, and the second verdict decides.
/// Seed and skip keep their meaning and are never retried or refused.
///
/// WHEN A RETRY HAPPENED, BOTH OBSERVATIONS ARE PUBLISHED: the top-level fields are the deciding
/// (second) verdict, exactly the shape a single-attempt verdict has, and `attempts` lists both. The
/// attempt entries name their rate `rps`, not `observed_rps`, on purpose: run-on-ec2.sh builds the
/// next run's baseline by grepping every `"observed_rps"` out of the snapshots, and a failed first
/// attempt must not enter that median. A verdict with no retry carries no `attempts` key at all, so
/// it is byte-for-byte the August shape.
///
/// `measure` and `pause` are injected so the rule is testable without a mock or a 5 s sleep.
fn qualify_box_with_retry(
    mut measure: impl FnMut() -> serde_json::Value,
    mut pause: impl FnMut(Duration),
) -> Result<serde_json::Value, SnapshotError> {
    fn failed(v: &serde_json::Value) -> bool {
        v.get("outcome").and_then(serde_json::Value::as_str) == Some("fail")
    }
    fn attempt(v: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "outcome": v.get("outcome").cloned().unwrap_or(serde_json::Value::Null),
            "rps": v.get("observed_rps").cloned().unwrap_or(serde_json::Value::Null),
            "drift_pct": v.get("drift_pct").cloned().unwrap_or(serde_json::Value::Null),
        })
    }

    let first = measure();
    if !failed(&first) {
        return Ok(first);
    }
    eprintln!(
        "suite: box qualification failed ({}) - re-taking it once after {}s",
        attempt(&first),
        QUALIFY_RETRY_PAUSE.as_secs()
    );
    pause(QUALIFY_RETRY_PAUSE);
    let mut second = measure();
    let attempts = serde_json::Value::Array(vec![attempt(&first), attempt(&second)]);
    if let Some(obj) = second.as_object_mut() {
        obj.insert("attempts".to_string(), attempts);
    }
    if failed(&second) {
        return Err(SnapshotError::BoxQualificationFailed { verdict: second });
    }
    Ok(second)
}

/// Every previous box-qualification observation available to this run.
///
/// TWO SOURCES, BECAUSE THE BOX HAS NO HISTORY OF ITS OWN.
///
/// Reading the results directory is right when the engine runs where the record lives. In the field
/// it does not: every gateway gets a FRESH EC2 instance that fetches its own manifest and the rig,
/// and nothing else. That directory is empty there, so the baseline was absent, so the qualification
/// seeded instead of judging - every box, every gateway, every run since the check was written. A
/// box running 30% slow would have seeded a fresh baseline and passed, and its gateway's whole
/// column would have been measured on a rig nothing compared against anything.
///
/// `OTB_QUALIFY_BASELINE` is how the orchestrator hands over what it knows: it holds the history and
/// the box does not. A single observation is enough to judge against - `rolling_baseline` takes the
/// median of what it is given - and the env value is appended to whatever the directory yields
/// rather than replacing it, so running where the record does live still uses the record.
///
/// The observation is the RIG's own loopback throughput at a fixed concurrency, not the gateway's,
/// which is why one pooled baseline across gateways is the right comparison and not a per-gateway
/// one: it is the box being qualified.
fn qualify_history(results_dir: &Path) -> Vec<f64> {
    qualify_history_with(
        results_dir,
        std::env::var("OTB_QUALIFY_BASELINE").ok().as_deref(),
    )
}

/// `qualify_history` over the env value as an argument (`None` when unset), so a test can exercise
/// the rule without mutating a process-global that every concurrently running suite test reads -
/// and that, now a confirmed Fail refuses the run, would turn those tests into refusals.
fn qualify_history_with(results_dir: &Path, handed: Option<&str>) -> Vec<f64> {
    let mut out = qualify_history_on_disk(results_dir);
    if let Some(v) = handed.and_then(|v| v.trim().parse::<f64>().ok()) {
        if v > 0.0 {
            out.push(v);
        }
    }
    out
}

/// The part that reads the directory, separated so the env contribution above is testable without a
/// filesystem and this stays a pure function of what is on disk.
///
/// ONLY RUNS THAT QUALIFY CONTRIBUTE. `Outcome::qualifies_as_baseline` states the rule - a pass or a
/// seed is a measurement taken on a box nothing was wrong with, a fail is a box that was already
/// judged contaminated, and a skip measured nothing - but this harvested every record it could parse,
/// so a failed qualification's rps went straight into the median that decides whether the NEXT run
/// fails. A contaminated box would have spent its whole history dragging the band down toward itself
/// until nothing failed the gate at all, which is the gate quietly switching itself off.
///
/// A record with no readable outcome does not contribute either. "Not known to qualify" is treated as
/// "does not qualify" because the alternative is admitting a fail on the strength of it being
/// unlabelled, and the whole point of the filter is what it keeps out.
fn qualify_history_on_disk(results_dir: &Path) -> Vec<f64> {
    let Ok(entries) = std::fs::read_dir(results_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("result_") || !name.ends_with(".json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let qualifies = value
            .pointer("/rig/box_qualify/outcome")
            .and_then(serde_json::Value::as_str)
            .and_then(crate::qualify::Outcome::from_token)
            .is_some_and(|o| o.qualifies_as_baseline());
        if !qualifies {
            continue;
        }
        if let Some(rps) = value
            .pointer("/rig/box_qualify/observed_rps")
            .and_then(serde_json::Value::as_f64)
        {
            out.push(rps);
        }
    }
    out
}

/// Run the whole suite for one gateway and write its snapshot.
pub fn run_suite(cfg: &SuiteConfig, gateway_addr: SocketAddr) -> Result<Paths, SnapshotError> {
    run_suite_with(cfg, gateway_addr, crate::metric::METRICS)
}

/// The same suite over an explicit metric list, so a test can drive it end to end without paying for
/// every real measurement. `run_suite` passes the engine's real surface.
pub fn run_suite_with(
    cfg: &SuiteConfig,
    gateway_addr: SocketAddr,
    metrics: &[&dyn crate::metric::Metric],
) -> Result<Paths, SnapshotError> {
    run_suite_qualified(cfg, gateway_addr, metrics, qualify_box, std::thread::sleep)
}

/// `run_suite_with` with the box qualification and its retry pause injected, so a test can drive
/// the qualification gate through the whole suite without a real c=32 window or a 5 s sleep. (Under
/// `cargo test` the load generator's child is the test binary, so a real qualification window never
/// measures and `qualify::judge` reads that as a Fail.)
fn run_suite_qualified(
    cfg: &SuiteConfig,
    gateway_addr: SocketAddr,
    metrics: &[&dyn crate::metric::Metric],
    mut qualify: impl FnMut(&SuiteConfig, &[f64]) -> serde_json::Value,
    pause: impl FnMut(Duration),
) -> Result<Paths, SnapshotError> {
    // A HEADER THIS MANIFEST DECLARES THAT THE RIG ALREADY SENDS ITSELF, said once per gateway
    // before anything is measured.
    //
    // Ledger RIG-12's remainder. `run::headers_for` used to emit both copies, and HTTP does not
    // define which of two same-named headers a server honours - so a gateway authenticated as
    // somebody and published a clean number for a request whose credential nobody could name. The
    // wire is unambiguous now (the rig's copy wins, the manifest's is dropped), and this is the
    // other half of that fix: a precedence rule nobody is told about is the same silence as the
    // ambiguity it replaced.
    //
    // Here rather than in `Manifest::problems`, which is the "this gateway is misconfigured" gate a
    // real entrant must pass clean. This is not a setup mistake that breaks a launch: today
    // `gateways/litellm-rust/definition.json` declares `x-api-key: {GW_AUTH}` and `anthropic-version`
    // for every dialect, and the anthropic one sends both itself. Once per gateway, not once per cell,
    // because a note repeated 36 times is a note nobody reads.
    for note in cfg.manifest.rig_owned_headers_declared() {
        eprintln!("[manifest] {}: {note}", cfg.manifest.name);
    }
    let rc = RunConfig {
        gateway_addr,
        mock_addr: cfg.mock_addr,
        model: cfg.manifest.model.clone(),
        // Refused like the headers below: an unresolved name would be sent as it is written, and the
        // whole column published as the gateway's failure.
        egress_models: cfg
            .manifest
            .egress_models_for(&cfg.gw_cores, cfg.mock_addr.port(), &cfg.gw_dir)
            .map_err(|e| crate::snapshot::SnapshotError::UnresolvableHeader {
                detail: format!("egress_models: {e}"),
            })?,
        auth: cfg.manifest.auth.clone(),
        dialects: cfg.dialects.clone(),
        sweep_duration_s: cfg.sweep_duration_s,
        probe_timeout: Duration::from_secs(10),
        load_cores: cfg.load_cores.clone(),
        gw_cores: cfg.gw_cores.clone(),
        // How to put this gateway back at rest, so the memory group can read an idle that is
        // actually idle. Built from the SAME manifest declaration the initial launch used, so a
        // restart cannot differ from the launch it is repeating. `None` for a manifest that declares
        // no launch: the harness does not own that gateway's lifetime and must not bounce it.
        declared_path: cfg.manifest.path.clone(),
        cell_paths: cfg
            .manifest
            .cell_paths_for(&cfg.gw_cores, cfg.mock_addr.port(), &cfg.gw_dir),
        matrix: cfg.manifest.matrix.clone(),
        matrix_note: cfg.manifest.matrix_note.clone(),
        inbound_note: cfg.manifest.inbound_note.clone(),
        untestable_cells: cfg.manifest.untestable.clone(),
        untestable_note: cfg.manifest.untestable_note.clone(),
        relaunch: cfg
            .manifest
            .launch_spec(
                &cfg.gw_cores,
                cfg.mock_addr.port(),
                &cfg.gw_dir,
                Duration::from_secs(60),
                Duration::from_secs(2),
            )
            .and_then(|r| r.ok())
            // A RESTART RELAUNCHES; IT DOES NOT REBUILD. The source build ran once, before the first
            // launch and before the catch-all DNS took the box off the internet (`egress.rs`), and a
            // rebuild of the same pinned commit produces the same binary - but under the catch-all
            // DNS its `git fetch`/`apt-get` would fail and take the restart, and the rest of the
            // grid, with it.
            .map(|mut spec| {
                spec.pre_launch = None;
                spec
            }),
        relaunch_companions: cfg
            .manifest
            .companion_specs(&cfg.gw_cores, cfg.mock_addr.port(), &cfg.gw_dir)
            .unwrap_or_default(),
        // Replayed on every restart: a docker stop destroys the writable layer, and with it any
        // configuration these commands wrote (one-api's channels and quota live in an in-container
        // database). See `RunConfig::relaunch_commands`.
        relaunch_commands: cfg.manifest.commands.clone(),
        // The launcher `restart_to_rest` reuses across every cell this run measures, so a native
        // child it spawns is still reachable - and reapable - the next time this same gateway is
        // put back at rest.
        relaunch_launcher: Default::default(),
        companion_runtimes: cfg.manifest.companion_runtimes(),
        // The gateway's own headers, resolved once for the run. A column whose headers cannot be
        // resolved gets NONE rather than a partial set: sending half a routing header selects the
        // wrong upstream and publishes a number for a pairing that was never driven.
        // REFUSED, NOT DEFAULTED. This was `.unwrap_or_default()`, which turned an unresolvable
        // header into an EMPTY header set and measured the whole run without it. The comment above
        // justifies "NONE rather than a partial set" - and that reasoning is sound for a partial set -
        // but it does not cover resolution failing outright, which is what the default silently did.
        //
        // The consequence was the worst this harness can produce: a gateway whose auth header failed
        // to resolve serves nothing, every cell records `served: false`, and the board publishes that
        // the GATEWAY does not work when the harness dropped its credentials. `otb run` calls only
        // `manifest.validate()`, which checks headers for shell-style `$` and never exercises `{...}`
        // substitution, so an unknown placeholder passes the gate and arrives here.
        static_headers: cfg
            .manifest
            .headers_for("", &cfg.gw_cores, cfg.mock_addr.port(), &cfg.gw_dir)
            .map_err(|e| crate::snapshot::SnapshotError::UnresolvableHeader {
                detail: e.to_string(),
            })?,
        // THE SAME REFUSAL AS `static_headers` ABOVE, because this is the same defect one lane over.
        //
        // `static_headers` was changed from `unwrap_or_default()` to `?` so an unresolvable header
        // stops the run instead of measuring without it. This sibling still swallowed the identical
        // error with `.ok()?` - and inside a `filter_map`, which is WORSE than the empty-set failure it
        // was fixed for: the dialect is DROPPED from the map entirely, `run.rs`'s
        // `cfg.egress_headers.get(egress)` finds nothing, and every cell on that egress runs with no
        // routing or auth header at all. Each records `served: false`, and the board publishes that the
        // GATEWAY does not serve that dialect when the harness dropped its headers.
        //
        // Collected into a Result so the first failure propagates with its manifest error, rather than
        // filtered - a per-dialect resolution failure is a manifest defect, not a dialect this gateway
        // declines to serve, and those two must never look alike.
        egress_headers: cfg
            .dialects
            .iter()
            .map(|d| {
                let mut h = cfg
                    .manifest
                    .headers_for(d.as_str(), &cfg.gw_cores, cfg.mock_addr.port(), &cfg.gw_dir)
                    .map_err(|e| crate::snapshot::SnapshotError::UnresolvableHeader {
                        detail: format!("egress {}: {e}", d.as_str()),
                    })?;
                // headers_for prepends the always-on set; the run config carries those separately, so
                // strip them here rather than sending each one twice.
                // Same refusal again: this resolves the always-on set purely to subtract it, but a
                // failure here would silently leave the duplicates in (or, with the old `.ok()?`, drop
                // the dialect) rather than saying the manifest cannot be resolved.
                let statics = cfg
                    .manifest
                    .headers_for("", &cfg.gw_cores, cfg.mock_addr.port(), &cfg.gw_dir)
                    .map_err(|e| crate::snapshot::SnapshotError::UnresolvableHeader {
                        detail: e.to_string(),
                    })?;
                h.retain(|x| !statics.contains(x));
                Ok((d.as_str().to_string(), h))
            })
            .collect::<Result<_, crate::snapshot::SnapshotError>>()?,
        runtime: cfg.manifest.runtime.clone(),
    };

    // THE MOCK IS PUT BACK IN ITS MEASURING STATE BEFORE ANYTHING IS MEASURED.
    //
    // The mock's recorder is a per-request lock in the one process whose throughput is the reference
    // every gateway's number is judged against, so it must be off for every load window and on only
    // for the single re-verification request per cell. `reverify_cell` already holds that invariant
    // per cell, but the box-qualification window below runs BEFORE the first cell - and a box that
    // boots the mock with MOCK_RECORD=1 would take that one window, the one whose rate becomes this
    // box's rolling baseline, against a recording mock while every window after it runs against a
    // quiet one.
    if let Some(why) = crate::reverify::quiesce_recorder(&rc) {
        eprintln!("suite: the mock's recorder could not be quiesced before the run: {why}");
    }

    // THE BOX IS QUALIFIED BEFORE THE GRID, not after. The verdict is about the machine every
    // number below is measured on, so taking it afterwards would judge a box using a reading taken
    // once the run had already finished loading it.
    //
    // A FAIL CONFIRMED BY ONE RETRY REFUSES THE GATEWAY before anything is measured: no snapshot is
    // written, so the board keeps whatever it already had for this gateway.
    let history = qualify_history(Path::new(&cfg.results_dir));
    let box_qualify = qualify_box_with_retry(|| qualify(cfg, &history), pause)?;

    let mut upstreams: HashMap<String, Upstream> = HashMap::new();
    let mut any_served = false;
    let mut last_egress: Option<String> = None;
    let mut written: Option<Paths> = None;

    // WRITTEN INCREMENTALLY, after every egress column, not held in memory and written once at the
    // end: these runs take hours on a box with a hard self-termination timer, so a run interrupted
    // partway through must not lose every cell it already measured. Partial progress that survives
    // is worth more than a complete result that might not arrive.
    //
    // A PROMOTE-GUARD TRIP ON ONE OF THESE CHECKPOINTS IS NOT THE SAME EVENT AS ON THE FINAL WRITE.
    // Every checkpoint before the last is, by construction, thinner than the finished run it is
    // partway through, so tripping the guard against a fuller prior snapshot already on disk is
    // expected mid-run, not a sign the run went bad. Propagating it with `?` used to abort this whole
    // function - discarding every cell already measured for the rest of the grid and never reaching
    // the final flush that would have carried the complete run. So a checkpoint trip is logged and
    // skipped; only the FINAL flush below, once every column has been measured, may make the guard's
    // refusal fatal.
    // STREAMED, so the checkpoint above is a checkpoint. This was `for result in run_grid_with(...)`,
    // which returns a Vec: the whole grid had to finish before the loop began, so the per-column
    // flush - and the promise in the comment above it - could never fire on an interrupted run.
    // Busbar measured 16 of 36 cells over four hours and not one of them reached disk.
    run::run_grid_streaming(&rc, cfg.min_conc, cfg.max_conc, metrics, &mut |result| {
        let id = &result.outcome.id;
        let ing = id.ingress.clone();
        let eg = id.egress.clone();

        if last_egress.as_deref() != Some(eg.as_str()) {
            if let Some(finished_egress) = &last_egress {
                match flush(cfg, &upstreams, any_served, Some(box_qualify.clone())) {
                    Ok(paths) => written = Some(paths),
                    Err(SnapshotError::PromoteGuard {
                        existing_served,
                        incoming_served,
                        lost,
                    }) => {
                        eprintln!(
                            "suite: checkpoint after egress column {finished_egress} not written yet \
                             ({incoming_served} served so far vs {existing_served} on disk, {} of \
                             those not served again yet) - continuing to measure the rest of the grid",
                            lost.len()
                        );
                    }
                    // A CHECKPOINT THAT FAILS TO WRITE MUST NOT DISCARD THE CELLS STILL TO COME.
                    // This used to `return Err`, abandoning the rest of the grid over a write that
                    // the FINAL flush is about to attempt again anyway - the same reasoning the
                    // promote-guard arm above already applies, arriving by a different error. The
                    // failure is remembered, not swallowed: if the final write also fails, that is
                    // the error the run reports, and if it succeeds the run really is fine and this
                    // was transient. Either way, hours of measurement are not thrown away over a
                    // mid-run disk hiccup.
                    Err(e) => {
                        eprintln!(
                            "suite: checkpoint after egress column {finished_egress} failed to \
                             write ({e}) - continuing to measure; the final write decides the run"
                        );
                    }
                }
            }
            last_egress = Some(eg.clone());
        }

        // THE EVIDENCE FOR THE VERDICT, not just the verdict: `status` and `body_snippet` are
        // recorded on every cell, so an artifact can say what the gateway actually answered instead
        // of just "does not serve" 36 times over. Otherwise a whole field declining for one
        // rig-side reason looks exactly like a field of gateways that support nothing.
        let (served, reason, status, snippet) = match &result.outcome.served {
            Served::Yes => (RecServed::Bool(true), None, String::new(), String::new()),
            Served::No(v, ev) => (
                RecServed::Status(v.token().to_string()),
                Some(v.token().to_string()),
                ev.status.to_string(),
                ev.body_snippet.clone(),
            ),
            // A rig limit is NOT the gateway refusing. It keeps its own label all the way out.
            Served::Untestable(r) => {
                (RecServed::Status("untestable".into()), Some(r.clone()), String::new(), String::new())
            }
            // Outside the manifest's own declared capability grid: never probed, so there is no
            // status/body evidence to carry - the note IS the evidence here.
            Served::NotConfigurable(r) => {
                (RecServed::Status("not_configurable".into()), Some(r.clone()), String::new(), String::new())
            }
            // The gateway refused a credential we cannot legitimately produce. The evidence travels
            // because a reader has to be able to see it was an auth refusal and not a capability
            // answer, and the label stays distinct from `failed` so the board never renders it red.
            Served::UnprobedAuth(ev) => (
                RecServed::Status("unprobed_auth".into()),
                Some(format!(
                    "this dialect's real clients sign their requests and the harness does not forge \
                     signatures, so its {} is a refusal of our credential rather than an answer about \
                     the pairing",
                    ev.status
                )),
                ev.status.to_string(),
                ev.body_snippet.clone(),
            ),
        };
        if matches!(served, RecServed::Bool(true)) {
            any_served = true;
        }

        let (perf, stream, perf_dropped) = assemble_cell_measurements(cfg, &result, &ing, &eg);

        let cell = Cell {
            perf_dropped,
            served,
            reason,
            // THE PATH THIS CELL WAS ACTUALLY DRIVEN AT, not the dialect's standard one recomputed
            // after the fact. A cell measured on a provider-pinned route and a cell measured on the
            // unified route are different measurements, and the artifact has to say which it was or
            // the board presents them as the same number.
            path: ing
                .parse::<Dialect>()
                .map(|d| run::path_for(&rc, d, &eg))
                .unwrap_or_default(),
            status,
            body_snippet: snippet,
            // A FAILED RE-VERIFICATION MUST BE VISIBLE WITHOUT OPENING THE PERF BLOCK. `verdict_note`
            // is the per-cell evidence string every consumer already reads, so a cell that answered
            // 200 without translating says so where "does this gateway serve this pairing" is
            // answered, not only in a field a reader has to know to look for.
            verdict_note: match (result.reverify.verified, &result.reverify.note) {
                (Some(false), Some(note)) => format!("egress not re-verified: {note}"),
                _ => result.outcome.note.clone().unwrap_or_default(),
            },
            perf,
            /* MEMORY IS WITHHELD ON A REFUTED CELL TOO. `withhold_if_refuted` took only perf and
            stream, and memory was built independently right here - so a cell PROVEN to have
            forwarded the ingress request rather than translating it published every perf and
            stream number as `not_served` with evidence, and its `peak_rss_mib` untouched beside
            them. `withhold_refuted_perf`'s own rule is "CPU burned serving a wire that is not
            this pairing is not this pairing's cost", and RSS is that rule verbatim: the load
            window drove this cell's path/model/headers, which re-verification just proved is not
            this pairing.

            It reached the board, too: `site/gen-data.mjs` reads memory solely from the per-cell
            window, gates only on `cell.served === true` - still true for a refuted cell - and
            never looks at `perf_dropped`. */
            memory: result
                .metrics
                .as_ref()
                .map(|m| cell_memory(m, result.series.as_ref()))
                .map(
                    |mem| match (result.reverify.verified, &result.reverify.note) {
                        (Some(false), note) => withhold_refuted_memory(
                            mem,
                            note.as_deref()
                                .unwrap_or("no evidence was recorded with the refutation"),
                        ),
                        _ => mem,
                    },
                ),
            stream,
            // What this cell COST, per metric group. Owned strings because the record is
            // deserialisable and a &'static str key cannot come back off disk.
            timings_s: result
                .timings_s
                .as_ref()
                .map(|t| t.iter().map(|(k, v)| ((*k).to_string(), *v)).collect()),
            upstream_transport: result.upstream_transport.map(str::to_string),
            ..Default::default()
        };

        // Read before `entry` takes ownership of the key.
        let configurable = cfg.manifest.egress.iter().any(|e| e == &eg);
        let cell_served = matches!(cell.served, RecServed::Bool(true));
        record_upstream_cell(&mut upstreams, eg, ing, configurable, cell_served, cell);
    });

    // The final write always happens, so a grid with a single egress column is not lost.
    let _ = written;
    flush(cfg, &upstreams, any_served, Some(box_qualify))
}

/// File one cell under its egress column, creating the column on its first cell.
///
/// `configurable` is whether this gateway can be POINTED at this upstream at all, which is exactly
/// what the manifest's `egress` list declares, so it is read from there rather than hardcoded.
///
/// `served` is OBSERVED, not assumed: the column came up if at least one cell was served through
/// it. It used to be a constant `true` for every column with a row, including columns whose every
/// cell was untestable, refused or failed - and `lib/promote_guard.py` reads
/// `upstreams.<egress>.served` as "this matrix served something", so the constant made a column
/// that served nothing look served.
fn record_upstream_cell(
    upstreams: &mut HashMap<String, Upstream>,
    egress: String,
    ingress: String,
    configurable: bool,
    cell_served: bool,
    cell: Cell,
) {
    let upstream = upstreams.entry(egress).or_insert_with(|| Upstream {
        configurable,
        served: false,
        ..Default::default()
    });
    upstream.served |= cell_served;
    upstream.cells.insert(ingress, cell);
}

/// Build a cell's perf and stream blocks and apply the refutation withholding to BOTH, as one step.
///
/// Extracted from `run_suite_with` so the composition is drivable. `withhold_if_refuted` had thorough
/// tests, but nothing tested that it was CALLED: the whole block lived inline in a function that needs
/// a gateway, a mock and a socket to reach, so deleting the call left every test green while a cell
/// whose egress was PROVEN MISROUTED published its numbers as an unqualified translation claim. A
/// guard that cannot be shown to run is not a guard, which is the defect class this codebase treats as
/// its worst, so the guard and its invocation now live behind one pure function a test can drive.
fn assemble_cell_measurements(
    cfg: &SuiteConfig,
    result: &crate::run::CellResult,
    ing: &str,
    eg: &str,
) -> (
    Option<crate::record::CellPerf>,
    Option<crate::record::CellStream>,
    Option<String>,
) {
    let perf = match (&result.metrics, ing.parse::<Dialect>()) {
        (Some(m), Ok(d)) => {
            let mut p = judge_cell(cfg, d, m).perf;
            // THE RUNGS THE SEARCH WALKED. Published whatever the verdict: when the peak is
            // suppressed as rig-bound, or absent because the search never found a turnover, the
            // sweep is the only thing that explains WHY, and a bare null with no points beside
            // it is unreviewable.
            if let Some(series) = result.series.as_ref() {
                // THE PUBLISHED THROUGHPUT ANSWER. One reading per declared tail-latency bound, off
                // the same rungs `sweep_max_proxy` below carries - so a reader can re-derive every
                // reading from the sweep rather than taking the frontier on trust.
                p.frontier = series.frontier.clone();
                p.sweep_max_proxy = series.sweep.clone();
            }
            // THE ANTI-FALSE-POSITIVE GUARD, published beside the numbers it qualifies. A cell
            // whose egress dialect was NOT PROVEN (`None`) still carries its measurements - they
            // are real observations of what the gateway did - but it can no longer be read as an
            // unqualified translation claim, because the flag beside them says so and the note
            // names what the mock actually received instead. See `reverify.rs` for why `None`
            // (diagonal cell, recording off, mock unreachable) is a first-class third answer
            // rather than a failure. A `Some(false)` - proof of a MISROUTE - is handled below;
            // that one does not get to publish numbers at all.
            p.egress_reverified = result.reverify.verified;
            p.reverify_note = result.reverify.note.clone();
            Some(p)
        }
        _ => None,
    };

    let stream = match (&result.metrics, ing.parse::<Dialect>()) {
        (Some(m), Ok(d)) => Some(cell_stream(cfg, d, m, result.series.as_ref())),
        _ => None,
    };

    withhold_if_refuted(&result.reverify, perf, stream, ing, eg)
}

/// A REFUTED RE-VERIFICATION WITHHOLDS THE NUMBERS, IT DOES NOT MERELY ANNOTATE THEM.
///
/// `Some(false)` is leg 3 PROVING the request did not reach the mock as this cell's egress dialect
/// (`reverify.rs`): either the gateway forwarded the ingress bytes verbatim or it emitted some third
/// dialect. Every perf and stream number on the cell was then taken over that same wrong wire, so
/// publishing them under `<ingress>-><egress>` states a translation throughput for a translation that
/// did not happen - the exact false positive the guard exists to prevent, arriving through the
/// numbers instead of through `served`.
///
/// `perf_dropped` was documented as the mechanism for precisely this and no writer ever set it, so a
/// refutation published the refuted figures untouched with a note beside them. THE EVIDENCE ALL
/// STAYS: `verdict_note` still names the refutation, `egress_reverified` still reads `false`,
/// `reverify_note` still says what the mock actually received. What goes is the numbers, and
/// `perf_dropped` says so in one string a consumer can branch on.
///
/// `None` (not checked: a diagonal cell, a mock that was not recording, a mock we could not reach)
/// and `Some(true)` both leave the blocks alone. Only PROOF of a misroute withholds; suspicion does
/// not, or every unrecordable run would silently stop publishing.
///
/// Pure, and separate from the grid loop, because this is the one branch in the suite that decides
/// whether a measured number reaches the board at all, and the loop around it cannot be driven to a
/// refutation from a fixture where one loopback server plays both the gateway and the mock.
fn withhold_if_refuted(
    reverify: &crate::reverify::Reverified,
    perf: Option<CellPerf>,
    stream: Option<crate::record::CellStream>,
    ingress: &str,
    egress: &str,
) -> (
    Option<CellPerf>,
    Option<crate::record::CellStream>,
    Option<String>,
) {
    if reverify.verified != Some(false) {
        return (perf, stream, None);
    }
    let why = reverify
        .note
        .clone()
        .unwrap_or_else(|| "no evidence was recorded with the refutation".to_string());
    (
        perf.map(|p| withhold_refuted_perf(p, &why)),
        stream.map(|s| withhold_refuted_stream(s, &why)),
        Some(format!(
            "perf and stream withheld: re-verification proved this cell's request did not reach the \
             mock as {egress}, so every number taken here belongs to a wire that is not \
             {ingress}>{egress}: {why}"
        )),
    )
}

/// Strip a refuted cell's measurements, keeping the block and the evidence that refuted it.
///
/// The block is kept rather than dropped to `None` because `egress_reverified` and `reverify_note`
/// live in it, and they are the finding: a cell with no perf block at all cannot say WHY it has no
/// numbers, which is how a refutation would come to look like a cell that was never measured.
///
/// `NotServed` is the reason on every field, and it is the honest one out of the vocabulary: the
/// refutation is a statement about the GATEWAY (it did not serve this pairing - it answered by
/// speaking some other dialect upstream), not about the rig and not about a search that ran out of
/// room. The detail carries the mock's own evidence so the null is never bare.
///
/// The sweeps go too. They are rps against concurrency on the same misrouted wire, and a rung is as
/// much a published number as the ceiling drawn from it.
fn withhold_refuted_perf(p: CellPerf, why: &str) -> CellPerf {
    let detail = format!(
        "withheld: re-verification proved the request did not reach the mock as this cell's egress \
         dialect, so this number was taken over a wire that is not this pairing: {why}"
    );
    let withheld = || Measurement::absent_because(Absent::NotServed, detail.clone());
    // The same withholding for the f64-typed fields; one detail string, two element types.
    let withheld_f =
        || -> Measurement<f64> { Measurement::absent_because(Absent::NotServed, detail.clone()) };
    CellPerf {
        added_latency_p50_us: withheld(),
        added_latency_p99_us: withheld(),
        gateway_c1_p99_us: withheld(),
        direct_c1_p99_us: withheld(),
        gateway_c1_samples: withheld(),
        direct_c1_samples: withheld(),
        // THE COST GOES TOO, for exactly the reason the latency legs do: CPU burned serving a wire
        // that is not this pairing is not this pairing's cost. Withholding the rate while publishing
        // what it cost would leave a cost-per-request for a request the cell never served.
        cpu_us_per_request: withheld_f(),
        rps_per_cpu_second: withheld_f(),
        cost_window_conc: withheld(),
        cost_window_ok: withheld_f(),
        cost_window_rps: withheld_f(),
        cost_core_utilisation: withheld_f(),
        cost_threads: withheld_f(),
        cost_nonvol_ctxt_per_request: withheld_f(),
        cost_majflt: withheld_f(),
        // THE FRONTIER GOES TOO, for the reason the sweeps do: every reading in it is rps against
        // concurrency measured over a wire that is not this pairing, and a reading is as much a
        // published number as a ceiling drawn from it.
        frontier: Vec::new(),
        sweep_max_proxy: Vec::new(),
        // THE EVIDENCE, kept verbatim: this is the whole reason the block survives.
        egress_reverified: p.egress_reverified,
        reverify_note: p.reverify_note,
        // A sample-count note about legs that measured the wrong wire would describe the weight of a
        // number nobody is publishing.
        c1_note: None,
    }
}

/// Every measured field of a refuted cell's memory window, withheld with the reason - same rule and
/// same wording as `withhold_refuted_perf`, applied to the resource the load window consumed.
///
/// The series are cleared as well as the scalars: a curve drawn from a window served over the wrong
/// wire is the same false claim as a number taken from it, and the board draws whatever it is given.
fn withhold_refuted_memory(m: crate::record::CellMemory, why: &str) -> crate::record::CellMemory {
    let detail = format!(
        "withheld: re-verification proved the request did not reach the mock as this cell's egress \
         dialect, so this window measured a wire that is not this pairing: {why}"
    );
    fn withheld<T>(detail: &str) -> Measurement<T> {
        Measurement::absent_because(Absent::NotServed, detail.to_string())
    }
    crate::record::CellMemory {
        idle_rss_mib: withheld(&detail),
        steady_state_rss_mib: withheld(&detail),
        recovered_rss_mib: withheld(&detail),
        peak_rss_mib: withheld(&detail),
        peak_rss_hwm_mib: withheld(&detail),
        time_to_plateau_s: withheld(&detail),
        growth_rate_mib_per_min: withheld(&detail),
        plateaued: withheld(&detail),
        load_s: withheld(&detail),
        shape: withheld(&detail),
        idle_shape: withheld(&detail),
        idle_static: withheld(&detail),
        idle_growth_rate_mib_per_min: withheld(&detail),
        rss_series: Vec::new(),
        idle_rss_series: Vec::new(),
        ..m
    }
}

/// The streaming half of the same withholding, and it exists because the block used to be DROPPED.
///
/// `withhold_if_refuted` set `stream` to `None` while keeping the perf block, which contradicts the
/// reasoning on `withhold_refuted_perf`: a cell with no block at all cannot say WHY it has no numbers,
/// so a refuted stream read as a cell that was never probed rather than one whose numbers were
/// withheld. The evidence went with it - `stream_served`, the reason, the prose and the rungs all
/// vanished, leaving `perf_dropped`'s sentence as the only thing that said otherwise, and that is prose.
///
/// Same rule as the perf half, for the same reason: `NotServed` on every measurement (the refutation
/// is a statement about the GATEWAY - it answered by speaking some other dialect upstream), the
/// mock's own evidence as the detail so no null is bare, and the sweeps dropped because a rung
/// measured on a misrouted wire is as much a published number as the ceiling drawn from it.
fn withhold_refuted_stream(s: crate::record::CellStream, why: &str) -> crate::record::CellStream {
    let detail = format!(
        "withheld: re-verification proved the request did not reach the mock as this cell's egress \
         dialect, so this number was taken over a wire that is not this pairing: {why}"
    );
    // A generic fn rather than a closure: this block mixes `Measurement<i64>` (the percentiles, the
    // concurrencies) with `Measurement<f64>` (the rates), and a closure would fix itself to whichever
    // it saw first.
    fn withheld<T>(detail: &str) -> Measurement<T> {
        Measurement::absent_because(Absent::NotServed, detail.to_string())
    }
    crate::record::CellStream {
        added_ttft_p50_us: withheld(&detail),
        added_ttft_p99_us: withheld(&detail),
        // The counts are withheld with the percentiles they weigh: publishing a sample count beside a
        // withheld number would describe the weight of a figure this cell is refusing to state.
        ttft_gw_samples: withheld(&detail),
        ttft_direct_samples: withheld(&detail),
        gap_gw_samples: withheld(&detail),
        gap_direct_samples: withheld(&detail),
        added_gap_p50_us: withheld(&detail),
        added_gap_p99_us: withheld(&detail),
        streams_sustained: withheld(&detail),
        streams_sustained_fps: withheld(&detail),
        streams_sustained_mock_ceiling: None,
        streams_sustained_headroom: None,
        sweep_streams: Vec::new(),
        // A note about how many frames the c=1 legs read would describe the weight of a number
        // nobody is publishing, exactly as the perf half's sample-count note would.
        stream_c1_note: None,
        // THE EVIDENCE, kept verbatim: whether it streamed at all, and why it says what it says.
        // This is the whole reason the block survives rather than becoming a None.
        stream_served: s.stream_served,
        reason: s.reason,
        stream_error: s.stream_error,
    }
}

/// What the harness actually launched, as the artifact's `build` string.
///
/// Read back off the resolved LaunchSpec rather than off the manifest text, so it names the image
/// that was really started after placeholder substitution, not the template that described it.
fn gateway_build(cfg: &SuiteConfig) -> Option<String> {
    let spec = cfg
        .manifest
        .launch_spec(
            &cfg.gw_cores,
            cfg.mock_addr.port(),
            &cfg.gw_dir,
            Duration::from_secs(60),
            Duration::from_secs(2),
        )?
        .ok()?;
    match &spec.kind {
        crate::launch::LaunchKind::Docker { image, .. } => Some(image.clone()),
        // A gateway built from source on the box has no image to name. Its identity is the runtime
        // the manifest declares, which is at least the thing the memory reader and the stop path
        // agree on, rather than a version string invented here.
        _ => Some(spec.runtime.identity().to_string()),
    }
}

/// THE CONFIG THE GATEWAY ACTUALLY RAN FROM, captured into the same artifact as the numbers.
///
/// `ResultSnapshot.config` existed, was serialized, was read by `gen-data.mjs` as its FIRST choice of
/// config source, and nothing ever filled it: the field fell through to `Default`, so every gateway
/// on the board published `config: {files: {}}` and every drawer read "Config: not published".
///
/// That is not cosmetic. The config is the evidence for the claim the whole board rests on - that
/// each gateway was measured as it ships, not as we tuned it. Without it a reader is asked to take
/// that on trust, which is the one thing this project refuses to ask.
///
/// Read at flush time from the gateway's own directory, so what lands in the artifact is the text
/// the process was actually started with rather than a template re-rendered later - the exact class
/// of bug this field's own doc comment describes ("a chart read against a config that was since
/// overwritten on disk"). A file that cannot be read is skipped rather than failing the run: a
/// finished measurement must not be discarded over its own provenance, and an absent config still
/// renders honestly as "not published".
fn rendered_config(cfg: &SuiteConfig) -> crate::record::ConfigFiles {
    let mut files = std::collections::HashMap::new();
    for f in &cfg.manifest.config_files {
        let path = cfg.gw_dir.join(&f.output);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                files.insert(f.output.clone(), text);
            }
            Err(e) => eprintln!(
                "suite: config {} could not be read for the artifact ({e}) - the run stands, but \
                 this gateway publishes no config",
                path.display()
            ),
        }
    }
    crate::record::ConfigFiles { files }
}

/// A kernel tunable read from /proc/sys, or None when the file is missing (non-Linux), unreadable,
/// or not a number. Never a 0 standing in for "could not read".
fn proc_sys_u64(path: &str) -> Option<u64> {
    parse_proc_sys_u64(&std::fs::read_to_string(path).ok()?)
}

fn parse_proc_sys_u64(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// The build receipt a source-built gateway's build script left in its directory, verbatim.
///
/// `None` when there is none (image gateways, older build scripts). A receipt that exists but
/// cannot be read or is not JSON is recorded as an explicit `{"error": ...}` object: the finished
/// measurement must not be discarded over its own provenance, and the gap must not be silent.
fn built_gateway_provenance(dir: &Path) -> Option<serde_json::Value> {
    let path = dir.join(".build-provenance.json");
    let why = match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(v) => return Some(v),
            Err(e) => format!("{} is not valid JSON: {e}", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => format!("{} could not be read: {e}", path.display()),
    };
    eprintln!("suite: gateway build provenance unusable: {why}");
    Some(serde_json::json!({ "error": why }))
}

/// Build the record from what has been measured so far and write it.
fn flush(
    cfg: &SuiteConfig,
    upstreams: &HashMap<String, Upstream>,
    any_served: bool,
    box_qualify: Option<serde_json::Value>,
) -> Result<Paths, SnapshotError> {
    // The rig block exists if ANY part of it does: box_qualify, the engine stamp and the mock
    // provenance are independent facts about the instrument, so keying the whole block off just one
    // of them (box_qualify) would let a run with no qualification file drop the engine commit too.
    let rig = (box_qualify.is_some() || cfg.engine_stamp.is_some() || cfg.rig_mock.is_some()).then(
        || crate::record::RigProvenance {
            arch: Some(cfg.arch.clone()),
            engine: cfg.engine_stamp.clone(),
            release_url: cfg.rig_release_url.clone(),
            mock: cfg.rig_mock.clone(),
            // The load generator is this engine's own `loadgen` subcommand, so rig.engine names it.
            ugen: None,
            box_qualify,
            somaxconn: proc_sys_u64("/proc/sys/net/core/somaxconn"),
            tcp_max_syn_backlog: proc_sys_u64("/proc/sys/net/ipv4/tcp_max_syn_backlog"),
        },
    );
    // Resolved once and used at BOTH levels. `gateway_build` re-resolves the manifest's launch spec,
    // and the matrix must name the same build the root does or the two levels of one artifact would
    // disagree about what was measured.
    let build =
        gateway_build(cfg).unwrap_or_else(|| format!("otb-engine {}", env!("CARGO_PKG_VERSION")));
    let snap = ResultSnapshot {
        schema_version: 1,
        gateway_provenance: built_gateway_provenance(&cfg.gw_dir),
        definitions: metric_definitions(),
        config: rendered_config(cfg),
        gateway: cfg.manifest.name.clone(),
        // WHAT WAS MEASURED, not what measured it: the engine identifies itself in rig.engine,
        // where it belongs, so this field must be the gateway's own build string, not the engine's,
        // or every gateway's artifact would claim the same build and a reader could not tell which
        // image produced a number. Falls back to the engine string only when the manifest declares
        // no launch, i.e. when the harness did not start the thing it measured and genuinely does
        // not know its build.
        build: build.clone(),
        measured_at: cfg.measured_at.clone(),
        arch: Some(cfg.arch.clone()),
        hardware: cfg.hardware.clone(),
        rig: rig.clone(),
        matrix: Matrix {
            gateway: cfg.manifest.name.clone(),
            // The schema `record.rs` describes.
            matrix_version: Some(2),
            served: any_served,
            // WHICH PHASES THIS RUN WAS TOLD TO MEASURE. The consumer reads these to detect a
            // degraded run and refuses to publish one over a complete one, so an inaccurate flag
            // here is a claim about the run itself. All three phases are in `metric::METRICS` and
            // every served cell goes through all of them, so all three are on. Leaving them to
            // `..Default::default()` published `cell_stream: false` on every snapshot the engine has
            // ever written - the run declaring it had not measured streaming while carrying a full
            // streaming block on every cell.
            cell_perf_sweep: true,
            cell_stream: true,
            cell_memory: Some(true),
            upstreams: upstreams.clone(),
            // Mirrored onto the matrix as well as the snapshot root: record.rs carries the field in
            // both places, and a reader that finds it in one and not the other cannot tell which is
            // authoritative.
            rig,
            // THE SAME REASONING, FOR THE SAME REASON, one level down. The root's hardware/arch/build
            // were filled and the matrix's were left at Default, so the block that holds every number
            // could not say what machine or build produced them: exactly the "hardware: null" episode
            // the root's own field comment records, repeating inside the block a reader exports and
            // diffs on its own. There is nothing to derive here - the values are already in hand.
            build,
            arch: Some(cfg.arch.clone()),
            hardware: cfg.hardware.clone(),
            measured_at: cfg.measured_at.clone(),
            ..Default::default()
        },
        ..Default::default()
    };

    snapshot::write_snapshot(Path::new(&cfg.results_dir), &snap)
}

#[cfg(test)]
mod tests {
    // /proc/sys values end in a newline; anything that is not a number reads as unknown, and a
    // missing file (macOS) is unknown too, never 0.
    #[test]
    fn a_proc_sys_tunable_parses_trimmed_and_is_none_when_unreadable() {
        assert_eq!(super::parse_proc_sys_u64("65535\n"), Some(65535));
        assert_eq!(super::parse_proc_sys_u64(""), None);
        assert_eq!(super::parse_proc_sys_u64("abc\n"), None);
        assert_eq!(super::proc_sys_u64("/nonexistent/otb/somaxconn"), None);
    }

    // A DEFINITION THAT DRIFTS FROM THE CODE IS WORSE THAN NO DEFINITION.
    //
    // The retired throughput gate is the case: every surface said "p99 < 1 s" while the engine enforced
    // 20 ms - a bar 96% of the 1632 recorded rungs pass, against 57% for the real one - so a reader
    // reasoning carefully about our numbers reasoned about a test we never ran. This asserts the
    // published text is generated FROM the constants, by checking it says what those constants
    // currently say. Change a constant without regenerating and this fails.
    #[test]
    fn the_cost_definition_names_the_concurrency_that_was_actually_used() {
        // GENERATED FROM THE CONSTANT, not retyped beside it. The whole value of the cost column is
        // that every gateway was measured at the SAME concurrency; a definition naming a different
        // number than the code used would describe a comparison that never happened, and is exactly
        // the drift this file's definitions exist to make impossible.
        let d = super::metric_definitions();
        let c = d.get("perf.cost").expect("cost has a definition");
        assert!(
            c.contains(&format!("c={}", crate::metric::COST_WINDOW_CONCURRENCY)),
            "the cost definition must name the concurrency the window ran at"
        );
        // It must also state the two refusals, because a reader who does not know a failed window
        // publishes NO cost will read an absent cell as a missing measurement rather than a refusal.
        assert!(
            c.contains("failure"),
            "must state that a failed window publishes no cost"
        );
        assert!(c.contains("SWAPPING"), "must state the major-fault case");
        assert!(
            c.contains("shed threads") && c.contains("reads LOWER"),
            "must state that an exited thread takes its context switches with it"
        );
    }

    #[test]
    fn the_published_definitions_are_generated_from_the_constants_that_ran() {
        let d = super::metric_definitions();
        let f = d
            .get("perf.frontier")
            .expect("the frontier has a definition");
        for us in crate::frontier::P99_BOUNDS_US {
            let label = format!("{}ms", us / 1000);
            assert!(
                f.contains(&label),
                "the frontier definition must name every declared bound; missing {label}"
            );
        }
        assert!(
            f.contains("no latency bound"),
            "the unbounded reading must be described, not left implied: {f}"
        );
        // The two fields a reader needs in order to CHECK a reading rather than trust it.
        assert!(f.contains("lower_bound"), "{f}");
        assert!(f.contains("first_disqualified_conc"), "{f}");
        // The audit scripts choose the rule they re-derive a snapshot with by this exact phrase.
        assert!(
            f.contains("each concurrency is read as the median of its windows"),
            "{f}"
        );
        assert!(
            f.contains(&format!("{} windows", crate::search::WINDOWS_PER_RUNG)),
            "{f}"
        );
        assert!(
            !f.contains("no window qualified"),
            "the boundary is a median that does not qualify: {f}"
        );

        let st = d
            .get("stream.streams_sustained")
            .expect("the stream gate has a definition");
        assert!(
            st.contains(&format!("{}x", crate::run::STREAM_STALL_MULTIPLIER)),
            "the stall bound must come from the constant: {st}"
        );
        assert!(
            st.contains(&format!(
                "{:.1}%",
                crate::run::STREAM_MAX_ERROR_RATIO * 100.0
            )),
            "the error bar must come from the constant: {st}"
        );
        assert!(
            st.contains("in one burst"),
            "how a window opens its connections decides what its rate means: {st}"
        );

        // NOTHING may claim a 1 s tail bound anywhere. That number described a gate this engine never
        // enforced, and it must not come back through prose.
        for (k, v) in &d {
            assert!(
                !v.contains("p99 < 1 s") && !v.contains("under 1 s"),
                "{k} states a 1 s bound, which no gate in this engine has used: {v}"
            );
        }
    }

    use super::*;
    use std::net::TcpListener;

    // A RUN MUST NOT DECLARE ITSELF DEGRADED WHILE CARRYING THE DATA IT SAYS IT SKIPPED. The
    // consumer reads these three flags to spot a probe-only run and refuses to publish one over a
    // complete one, so they are a claim about the run. `..Default::default()` left cell_stream
    // false on every snapshot the engine has ever written: the run stating it did not measure
    // streaming while every served cell carried a full streaming block.
    #[test]
    fn a_full_run_declares_every_phase_it_actually_measured() {
        let dir = tmpdir("phases");
        let gw = serve(200);
        let cfg = cfg_for(&dir, gw);
        let paths =
            run_suite_seeded(&cfg, gw, crate::metric::METRICS).expect("the suite should write");
        let text = std::fs::read_to_string(&paths.current).expect("current file");
        let back: ResultSnapshot = serde_json::from_str(&text).expect("its own output must parse");

        assert!(back.matrix.cell_perf_sweep, "the perf sweep ran");
        assert!(
            back.matrix.cell_stream,
            "the streaming group is in METRICS and ran"
        );
        assert_eq!(
            back.matrix.cell_memory,
            Some(true),
            "the memory group is in METRICS and ran"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn serve(status: u16) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        // One fixture thread, regardless of the measured concurrency: a thread per socket exhausts
        // the CI runner's task limit during box qualification.
        l.set_nonblocking(true)
            .expect("nonblocking fixture listener");
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("fixture runtime");
            runtime.block_on(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = tokio::net::TcpListener::from_std(l).expect("async listener");
                while let Ok((mut c, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut b = [0u8; 4096];
                        while c.read(&mut b).await.unwrap_or(0) > 0 {
                            let body = crate::run::TEST_PROTOCOL_OK;
                            let r = format!(
                                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            if c.write_all(r.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
        });
        addr
    }

    fn cfg_for(dir: &Path, mock: SocketAddr) -> SuiteConfig {
        SuiteConfig {
            gw_dir: std::path::PathBuf::from("."),
            gw_cores: "0-3".into(),
            manifest: Manifest {
                port: 1,
                egress: vec![],
                ..crate::manifest::test_fixture()
            },
            mock_addr: mock,
            results_dir: dir.to_path_buf(),
            dialects: vec![Dialect::Openai],
            sweep_duration_s: 1,
            min_conc: 1,
            max_conc: 2,
            measured_at: "2026-07-26T00:00:00Z".into(),
            arch: "arm64".into(),
            hardware: Some("test box".into()),
            engine_stamp: None,
            rig_mock: None,
            rig_release_url: None,
            load_cores: None,
        }
    }

    /// A metric that measures nothing and watches the RESULTS DIRECTORY instead.
    ///
    /// The only way to prove a checkpoint is a checkpoint is to look at the disk while the grid is
    /// still running. Interrupting a run mid-flight inside a test is not something this harness can
    /// do; observing, from inside a cell, whether earlier cells have already reached disk is exactly
    /// equivalent and is deterministic.
    struct SnapshotWatcher {
        dir: std::path::PathBuf,
        seen: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl crate::metric::Metric for SnapshotWatcher {
        fn name(&self) -> &'static str {
            "snapshot_watcher"
        }
        fn fields(&self) -> &'static [&'static str] {
            &[]
        }
        fn measure(&self, _ctx: &crate::metric::CellCtx<'_>) -> crate::metric::Measured {
            let any = std::fs::read_dir(&self.dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .any(|e| e.file_name().to_string_lossy().ends_with(".json"))
                })
                .unwrap_or(false);
            self.seen.lock().expect("watcher lock").push(any);
            let f: crate::metric::Filled = Vec::new().into_iter().collect();
            f.into()
        }
    }

    // THE CONFIG IS THE EVIDENCE FOR THE CLAIM THE BOARD RESTS ON.
    //
    // `ResultSnapshot.config` existed, serialized, and was gen-data's FIRST choice of config source -
    // and nothing ever filled it. Every gateway published `config: {files: {}}`, so every drawer read
    // "Config: not published", on all 13 gateways of a finished run. Without it the claim that each
    // gateway ran as it ships is something a reader has to take on trust.
    #[test]
    fn the_snapshot_carries_the_config_the_gateway_ran_from() {
        let dir = tmpdir("config-capture");
        let gw = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        // A gateway directory with one rendered config, exactly as run.sh leaves it.
        let gw_dir = dir.join("gw-under-test");
        std::fs::create_dir_all(&gw_dir).expect("gw dir");
        std::fs::write(
            gw_dir.join("config.gen.yaml"),
            "listen: 8080\nupstream: mock\n",
        )
        .expect("config");
        cfg.gw_dir = gw_dir;
        cfg.manifest.config_files = vec![crate::manifest::ConfigFile {
            template: "config.gen.yaml.tmpl".into(),
            output: "config.gen.yaml".into(),
        }];

        let got = rendered_config(&cfg);
        assert_eq!(
            got.files.len(),
            1,
            "the rendered config must reach the artifact: {got:?}"
        );
        assert!(
            got.files["config.gen.yaml"].contains("listen: 8080"),
            "verbatim, not a re-render: {got:?}"
        );

        // A config that cannot be read must not take the run down with it: a finished measurement is
        // not discarded over its own provenance, it just publishes no config.
        cfg.manifest.config_files = vec![crate::manifest::ConfigFile {
            template: "gone.tmpl".into(),
            output: "not-written.yaml".into(),
        }];
        assert!(
            rendered_config(&cfg).files.is_empty(),
            "an unreadable config is absent, not fatal"
        );

        // AND THAT IT IS ACTUALLY CALLED. Everything above passes with the one line that wires this
        // into the snapshot deleted - which is exactly how the field came to be empty on a finished
        // board in the first place. The assertion that matters is on what reached the disk.
        cfg.manifest.config_files = vec![crate::manifest::ConfigFile {
            template: "config.gen.yaml.tmpl".into(),
            output: "config.gen.yaml".into(),
        }];
        let paths = run_suite_seeded(&cfg, gw, &[]).expect("the run should complete");
        let text = std::fs::read_to_string(&paths.current).expect("current file");
        let back: ResultSnapshot = serde_json::from_str(&text).expect("its own output must parse");
        assert_eq!(
            back.config.files.get("config.gen.yaml").map(String::as_str),
            Some("listen: 8080\nupstream: mock\n"),
            "the WRITTEN artifact must carry the config, not merely be able to compute it"
        );
    }

    // A PARTIAL RUN MUST LEAVE ITS MEASUREMENTS ON DISK.
    //
    // suite.rs has flushed a snapshot at every egress-column boundary for a long time, under a
    // comment promising that "a run interrupted partway through must not lose every cell it already
    // measured". The promise could not be kept: the loop iterated `run_grid_with`, which returns a
    // `Vec`, so the ENTIRE grid had to finish before the first flush could run. Nothing enforced the
    // difference, because every test ran the grid to completion, where both shapes look identical.
    //
    // busbar measured 16 of 36 cells across four hours on a box with a self-termination timer. The
    // loop never started. Zero snapshots were written, and every one of those measurements died with
    // the instance - the run log records only where the time went, never a single value.
    //
    // This watches the results directory from inside the cells themselves: with two dialects the
    // grid is two egress columns, so by the time the second column is being measured the first
    // column's checkpoint must already be on disk. Collecting the grid first makes every cell see an
    // empty directory, which is precisely the bug.
    #[test]
    fn cells_reach_disk_while_the_grid_is_still_running() {
        let dir = tmpdir("partial-run-survives");
        let gw = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        cfg.dialects = vec![Dialect::Openai, Dialect::Anthropic];

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let watcher = SnapshotWatcher {
            dir: dir.clone(),
            seen: std::sync::Arc::clone(&seen),
        };
        let metrics: Vec<&dyn crate::metric::Metric> = vec![&watcher];
        run_suite_seeded(&cfg, gw, &metrics).expect("the run should complete");

        let seen = seen.lock().expect("watcher lock").clone();
        assert_eq!(seen.len(), 4, "two dialects is a 2x2 grid: {seen:?}");
        assert!(
            !seen[0],
            "nothing can be on disk before the first cell has been measured: {seen:?}"
        );
        assert!(
            seen.iter().any(|s| *s),
            "at least one cell must have found an earlier cell's snapshot already written - with \
             none, the whole grid was collected before anything reached disk and an interrupted run \
             loses everything it measured: {seen:?}"
        );
        assert!(
            seen[3],
            "by the LAST cell, the first egress column's checkpoint must certainly be on disk: {seen:?}"
        );
    }

    /// Records the model each cell is driven with, and measures nothing.
    struct ModelWatcher(std::sync::Mutex<Vec<String>>);

    impl crate::metric::Metric for ModelWatcher {
        fn name(&self) -> &'static str {
            "model_watcher"
        }
        fn fields(&self) -> &'static [&'static str] {
            &[]
        }
        fn measure(&self, ctx: &crate::metric::CellCtx<'_>) -> crate::metric::Measured {
            let model = run::model_for(ctx.cfg, &ctx.id.egress);
            self.0.lock().expect("watcher lock").push(model);
            let f: crate::metric::Filled = Vec::new();
            f.into()
        }
    }

    // THE MODEL NAME THAT REACHES A CELL IS THE RESOLVED ONE, and a name nothing supplies stops the
    // run before it measures anything: sent raw, it is a 400 published as the gateway's.
    #[test]
    fn an_egress_model_is_resolved_for_the_run_or_the_run_is_refused() {
        let dir = tmpdir("egress-model");
        let gw = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        cfg.manifest
            .constants
            .insert("X_MODEL".into(), "vendor.model-v1:0".into());
        cfg.manifest
            .egress_models
            .insert("openai".into(), "{X_MODEL}".into());
        let watcher = ModelWatcher(std::sync::Mutex::new(Vec::new()));
        run_suite_seeded(&cfg, gw, &[&watcher]).expect("a resolvable model runs");
        assert_eq!(
            *watcher.0.lock().expect("watcher lock"),
            vec!["vendor.model-v1:0".to_string()]
        );

        cfg.manifest
            .egress_models
            .insert("openai".into(), "{NO_SUCH_CONSTANT}".into());
        let refused = run_suite_seeded(&cfg, gw, &[]);
        assert!(
            matches!(
                refused,
                Err(SnapshotError::UnresolvableHeader { ref detail })
                    if detail.contains("egress_models") && detail.contains("NO_SUCH_CONSTANT")
            ),
            "{refused:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A CHECKPOINT PROMOTE-GUARD TRIP MUST NOT ABORT THE WHOLE RUN. The incremental flush after
    // an egress column is a thinner, unfinished view of the run, so tripping the guard against a
    // fuller prior snapshot on disk is expected mid-run - it must not stop the remaining columns
    // from being measured and written, only the FINAL flush's guard trip may be fatal.
    #[test]
    fn a_checkpoint_promote_guard_trip_does_not_abort_the_rest_of_the_grid() {
        let dir = tmpdir("checkpoint-guard");
        let gw = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        cfg.dialects = vec![Dialect::Openai, Dialect::Anthropic];

        // Seed the directory with a prior snapshot serving 3 cells - more than the first egress
        // column's checkpoint (2 cells) will carry, but fewer than the finished run's 4.
        let mut seeded_upstreams = std::collections::HashMap::new();
        let mut cells = std::collections::HashMap::new();
        cells.insert(
            "openai".to_string(),
            crate::record::Cell {
                served: RecServed::Bool(true),
                ..Default::default()
            },
        );
        cells.insert(
            "anthropic".to_string(),
            crate::record::Cell {
                served: RecServed::Bool(true),
                ..Default::default()
            },
        );
        seeded_upstreams.insert(
            "openai".to_string(),
            Upstream {
                configurable: true,
                served: true,
                cells,
                ..Default::default()
            },
        );
        let mut cells2 = std::collections::HashMap::new();
        cells2.insert(
            "openai".to_string(),
            crate::record::Cell {
                served: RecServed::Bool(true),
                ..Default::default()
            },
        );
        seeded_upstreams.insert(
            "anthropic".to_string(),
            Upstream {
                configurable: true,
                served: true,
                cells: cells2,
                ..Default::default()
            },
        );
        let seed = ResultSnapshot {
            schema_version: 1,
            definitions: Default::default(),
            gateway: "gw".into(),
            measured_at: "2020-01-01T00-00-00Z".into(),
            matrix: Matrix {
                gateway: "gw".into(),
                served: true,
                measured_at: "2020-01-01T00-00-00Z".into(),
                upstreams: seeded_upstreams,
                ..Default::default()
            },
            ..Default::default()
        };
        crate::snapshot::write_snapshot(&dir, &seed).expect("seed snapshot should write");

        let result = run_suite_seeded(&cfg, gw, &[]);
        assert!(
            result.is_ok(),
            "a checkpoint guard trip must not abort the run: {result:?}"
        );
        let paths = result.expect("checked above");
        let text = std::fs::read_to_string(&paths.current).expect("current file");
        let back: ResultSnapshot = serde_json::from_str(&text).expect("its own output must parse");
        let served: usize = back
            .matrix
            .upstreams
            .values()
            .flat_map(|u| u.cells.values())
            .filter(|c| matches!(c.served, RecServed::Bool(true)))
            .count();
        assert_eq!(
            served, 4,
            "both egress columns must have been measured and published"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let mut d = std::env::temp_dir();
        d.push(format!("otb-suite-{}-{tag}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    // The whole suite, end to end: probe, sweep, judge, write. This is what had no caller.
    #[test]
    fn a_suite_run_writes_a_snapshot_that_parses_back() {
        let dir = tmpdir("ok");
        let gw = serve(200);
        let cfg = cfg_for(&dir, gw);
        let paths = run_suite_seeded(&cfg, gw, &[]).expect("the suite should write a snapshot");
        let text = std::fs::read_to_string(&paths.current).expect("current file");
        let back: ResultSnapshot = serde_json::from_str(&text).expect("its own output must parse");
        assert_eq!(back.gateway, "gw");
        assert!(back.matrix.served, "a 2xx gateway serves its diagonal");
        assert!(
            paths.historical.exists(),
            "the timestamped copy must land too"
        );
        // THE CASE THAT WAS BROKEN: site/gen-data.mjs reads matrix.measured_at, not the snapshot
        // root's - a snapshot whose matrix carries no stamp of its own renders as "never measured"
        // on the board no matter how fresh the run actually was.
        assert_eq!(
            back.matrix.measured_at, back.measured_at,
            "matrix.measured_at must mirror the snapshot root's, or the board reads this run as unmeasured"
        );
        assert!(!back.matrix.measured_at.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A number that cannot be traced to the code that produced it is not evidence. The engine used
    // to build the rig block solely from the box-qualification file, so the commit never reached the
    // artifact at all: the first real EC2 run wrote a snapshot whose rig.engine was null even though
    // the orchestrator had exported BENCH_ENGINE_COMMIT to the box.
    //
    // Note the box_qualify: None here. That is the half that was actually broken - the stamp has to
    // survive on a run that carries no qualification, because the two are independent facts about
    // the instrument and neither may suppress the other.
    #[test]
    fn the_commit_that_produced_a_run_reaches_the_artifact_without_a_box_qualification() {
        let dir = tmpdir("stamp");
        let gw = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        cfg.engine_stamp = Some(crate::record::EngineStamp {
            commit: "deadbeef".into(),
            dirty: true,
        });
        let up = HashMap::new();
        let paths = flush(&cfg, &up, false, None).expect("the snapshot should write");
        let text = std::fs::read_to_string(&paths.current).expect("current file");
        let back: ResultSnapshot = serde_json::from_str(&text).expect("its own output must parse");
        let rig = back
            .rig
            .expect("a run with a commit must carry a rig block");
        let eng = rig
            .engine
            .expect("rig.engine must survive with no box qualification beside it");
        assert_eq!(eng.commit, "deadbeef");
        assert!(
            eng.dirty,
            "a dirty tree must be published as dirty, not quietly cleaned"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A gateway that refuses still produces a complete artifact: the row exists, says not served,
    // and carries no numbers. A dropped row would hide the failure.
    #[test]
    fn an_unserved_gateway_still_writes_a_complete_row_with_no_numbers() {
        let dir = tmpdir("unserved");
        let gw = serve(404);
        let cfg = cfg_for(&dir, gw);
        let paths = run_suite_seeded(&cfg, gw, &[]).expect("a refusing gateway is still a result");
        let text = std::fs::read_to_string(&paths.current).expect("current file");
        let back: ResultSnapshot = serde_json::from_str(&text).expect("parse");
        let up = back
            .matrix
            .upstreams
            .get("openai")
            .expect("the egress row exists");
        let cell = up.cells.get("openai").expect("the cell row exists");
        assert!(!matches!(cell.served, RecServed::Bool(true)));
        assert!(cell.perf.is_none(), "an unserved cell carries no perf");
        assert!(
            !up.served,
            "a column none of whose cells was served must not publish served: true"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn verdict(outcome: &str, rps: f64) -> serde_json::Value {
        serde_json::json!({"outcome": outcome, "observed_rps": rps, "drift_pct": -1.0})
    }

    /// The suite with a box that seeds. Under `cargo test` a real qualification window cannot
    /// measure (the load generator's child is the test binary), which `qualify::judge` reads as a
    /// Fail and which would now refuse every run; tests about the grid are not tests of the box.
    fn run_suite_seeded(
        cfg: &SuiteConfig,
        gw: SocketAddr,
        metrics: &[&dyn crate::metric::Metric],
    ) -> Result<Paths, SnapshotError> {
        run_suite_qualified(
            cfg,
            gw,
            metrics,
            |_, _| verdict("seed", 1.0),
            |_| panic!("a seeding box never pauses"),
        )
    }

    // The gate through the WHOLE suite: a judge that fails once and then passes lets the run go on
    // and write its snapshot, carrying both observations in rig.box_qualify.
    #[test]
    fn a_suite_whose_box_fails_qualification_once_still_measures_and_records_both_attempts() {
        let dir = tmpdir("qualify-retry-pass");
        let gw = serve(200);
        let cfg = cfg_for(&dir, gw);
        let mut script = vec![verdict("fail", 10.0), verdict("pass", 20.0)].into_iter();
        let mut pauses = 0;
        let paths = run_suite_qualified(
            &cfg,
            gw,
            &[],
            |_, _| script.next().expect("exactly two qualification attempts"),
            |_| pauses += 1,
        )
        .expect("a pass on the retry lets the suite proceed");
        assert_eq!(pauses, 1);
        let back: ResultSnapshot =
            serde_json::from_str(&std::fs::read_to_string(&paths.current).expect("read"))
                .expect("parse");
        let bq = back
            .rig
            .and_then(|r| r.box_qualify)
            .expect("box_qualify published");
        assert_eq!(bq["outcome"], "pass");
        assert_eq!(bq["attempts"].as_array().map(Vec::len), Some(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // fail, fail: the gateway is refused before any grid is measured, and nothing is written.
    #[test]
    fn a_suite_whose_box_fails_qualification_twice_is_refused_and_writes_nothing() {
        let dir = tmpdir("qualify-retry-fail");
        let gw = serve(200);
        let cfg = cfg_for(&dir, gw);
        let err = run_suite_qualified(&cfg, gw, &[], |_, _| verdict("fail", 10.0), |_| {})
            .expect_err("a confirmed fail refuses the gateway");
        assert!(
            matches!(err, SnapshotError::BoxQualificationFailed { .. }),
            "{err:?}"
        );
        let written = std::fs::read_dir(&dir)
            .map(|d| d.flatten().count())
            .unwrap_or(0);
        assert_eq!(written, 0, "a refused gateway must not write a snapshot");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ONE TRANSIENT BAD WINDOW DOES NOT THROW AWAY A GATEWAY'S RUN: a fail followed by a pass
    // proceeds, after exactly one pause, publishing the passing verdict with both attempts.
    #[test]
    fn a_box_qualification_that_fails_once_then_passes_lets_the_suite_proceed() {
        let mut script = vec![verdict("fail", 100.0), verdict("pass", 200.0)].into_iter();
        let mut pauses = Vec::new();
        let v = qualify_box_with_retry(|| script.next().expect("two attempts"), |d| pauses.push(d))
            .expect("a pass on the retry qualifies the box");
        assert_eq!(pauses, vec![QUALIFY_RETRY_PAUSE]);
        assert_eq!(v["outcome"], "pass");
        assert_eq!(
            v["observed_rps"], 200.0,
            "the deciding attempt is the top level"
        );
        let attempts = v["attempts"]
            .as_array()
            .expect("both observations recorded");
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["outcome"], "fail");
        assert_eq!(attempts[0]["rps"], 100.0);
        assert_eq!(attempts[1]["outcome"], "pass");
        // run-on-ec2.sh greps every "observed_rps" for the next baseline; a failed attempt's rate
        // must not be one of them.
        assert_eq!(v.to_string().matches("\"observed_rps\"").count(), 1);
    }

    #[test]
    fn a_box_qualification_that_fails_twice_refuses_the_gateway() {
        let mut script = vec![verdict("fail", 100.0), verdict("fail", 90.0)].into_iter();
        let mut pauses = 0;
        let err = qualify_box_with_retry(|| script.next().expect("two attempts"), |_| pauses += 1)
            .expect_err("a confirmed fail refuses");
        assert_eq!(pauses, 1);
        let SnapshotError::BoxQualificationFailed { verdict } = &err else {
            panic!("expected BoxQualificationFailed, got {err:?}");
        };
        assert_eq!(verdict["attempts"].as_array().map(Vec::len), Some(2));
        assert!(
            err.to_string().starts_with("BOX_QUALIFICATION_FAILED:"),
            "an orchestrator greps for this marker: {err}"
        );
    }

    // Pass, seed and skip are taken once: no pause, no retry, no `attempts` key.
    #[test]
    fn a_box_qualification_that_does_not_fail_is_taken_once_and_unchanged() {
        for outcome in ["pass", "seed", "skip"] {
            let mut calls = 0;
            let v = qualify_box_with_retry(
                || {
                    calls += 1;
                    verdict(outcome, 1.0)
                },
                |_| panic!("no pause without a fail"),
            )
            .expect("not a fail");
            assert_eq!(calls, 1);
            assert_eq!(v, verdict(outcome, 1.0));
        }
    }

    // `served` on an egress column is observed from its cells: any served cell makes it served, and
    // a later unserved cell does not take that back.
    #[test]
    fn an_upstream_is_served_exactly_when_one_of_its_cells_was() {
        let mut up: HashMap<String, Upstream> = HashMap::new();
        let unserved = || Cell {
            served: RecServed::Bool(false),
            ..Default::default()
        };
        record_upstream_cell(
            &mut up,
            "openai".into(),
            "openai".into(),
            true,
            false,
            unserved(),
        );
        assert!(!up["openai"].served, "only unserved cells so far");
        record_upstream_cell(
            &mut up,
            "openai".into(),
            "anthropic".into(),
            true,
            true,
            Cell::default(),
        );
        assert!(up["openai"].served, "one served cell serves the column");
        record_upstream_cell(
            &mut up,
            "openai".into(),
            "gemini".into(),
            true,
            false,
            unserved(),
        );
        assert!(
            up["openai"].served,
            "a later unserved cell does not unserve it"
        );
        assert_eq!(up["openai"].cells.len(), 3);
    }

    // ── apply_sustained_verdict: the same rig-bound machinery as the peak, applied to the gate ──────

    // ── judge_added_latency: a plain take, straight off the metric surface ─────────────────────────

    #[test]
    fn added_latency_fields_are_taken_straight_from_the_metric_surface() {
        let mut out = empty_perf();
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert("added_latency_p50_us", Measurement::Measured(40_939.0));
        metrics.insert("added_latency_p99_us", Measurement::Measured(40_945.0));
        metrics.insert("gateway_c1_p99_us", Measurement::Measured(41_026.0));
        metrics.insert("direct_c1_p99_us", Measurement::Measured(81.0));
        judge_added_latency(&mut out, &metrics);
        assert_eq!(out.added_latency_p50_us.copied(), Some(40_939));
        assert_eq!(out.added_latency_p99_us.copied(), Some(40_945));
        assert_eq!(out.gateway_c1_p99_us.copied(), Some(41_026));
        assert_eq!(out.direct_c1_p99_us.copied(), Some(81));
    }

    // A field the group declined to fill must publish an absence with the group's own reason, never
    // a silently-missing key nor a zero - the identical discipline `cell_stream`/`cell_memory` hold
    // their "take" closures to.
    #[test]
    fn a_missing_added_latency_field_carries_the_groups_own_absence_reason() {
        let mut out = empty_perf();
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert(
            "added_latency_p99_us",
            Measurement::absent_because(
                Absent::NotMeasured,
                "the gateway leg at c=1 was not clean: 0 ok, 4 fail",
            ),
        );
        judge_added_latency(&mut out, &metrics);
        assert_eq!(out.added_latency_p99_us.copied(), None);
        assert!(out
            .added_latency_p99_us
            .detail()
            .unwrap_or_default()
            .contains("not clean"));
        // gateway_c1_p99_us was never inserted into the map at all: still a key, still an absence.
        assert_eq!(out.gateway_c1_p99_us.copied(), None);
    }

    // NOT COVERED HERE BY DESIGN: an end-to-end suite test driving the whole pipeline with the gateway
    // and mock pointed at the same server. `cfg_for`'s fixture (sweep_duration_s: 1, max_conc: 2) is too
    // tight for `search::saturation_plateau` to complete even one probe before its own deadline
    // interrupts it, so the search always returns zero sweep points and the verdict path is never
    // reached at all. The behaviour that matters - a measurement AT the reference reaches the board,
    // carrying the reference and the fraction of it - is covered directly and deterministically by
    // `a_peak_at_the_rig_ceiling_is_published_with_its_headroom_not_withheld` and its sustained and
    // stream counterparts, which drive the pure functions with a reference equal to the observation.
    // Growing the fixture until a real search completes would trade a fast deterministic test for a
    // slow one whose result depends on two live measurement passes against the same loopback server -
    // real flakiness for no coverage the pure suites do not already give.

    // ── the two stream verdicts: the same mock-bound machinery, one lane over ────────────────────

    #[test]
    fn a_measured_stream_ceiling_publishes_the_stream_count_it_held_at() {
        let mut out = crate::record::CellStream::default();
        // Comfortably below the mock's own frames/sec: the gateway's own ceiling, not the rig's.
        apply_streams_sustained_verdict(&mut out, 12_400.0, 256, Measurement::Measured(400_000.0));
        assert_eq!(out.streams_sustained_fps.copied(), Some(12_400.0));
        assert_eq!(
            out.streams_sustained.copied(),
            Some(256),
            "the published rate must carry the stream count it was carried at"
        );
        assert_eq!(out.streams_sustained_mock_ceiling, Some(400_000.0));
        assert!(out.streams_sustained_headroom.is_some());
    }

    #[test]
    fn a_stream_rate_that_matches_the_paced_mock_is_published_with_its_headroom() {
        let mut out = crate::record::CellStream::default();
        // The field case: agentgateway carried 12275 frames/sec against a 12360 "ceiling" at c=256 -
        // within 0.7% of a mock whose rate is c x (1000 / 20ms) by construction - and published
        // nothing at all. Thirteen cells lost this metric that way in the 2026-07-28 run.
        apply_streams_sustained_verdict(&mut out, 12_275.0, 256, Measurement::Measured(12_360.0));
        assert_eq!(
            out.streams_sustained_fps.copied(),
            Some(12_275.0),
            "keeping pace is the success case"
        );
        assert_eq!(
            out.streams_sustained.copied(),
            Some(256),
            "and its operating point travels with it"
        );
        let h = out
            .streams_sustained_headroom
            .expect("the fraction of the paced target it carried");
        assert!(
            h > 0.99 && h < 1.0,
            "keeping pace to within 0.7% reads as ~0.993, not as an absence: {h}"
        );
    }

    #[test]
    fn an_unusable_stream_reference_costs_the_headroom_and_not_the_rate() {
        let mut out = crate::record::CellStream::default();
        apply_streams_sustained_verdict(
            &mut out,
            12_400.0,
            256,
            Measurement::absent(Absent::NotMeasured),
        );
        assert_eq!(
            out.streams_sustained_fps.copied(),
            Some(12_400.0),
            "the frames really were carried; only the fraction is unavailable"
        );
        assert_eq!(out.streams_sustained.copied(), Some(256));
        assert_eq!(out.streams_sustained_mock_ceiling, None);
        assert_eq!(out.streams_sustained_headroom, None);
    }

    // A gate that nothing sustains is a real measured zero, not a mock-bound suppression: the mock
    // was never asked to carry anything, so it cannot have been the thing that set the ceiling.
    // Handled inside `judge_streams_sustained` (there is no concurrency to take a reference at), so
    // this drives the whole function.
    #[test]
    fn nothing_sustaining_a_single_clean_stream_publishes_a_measured_zero() {
        let dir = tmpdir("streams-zero");
        let gw = serve(200);
        let cfg = cfg_for(&dir, gw);
        let mut out = crate::record::CellStream::default();
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert("streams_sustained", Measurement::Measured(0.0));
        metrics.insert("streams_sustained_fps", Measurement::Measured(0.0));
        judge_streams_sustained(&cfg, Dialect::Openai, &mut out, &metrics);
        assert_eq!(out.streams_sustained.copied(), Some(0));
        assert_eq!(out.streams_sustained_fps.copied(), Some(0.0));
        assert_eq!(
            out.streams_sustained_headroom, None,
            "no concurrency means no reference to take, so there is no fraction"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // An absent stream measurement must carry the SEARCH's own reason and its prose bound through to
    // the record, not arrive as a bare null. This is the "we discard the measurement" defect the peak
    // lane already had, checked in the lane that was just added.
    #[test]
    fn an_absent_stream_ceiling_carries_the_searchs_own_reason_and_evidence() {
        let dir = tmpdir("streams-absent");
        let gw = serve(200);
        let cfg = cfg_for(&dir, gw);
        let mut out = crate::record::CellStream::default();
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert(
            "streams_sustained_fps",
            Measurement::absent_because(
                Absent::SearchExhausted,
                "c=65536 still passes at the top of the search range",
            ),
        );
        metrics.insert(
            "streams_sustained",
            Measurement::absent(Absent::SearchExhausted),
        );
        judge_streams_sustained(&cfg, Dialect::Openai, &mut out, &metrics);
        assert_eq!(
            out.streams_sustained_fps.reason(),
            Some(&Absent::SearchExhausted)
        );
        assert!(out
            .streams_sustained_fps
            .detail()
            .unwrap_or_default()
            .contains("65536"));
        assert_eq!(
            out.streams_sustained.reason(),
            Some(&Absent::SearchExhausted)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── the two advisory notes ───────────────────────────────────────────────────────────────────

    // A p99 over four thousand round trips and a p99 over eleven are the same field carrying utterly
    // different weight, and nothing else in the artifact says which one a reader is holding.
    #[test]
    fn the_c1_note_says_how_many_round_trips_each_percentile_was_taken_over() {
        let mut out = empty_perf();
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert("gateway_c1_samples", Measurement::Measured(4_812.0));
        metrics.insert("direct_c1_samples", Measurement::Measured(5_003.0));
        judge_added_latency(&mut out, &metrics);
        let note = out.c1_note.unwrap_or_default();
        assert!(
            note.contains("4812"),
            "the gateway leg's own count must appear: {note}"
        );
        assert!(
            note.contains("5003"),
            "the direct leg's own count must appear: {note}"
        );
    }

    // The counts are published as fields too, not only as prose in the note.
    #[test]
    fn the_c1_sample_counts_reach_the_record_as_fields() {
        let mut out = empty_perf();
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert("gateway_c1_samples", Measurement::Measured(4_812.0));
        metrics.insert("direct_c1_samples", Measurement::Measured(5_003.0));
        judge_added_latency(&mut out, &metrics);
        assert_eq!(out.gateway_c1_samples.copied(), Some(4_812));
        assert_eq!(out.direct_c1_samples.copied(), Some(5_003));
    }

    #[test]
    fn the_gap_sample_count_is_frames_minus_one_and_absent_with_the_frames_reason() {
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert("gateway_c1_frames", Measurement::Measured(64.0));
        metrics.insert("direct_c1_frames", Measurement::Measured(0.0));
        assert_eq!(
            gap_samples(&metrics, "gateway_c1_frames").copied(),
            Some(63)
        );
        assert_eq!(gap_samples(&metrics, "direct_c1_frames").copied(), Some(0));
        metrics.insert(
            "gateway_c1_frames",
            Measurement::absent_because(Absent::Untestable, "no SSE for this dialect"),
        );
        let g = gap_samples(&metrics, "gateway_c1_frames");
        assert_eq!(g.reason(), Some(&Absent::Untestable));
        assert_eq!(g.detail(), Some("no SSE for this dialect"));
    }

    // No counts means the group never completed a c=1 window, and the added-latency fields are
    // already absent WITH the group's reason. A note restating that would publish one fact twice, in
    // two wordings, which is what a `Measurement`'s reason exists to prevent.
    #[test]
    fn the_c1_note_is_absent_rather_than_prose_about_nothing() {
        let mut out = empty_perf();
        let metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        judge_added_latency(&mut out, &metrics);
        assert_eq!(out.c1_note, None);
    }

    #[test]
    fn the_stream_c1_note_states_the_weight_behind_each_published_percentile() {
        // THIS TEST USED TO ENCODE THE BUG. It asserted the note "must say why the p99 fields are
        // absent" - but `added_ttft_p99_us` is published on every healthy streaming cell, taken over
        // STREAM_TTFT_SAMPLES separate probes rather than over one stream. So the note asserted a
        // reason for an absence that was not absent, and the test held it there.
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert("gateway_c1_frames", Measurement::Measured(64.0));
        metrics.insert("direct_c1_frames", Measurement::Measured(64.0));
        metrics.insert("ttft_gw_samples", Measurement::Measured(97.0));
        metrics.insert("ttft_direct_samples", Measurement::Measured(100.0));
        let note = stream_c1_note(&metrics).unwrap_or_default();
        assert!(note.contains("64 frame(s) through the gateway"), "{note}");
        assert!(
            !note.contains("99th percentile"),
            "the note must not claim a p99 cannot exist when one is published: {note}"
        );
        // The weight a reader needs: how many probes each added-TTFT percentile rests on.
        assert!(
            note.contains("97"),
            "the note must state the gateway leg's sample count: {note}"
        );
        assert!(note.contains("100"), "and the direct leg's: {note}");

        // A dialect the mock cannot stream took no stream at all: no note, because the absent fields
        // already carry the reason.
        let empty: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        assert_eq!(stream_c1_note(&empty), None);
    }

    // ── the egress re-verification verdict reaches the artifact ──────────────────────────────────

    // The guard is only worth anything if a reader of the published JSON can see it fired. A cell
    // that answered 200 without translating must not read as an unqualified capability claim: the
    // flag, the evidence, and the cell's own verdict_note all have to say so.
    #[test]
    fn a_cell_that_was_not_re_verified_publishes_the_flag_and_the_evidence() {
        let dir = tmpdir("reverify");
        let gw = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        // Two dialects, so the grid contains a translation cell rather than only the diagonal.
        cfg.dialects = vec![Dialect::Openai, Dialect::Anthropic];
        let paths = run_suite_seeded(&cfg, gw, &[]).expect("the suite writes a snapshot");
        let text = std::fs::read_to_string(&paths.current).expect("current file");
        let back: ResultSnapshot = serde_json::from_str(&text).expect("its own output must parse");

        // The fixture is a bare 200 server with no mock recorder behind it, so every cell is
        // UNCHECKED with a reason - never `false`, which would convict a gateway on our own rig.
        for (eg, up) in &back.matrix.upstreams {
            for (ing, cell) in &up.cells {
                let Some(perf) = cell.perf.as_ref() else {
                    continue;
                };
                assert_ne!(
                    perf.egress_reverified,
                    Some(false),
                    "a rig that cannot record must never publish a refutation: {ing}>{eg}"
                );
                assert!(
                    perf.reverify_note.is_some(),
                    "an unchecked cell must say why it was not checked: {ing}>{eg} {perf:?}"
                );
            }
        }
        // And the diagonal's reason is its own: there is no translation to prove there.
        let diagonal = back
            .matrix
            .upstreams
            .get("openai")
            .and_then(|u| u.cells.get("openai"))
            .and_then(|c| c.perf.as_ref())
            .expect("the openai diagonal is served and carries perf");
        assert!(
            diagonal
                .reverify_note
                .clone()
                .unwrap_or_default()
                .contains("same-dialect"),
            "{:?}",
            diagonal.reverify_note
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A DECLINED CELL MUST SAY WHAT IT WAS TOLD: status, body_snippet and verdict_note must be
    // populated, not left at their defaults, or a not_configured verdict carries no evidence once
    // the box that produced it is gone. Otherwise a rig-side failure that makes every probe return
    // 4xx is indistinguishable, in the published artifact, from a gateway that genuinely supports
    // nothing, which is the single most damaging thing this board can get wrong.
    #[test]
    fn a_declined_cell_publishes_the_status_and_body_it_was_declined_with() {
        let dir = tmpdir("declined");
        // The gateway declines every probe while the MOCK is healthy. Both matter: a 404 from the
        // gateway with a dead mock is Untestable, because nothing about the gateway was learned, and
        // only a healthy rig turns a refusal into the gateway's own answer.
        let gw = serve(404);
        let mock = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        cfg.mock_addr = mock;
        let paths =
            run_suite_seeded(&cfg, gw, &[]).expect("a declining gateway still writes a row");
        let text = std::fs::read_to_string(&paths.current).expect("current file");
        let back: ResultSnapshot = serde_json::from_str(&text).expect("its own output must parse");
        let cell = back
            .matrix
            .upstreams
            .values()
            .flat_map(|u| u.cells.values())
            .find(|c| matches!(&c.served, RecServed::Status(v) if v == "not_configured"))
            .expect("a healthy rig plus a refusing gateway is the gateway's own answer");
        assert_eq!(
            cell.status, "404",
            "the observed status must reach the artifact"
        );
        assert!(
            cell.verdict_note.contains("404"),
            "the note must name what was observed, got {:?}",
            cell.verdict_note
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // THE BOX HAS NO HISTORY, SO THE BASELINE HAS TO BE HANDED TO IT.
    //
    // `qualify_history` read the results directory, which is right where the engine runs beside the
    // record and empty where it actually runs: every gateway gets a fresh EC2 instance carrying its
    // manifest and the rig and nothing else. So the baseline was absent, the qualification seeded
    // instead of judging, and every snapshot in results/ says outcome "seed", baseline_samples 0,
    // drift null - on every box, for every gateway, since the check was written. A guard that always
    // seeds cannot catch the box it exists to catch.
    #[test]
    fn a_handed_baseline_lets_the_box_qualification_actually_judge() {
        let empty = std::path::Path::new("/nonexistent-results-dir-for-this-test");
        // What the field had: nothing on disk, and nothing handed over.
        assert!(
            qualify_history_with(empty, None).is_empty(),
            "with no history the baseline is absent and the qualification can only seed"
        );
        let (outcome, drift) = crate::qualify::judge(
            Measurement::Measured(500_000.0),
            crate::qualify::rolling_baseline(qualify_history_with(empty, None)),
            QUALIFY_BAND_PCT,
            crate::qualify::Sense::HigherIsBetter,
        );
        assert_eq!(outcome.token(), "seed");
        assert_eq!(
            drift.value().copied(),
            None,
            "seeding has nothing to drift against"
        );

        // What the orchestrator can hand over, since it holds the record the box does not.
        assert_eq!(qualify_history_with(empty, Some("497862")), vec![497_862.0]);

        // A healthy box - the widest real deviation across the 2026-07-28 field was 4.4% - passes.
        let judge_at = |rps: f64| {
            crate::qualify::judge(
                Measurement::Measured(rps),
                crate::qualify::rolling_baseline(qualify_history_with(empty, Some("497862"))),
                QUALIFY_BAND_PCT,
                crate::qualify::Sense::HigherIsBetter,
            )
            .0
            .token()
        };
        assert_eq!(
            judge_at(475_906.0),
            "pass",
            "the slowest real box of the field must still pass"
        );
        assert_eq!(judge_at(509_142.0), "pass", "and so must the fastest");
        // The box this guard exists for: far enough under that its gateway's whole column would
        // have been measured on a rig nothing compared against anything.
        assert_eq!(judge_at(300_000.0), "fail");
    }

    // WHAT IT RAN ON MUST REACH THE ARTIFACT.
    //
    // `run-on-ec2.sh` has exported BENCH_HARDWARE since the field moved to dedicated boxes, and
    // `record.rs` has always had the field, but nothing joined them: every snapshot of the
    // 2026-07-28 run published "hardware": null. A board whose entire claim is that only the gateway
    // differs between columns cannot state the hardware it differed on.
    #[test]
    fn the_snapshot_carries_the_hardware_it_was_handed() {
        let dir = tmpdir("hardware-provenance");
        let gw = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        let label = "AWS m7g.4xlarge (16 cores / 64 GB), gateway pinned to 4";
        cfg.hardware = Some(label.into());
        let paths = run_suite_seeded(&cfg, gw, &[]).expect("the suite writes a snapshot");
        let snap: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.current).expect("read"))
                .expect("parse");
        assert_eq!(
            snap.get("hardware").and_then(serde_json::Value::as_str),
            Some(label),
            "the box shape the orchestrator handed in must be published, not dropped"
        );

        // Never invented: a run that was not told stays null rather than guessing an instance type.
        let dir2 = tmpdir("hardware-absent");
        let mut cfg2 = cfg_for(&dir2, gw);
        cfg2.hardware = None;
        let paths2 = run_suite_seeded(&cfg2, gw, &[]).expect("the suite writes a snapshot");
        let snap2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths2.current).expect("read"))
                .expect("parse");
        assert!(
            snap2
                .get("hardware")
                .is_some_and(serde_json::Value::is_null),
            "absent must publish as a literal null"
        );
    }

    // THE BLOCK THAT HOLDS THE NUMBERS MUST NAME WHAT PRODUCED THEM. The snapshot root's
    // hardware/arch/build were filled and `matrix`'s were left at `Default` - null, null, empty - so
    // the "hardware: null" episode the root's own comment records repeated one level down, inside the
    // block that a reader exports, diffs and archives on its own.
    #[test]
    fn the_matrix_block_names_the_box_and_build_that_produced_its_numbers() {
        let dir = tmpdir("matrix-provenance");
        let gw = serve(200);
        let mut cfg = cfg_for(&dir, gw);
        cfg.hardware = Some("AWS m7g.4xlarge (16 cores / 64 GB)".into());
        let paths = run_suite_seeded(&cfg, gw, &[]).expect("the suite writes a snapshot");
        let back: ResultSnapshot =
            serde_json::from_str(&std::fs::read_to_string(&paths.current).expect("read"))
                .expect("its own output must parse");

        assert_eq!(
            back.matrix.hardware, back.hardware,
            "the matrix must name the same box the root does"
        );
        assert_eq!(
            back.matrix.hardware.as_deref(),
            Some("AWS m7g.4xlarge (16 cores / 64 GB)")
        );
        assert_eq!(back.matrix.arch, back.arch);
        assert_eq!(
            back.matrix.build, back.build,
            "and the same build: two levels of one artifact must not disagree about what was measured"
        );
        assert!(!back.matrix.build.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A FAILED QUALIFICATION MUST NEVER SEED THE BASELINE IT FAILED AGAINST.
    //
    // `Outcome::qualifies_as_baseline` stated the rule and nothing called it: the harvest took every
    // record on disk, so a contaminated box's own low reading joined the median that decides whether
    // the next run fails - the gate slowly moving toward whatever the sick box was doing until
    // nothing failed it at all.
    #[test]
    fn only_a_qualifying_run_contributes_to_the_rolling_baseline() {
        let dir = tmpdir("qualify-history");
        let write = |name: &str, outcome: &str, rps: f64| {
            std::fs::write(
                dir.join(name),
                format!(
                    r#"{{"rig":{{"box_qualify":{{"outcome":"{outcome}","observed_rps":{rps}}}}}}}"#
                ),
            )
            .expect("fixture write");
        };
        write("result_gw_pass.json", "pass", 500_000.0);
        write("result_gw_seed.json", "seed", 480_000.0);
        write("result_gw_fail.json", "fail", 300_000.0);
        write("result_gw_skip.json", "skip", 10.0);
        // A record whose qualification predates the outcome field, or whose token this build does
        // not know: not known to qualify, so it does not.
        std::fs::write(
            dir.join("result_gw_untagged.json"),
            r#"{"rig":{"box_qualify":{"observed_rps":1.0}}}"#,
        )
        .expect("fixture write");

        let mut history = qualify_history_on_disk(&dir);
        history.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        assert_eq!(
            history,
            vec![480_000.0, 500_000.0],
            "only pass and seed may seed the baseline, got {history:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A CELL WHOSE STREAM DEMONSTRABLY FLOWED MUST NOT READ AS ONE THAT DID NOT. `stream_served` was
    // derived from `added_ttft_p50_us` alone, so a cell whose gap figures measured cleanly - which
    // can only happen if frames arrived through the gateway and were timed - published the TTFT
    // leg's absence token as its status while carrying measured streaming numbers two fields down.
    #[test]
    fn gap_figures_that_measured_make_a_served_stream_even_when_the_ttft_legs_failed() {
        let dir = tmpdir("stream-status");
        let gw = serve(200);
        let cfg = cfg_for(&dir, gw);
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert(
            "added_ttft_p50_us",
            Measurement::absent_because(
                Absent::RigLimited,
                "the direct leg's first frame was not timeable",
            ),
        );
        metrics.insert("added_gap_p50_us", Measurement::Measured(1_400.0));
        metrics.insert("added_gap_p99_us", Measurement::Measured(9_100.0));

        let out = cell_stream(&cfg, Dialect::Openai, &metrics, None);
        assert!(
            matches!(out.stream_served, crate::record::StreamServed::Bool(true)),
            "frames flowed and were timed: this is a served stream, got {:?}",
            out.stream_served
        );
        assert_eq!(
            out.reason.as_deref(),
            Some("rig_limited"),
            "the partial must still be stated, as the TOKEN"
        );
        assert_eq!(
            out.stream_error.as_deref(),
            Some("the direct leg's first frame was not timeable"),
            "and the prose belongs in the prose field"
        );
        assert_eq!(out.added_gap_p50_us.copied(), Some(1_400));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A stream that produced nothing at all still publishes the reason as the STATUS, and now also as
    // a token in `reason` - which used to hold the free-text detail, and was null whenever the
    // absence had none, so the one field a consumer would branch on was prose or nothing.
    #[test]
    fn a_stream_that_produced_nothing_publishes_its_reason_as_a_token() {
        let dir = tmpdir("stream-status-none");
        let gw = serve(200);
        let cfg = cfg_for(&dir, gw);
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert("added_ttft_p50_us", Measurement::absent(Absent::Untestable));
        metrics.insert("added_gap_p50_us", Measurement::absent(Absent::Untestable));

        let out = cell_stream(&cfg, Dialect::Openai, &metrics, None);
        assert!(
            matches!(&out.stream_served, crate::record::StreamServed::Status(s) if s == "untestable"),
            "got {:?}",
            out.stream_served
        );
        assert_eq!(
            out.reason.as_deref(),
            Some("untestable"),
            "a status with no detail still has a reason, and must publish it"
        );
        assert_eq!(out.stream_error, None, "there was no prose to invent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // STEADY STATE IS WHAT IT COSTS UNDER LOAD, NOT WHAT IT COSTS AFTER.
    //
    // The sampler runs from before the load through the whole recovery window, so the series is load
    // THEN recovery. Taking the trailing half of the WHOLE series therefore reports where memory
    // settled after the load stopped, which is `recovered_rss_mib`'s question. The fixture is the
    // shape that makes the two answers differ: a gateway that holds 400 MiB under load and releases
    // to 50 MiB, with a recovery window longer than the load window - exactly the profile the blend
    // flatters. Measured on the 2026-07-29 field run at 1.3 MiB for one-api, which barely releases;
    // this fixture is what a gateway that does release looks like.
    #[test]
    fn steady_state_reads_the_load_window_not_the_recovery_that_follows_it() {
        let sample = |t: i64, mib: f64| crate::record::RssSample {
            t_s: t,
            rss_mib: Measurement::Measured(mib),
        };
        let mut series = Vec::new();
        for t in 0..10 {
            series.push(sample(t, if t < 2 { 100.0 } else { 400.0 })); // ramp, then flat under load
        }
        for t in 10..40 {
            series.push(sample(t, 50.0)); // recovery: released, and three times as many samples
        }

        let under_load = steady_state(&series, 9.0);
        assert_eq!(
            under_load.copied(),
            Some(400.0),
            "the steady state is what the process held while the load ran"
        );

        // Bounded past the recovery instead, the trailing half is entirely recovery samples and the
        // figure collapses onto the recovered level, making two deliberately distinct fields report
        // the same number.
        let blended = steady_state(&series, f64::INFINITY);
        assert_eq!(blended.copied(), Some(50.0));
        assert_ne!(
            blended.copied(),
            under_load.copied(),
            "if these ever agree the fixture has stopped exercising the defect"
        );
    }

    // A load that stood behind nothing has no steady state either: the readings are a series, but no
    // figure may be drawn from them, and the null says why the load does not count.
    #[test]
    fn a_window_with_no_usable_load_has_no_steady_state_and_says_the_loads_own_reason() {
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert(
            "memory_load_s",
            Measurement::absent_because(
                Absent::RigLimited,
                "this host refused 7 of its own connections",
            ),
        );
        let series = crate::metric::Series {
            rss: (0..10)
                .map(|t| crate::record::RssSample {
                    t_s: t,
                    rss_mib: Measurement::Measured(400.0),
                })
                .collect(),
            ..Default::default()
        };

        let mem = cell_memory(&metrics, Some(&series));
        assert_eq!(mem.steady_state_rss_mib.copied(), None);
        assert_eq!(
            mem.steady_state_rss_mib.reason(),
            Some(&Absent::RigLimited),
            "the load's own reason, not a verdict about too few readings"
        );
        assert_eq!(
            mem.steady_state_rss_mib.detail(),
            Some("this host refused 7 of its own connections")
        );
        assert_eq!(mem.rss_series.len(), 10, "the readings stay published");
    }

    // EVERY NULL ON A SERVED CELL CARRIES A REASON, including the two that used to travel as plain
    // `Option`s. `.copied().map(...)` threw the memory group's own reason away on the way into the
    // record, and the record field it landed in was invisible to the absences map, so a window that
    // could not judge the plateau published a bare null and nothing anywhere said why.
    #[test]
    fn a_memory_window_carries_the_groups_reason_for_an_unjudged_plateau() {
        let mut metrics: std::collections::BTreeMap<&'static str, Measurement<f64>> =
            std::collections::BTreeMap::new();
        metrics.insert(
            "memory_plateaued",
            Measurement::absent_because(
                Absent::NotMeasured,
                "too few readings fell inside the settle window to judge whether memory moved",
            ),
        );
        metrics.insert("memory_load_s", Measurement::Measured(90.0));

        let mem = cell_memory(&metrics, None);
        assert_eq!(mem.plateaued.copied(), None);
        assert_eq!(mem.plateaued.reason(), Some(&Absent::NotMeasured));
        assert!(
            mem.plateaued
                .detail()
                .unwrap_or_default()
                .contains("settle window"),
            "the group's own evidence must survive the trip into the record"
        );
        assert_eq!(mem.load_s.copied(), Some(90));
        assert!(
            mem.absences().contains_key("plateaued"),
            "and the absence must be reachable from the published absences map"
        );
    }

    // A SOURCE-BUILT GATEWAY'S RECEIPT REACHES THE ARTIFACT VERBATIM; no receipt is no field; a
    // broken receipt is an explicit error object, never a silently dropped one or a lost run.
    #[test]
    fn built_gateway_identity_is_read_from_the_successful_build_receipt() {
        let dir = tmpdir("build-proof");
        let path = dir.join(".build-provenance.json");
        let proof = serde_json::json!({
            "source_commit": "a".repeat(40),
            "source_dirty": false,
            "binary_sha256": "b".repeat(64)
        });
        std::fs::write(&path, serde_json::to_vec(&proof).unwrap()).unwrap();
        assert_eq!(built_gateway_provenance(&dir), Some(proof.clone()));
        let mut cfg = cfg_for(&dir.join("results"), "127.0.0.1:1".parse().unwrap());
        cfg.gw_dir = dir.clone();
        std::fs::create_dir_all(&cfg.results_dir).unwrap();
        let paths = flush(&cfg, &HashMap::new(), false, None).unwrap();
        let snapshot: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&paths.current).unwrap()).unwrap();
        assert_eq!(snapshot["gateway_provenance"], proof);
        assert_eq!(snapshot["matrix"]["matrix_version"], 2);

        std::fs::write(&path, b"broken json").unwrap();
        let broken = built_gateway_provenance(&dir).expect("a broken receipt is recorded");
        assert!(broken["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not valid JSON"));

        std::fs::remove_file(&path).unwrap();
        assert_eq!(built_gateway_provenance(&dir), None);
        let paths = flush(&cfg, &HashMap::new(), false, None).unwrap();
        let snapshot: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&paths.current).unwrap()).unwrap();
        assert!(
            snapshot.get("gateway_provenance").is_none(),
            "no receipt must mean no field, so older readers see the shape they always did"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn qualify_floor_rejects_slow_rig_even_when_seeding_or_matching_slow_baseline() {
        assert_eq!(qualify_min_rps_from(None), None);
        assert_eq!(qualify_min_rps_from(Some("")), None);
        assert_eq!(qualify_min_rps_from(Some("0")), None);
        assert_eq!(qualify_min_rps_from(Some("300000")), Some(300_000.0));

        // 94k RPS musl regression must fail even if outcome was Seed or Pass.
        assert_eq!(
            apply_qualify_floor(
                crate::qualify::Outcome::Seed,
                &Measurement::Measured(94_000.0),
                Some(300_000.0),
            ),
            crate::qualify::Outcome::Fail
        );
        assert_eq!(
            apply_qualify_floor(
                crate::qualify::Outcome::Pass,
                &Measurement::Measured(299_999.0),
                Some(300_000.0),
            ),
            crate::qualify::Outcome::Fail
        );
        // 460k RPS glibc rig passes.
        assert_eq!(
            apply_qualify_floor(
                crate::qualify::Outcome::Pass,
                &Measurement::Measured(460_000.0),
                Some(300_000.0),
            ),
            crate::qualify::Outcome::Pass
        );
        // Floor unset preserves original outcome (for local/CI runners).
        assert_eq!(
            apply_qualify_floor(
                crate::qualify::Outcome::Seed,
                &Measurement::Measured(12_000.0),
                None,
            ),
            crate::qualify::Outcome::Seed
        );
    }
}
