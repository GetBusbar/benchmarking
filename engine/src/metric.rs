// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// THE ENGINE, STATED ONCE: for every configured cell, run every metric.
//
// WHY THIS EXISTS. A metric is in `METRICS` or it does not exist, and `METRICS` is one thing a
// human can read in full: a module can be finished and unit-tested against fakes with nothing in
// the real run ever calling it, and a per-module test suite reporting green cannot catch that a
// module is unreachable. `site/gen-data.mjs` takes memory SOLELY from the per-cell window, with no
// fallback, so an unreachable `rss` module would mean a board that publishes no memory at all. This
// list is the one place a measurement being "implemented, tested, and silently never taken" cannot
// happen.
//
// WHY A GROUP AND NOT A FUNCTION PER NUMBER. The obvious shape is one metric per published field.
// It is wrong on the physics: idle, peak, high-water and recovered RSS are four readings of ONE load
// window, and a peak search yields the peak AND the concurrency it happened at from ONE search.
// Splitting those into separate metrics would re-run the window and re-run the search, which is both
// slower and, worse, DIFFERENT - two windows are two populations, and publishing an idle from one
// beside a peak from another is exactly the two-populations defect this rewrite exists to end.
//
// So the unit is a procedure with several named outputs. `fields()` declares what a group promises
// to fill; `measure()` returns what it actually filled. The two are checked against each other, so a
// group that quietly returns fewer numbers than it advertises is a test failure rather than a hole
// in the artifact.
//
// EVERY OUTPUT IS A `Measurement`. Not an f64, not an Option. A metric that cannot measure returns
// an absence WITH A REASON, and there is no way to return a bare number instead. That invariant kept
// being violated one wiring at a time precisely because each call site re-decided how to represent
// "we didn't get it".

use crate::cell::CellId;
use crate::ingress::Dialect;
use crate::measurement::{Absent, Measurement};
use crate::run::RunConfig;
use std::collections::BTreeMap;

/// Everything a metric is allowed to know about the cell it is measuring.
///
/// Deliberately small. A metric gets the cell's identity and the rig's configuration and nothing
/// else - in particular it does not get the gateway's capability declaration, because `probe.rs`
/// already records what happened when a declaration was allowed to reach a measurement decision: the
/// same observation was published two different ways, and the declared cell was tried harder.
pub struct CellCtx<'a> {
    pub cfg: &'a RunConfig,
    pub id: &'a CellId,
    /// The ingress dialect, already parsed. A cell whose ingress does not parse never reaches a
    /// metric at all: it is recorded as untestable by the walker.
    pub dialect: Dialect,
    pub min_conc: u32,
    pub max_conc: u32,
}

/// The names a group fills, paired with what it measured.
pub type Filled = Vec<(&'static str, Measurement<f64>)>;

/// THE EVIDENCE BEHIND THE SCALARS.
///
/// A group's headline numbers are summaries: a peak is one point out of a sweep, an idle and a peak
/// RSS are two readings out of a series. Until this existed there was nowhere for the underlying
/// points to go - `measure()` returned scalars and nothing else - so the searches collected their
/// probed points and the memory sampler collected its readings, and both were dropped on the floor
/// at the trait boundary. The published artifact carried `sweep_max_proxy: []` and `rss_series: []`
/// on every cell, which means no number on the board could be re-derived, charted, or checked
/// against the measurement it came from.
///
/// Empty is honest and common: a group that took no series simply returns none.
#[derive(Default)]
pub struct Series {
    /// The frontier read off `sweep` below. Structured rather than a flat field for the same reason the
    /// sweep is: it is a sequence, and the group machinery's `Filled` carries scalars.
    pub frontier: Vec<crate::record::FrontierReading>,
    /// One entry per concurrency the throughput search actually probed, in probe order.
    pub sweep: Vec<crate::record::SweepPoint>,
    /// One entry per concurrency the SUSTAINED-throughput search actually probed, in probe order.
    /// Kept apart from `sweep` above rather than merged into it: the two are two different searches
    /// (a unimodal max search and a monotone gate bisection) over the same concurrency axis, and
    /// merging their rungs would make it impossible to tell which point came from which search.
    pub sweep_sustained: Vec<crate::record::SweepPoint>,
    /// One entry per resident-memory reading taken across the load window.
    pub rss: Vec<crate::record::RssSample>,
    /// One entry per reading taken across the IDLE window, before any load. Kept apart from `rss`
    /// rather than prepended to it: they answer different questions (what it costs doing nothing,
    /// versus what work costs it), and a reader must be able to see the idle window's own shape to
    /// judge whether the baseline every other memory figure is measured against was itself steady.
    pub idle_rss: Vec<crate::record::RssSample>,
    /// One entry per concurrency the STREAMS-SUSTAINED gate search probed, and one per concurrency
    /// the CPU-frames/sec peak search probed. Kept apart from each other and from the two request
    /// sweeps above for the same reason those two are kept apart: four searches over one concurrency
    /// axis, and merging any pair of them would make it impossible to say which search a rung came
    /// from or which gate it was judged against.
    ///
    /// `serde_json::Value` rather than `SweepPoint`, because `record.rs` types these two as opaque
    /// JSON: no committed snapshot has ever carried one, so there was no real artifact to pin a shape
    /// against. `run::StreamPoint::to_json` is where the shape is decided.
    pub sweep_streams: Vec<serde_json::Value>,
    /// Set when a group left no gateway running and none could be brought back: why. Nothing after it in
    /// the cell may be measured, and the grid must restart the gateway before the next cell.
    pub gateway_down: Option<String>,
}

/// What a group produced: the fields it promised, and the evidence behind them.
#[derive(Default)]
pub struct Measured {
    pub fields: Filled,
    pub series: Series,
}

impl From<Filled> for Measured {
    /// A group that takes no series says so by returning its fields alone.
    fn from(fields: Filled) -> Self {
        Measured {
            fields,
            series: Series::default(),
        }
    }
}

/// One measurement procedure, producing one or more published numbers.
///
/// `Sync` because `METRICS` is a static slice of trait objects.
pub trait Metric: Sync {
    /// The group's name. Appears in diagnostics and in the reachability gate, never in the artifact.
    fn name(&self) -> &'static str;

    /// The artifact fields this group promises to fill, always, whether measured or absent. This is
    /// what makes "the engine silently stopped producing memory" a failing test instead of a null.
    fn fields(&self) -> &'static [&'static str];

    /// Take the measurement. Runs against a cell already known to be served.
    fn measure(&self, ctx: &CellCtx<'_>) -> Measured;

    /// Whether this group times a STREAM. Every other group times a request that is over as soon as
    /// the gateway has answered it, which an inbound-only dialect does not have: its every answer is a
    /// stream the mock paces, so a request rate, a round trip or a cost per request taken there would
    /// be the mock's pacing published as the gateway's. `process_cell_with` records those groups as
    /// untestable on such a cell instead of running them.
    fn times_streams(&self) -> bool {
        false
    }
}

/// Why a request-timing group publishes nothing on an inbound-only cell.
fn stream_only_detail(dialect: Dialect) -> String {
    format!(
        "{dialect} answers only as a stream, which the mock paces, so a request-timing figure here would \
         measure the mock's pacing rather than the gateway; this row is measured by the streaming groups"
    )
}

/// What a group that did not run publishes: every field it declares, absent with one reason, and for
/// throughput the whole frontier the same way so its columns do not vanish.
fn group_absences(metric: &dyn Metric, reason: Absent, why: &str) -> Measured {
    let fields: Filled = metric
        .fields()
        .iter()
        .map(|f| (*f, Measurement::absent_because(reason.clone(), why)))
        .collect();
    let mut out: Measured = fields.into();
    if metric.name() == Throughput.name() {
        let count = || -> Measurement<i64> { Measurement::absent_because(reason.clone(), why) };
        out.series.frontier = crate::frontier::P99_BOUNDS_US
            .iter()
            .map(|b| Some(*b as i64))
            .chain(std::iter::once(None))
            .map(|p99_bound_us| crate::record::FrontierReading {
                p99_bound_us,
                rps: Measurement::absent_because(reason.clone(), why),
                concurrency: count(),
                p99_us: count(),
                first_disqualified_conc: count(),
                samples: count(),
                lower_bound: false,
            })
            .collect();
    }
    out
}

/// THE ENGINE'S ENTIRE MEASUREMENT SURFACE.
///
/// Adding a number to the board is: implement a group, add it here. Removing one is deleting it from
/// this list, which is a visible act rather than a call that quietly stopped happening.
pub const METRICS: &[&dyn Metric] = &[
    &Throughput,
    &Memory,
    &Streaming,
    &AddedLatency,
    &StreamsSustained,
    &Cost,
];

/// Run every metric against one served cell.
///
/// A group that returns nothing for a field it declared gets an explicit absence rather than a
/// missing key, so the artifact's shape does not depend on which code path a metric took. A missing
/// key and a null mean different things to `site/gen-data.mjs`, and only one of them is honest.
pub fn process_cell(
    ctx: &CellCtx<'_>,
) -> (
    BTreeMap<&'static str, Measurement<f64>>,
    Series,
    BTreeMap<&'static str, f64>,
) {
    process_cell_with(ctx, METRICS)
}

/// The same loop over an EXPLICIT list.
///
/// `METRICS` is the engine's real surface, but a caller that reads it from a global cannot be tested
/// without performing every measurement for real - which is how adding the streaming group turned a
/// 0.4 second unit suite into a 160 second one, two twenty-second network timeouts per cell against a
/// fixture that holds its connection open. A test that slow stops being run, and a gate that stops
/// being run is not a gate.
pub fn process_cell_with(
    ctx: &CellCtx<'_>,
    metrics: &[&dyn Metric],
) -> (
    BTreeMap<&'static str, Measurement<f64>>,
    Series,
    BTreeMap<&'static str, f64>,
) {
    let mut out = BTreeMap::new();
    let mut series = Series::default();
    let mut timings: BTreeMap<&'static str, f64> = BTreeMap::new();
    // The last group that drove the gateway, to be named if its process turns out to be gone.
    let mut drove_last: Option<&'static str> = None;
    for m in metrics {
        let skipped = ctx.dialect.is_inbound_only() && !m.times_streams();
        // A GATEWAY THAT EXITED UNDER THE LAST GROUP is a dead port to this one, which would publish it.
        // Asked before this group's clock starts, and not for memory, which opens with its own restart.
        let ask = !skipped
            && m.name() != Memory.name()
            && ctx.cfg.relaunch.is_some()
            && series.gateway_down.is_none();
        if let Some(last) = drove_last.filter(|_| ask) {
            if look_again(|| known_gone(&crate::rss::RealPids, ctx.cfg), |gone| !gone) {
                series.gateway_down = bring_back(ctx.cfg, last);
            }
        }
        // ONE LINE PER GROUP, BEFORE IT RUNS, to stderr. A cell's wall clock is dominated by these
        // groups, not by the probe, so a run that only speaks when a cell FINISHES goes dark for
        // minutes at a time and an operator cannot tell a slow sweep from a wedged box. Printed
        // before rather than after: the interesting case is the group that never returns.
        // TIMED, AND THE TIME IS PUBLISHED. A run that is slower than the last one is a question
        // nobody can answer from a wall-clock total: "agentgateway took 13 minutes a cell" does not
        // say whether that was the TTFT distribution, a stream ladder climbing to a higher rung, or a
        // gateway that got slower. Each group's own seconds are recorded per cell, so the answer is
        // arithmetic on the artifact rather than a rerun with a stopwatch.
        //
        // Printed before AND after: before, because the interesting case is the group that never
        // returns and an operator watching a live box needs to see which one it was; after, because
        // that line is what makes the cost greppable out of a finished run's log.
        eprintln!("[phase] {} {}", ctx.id, m.name());
        let started = std::time::Instant::now();
        let produced = if skipped {
            group_absences(*m, Absent::Untestable, &stream_only_detail(ctx.dialect))
        } else if let Some(why) = &series.gateway_down {
            // An earlier group left no gateway, so nothing read now is a zero. The fault is ours only
            // where the restart was: a gateway we do not own went by itself.
            let reason = if ctx.cfg.relaunch.is_some() {
                Absent::HarnessError
            } else {
                Absent::NotMeasured
            };
            group_absences(
                *m,
                reason,
                &format!("the {} group did not run: {why}", m.name()),
            )
        } else {
            drove_last = Some(m.name());
            m.measure(ctx)
        };
        let took = started.elapsed();
        eprintln!(
            "[phase] {} {} took {:.1}s",
            ctx.id,
            m.name(),
            took.as_secs_f64()
        );
        timings.insert(m.name(), took.as_secs_f64());
        // Series ACCUMULATE across groups rather than overwrite: the sweep comes from throughput and
        // the readings come from memory, and a later group returning none must not erase an earlier
        // group's evidence.
        if !produced.series.sweep.is_empty() {
            series.sweep = produced.series.sweep;
        }
        // Guarded the same way, and for the same reason: a later group returning no frontier must not
        // erase the throughput group's.
        if !produced.series.frontier.is_empty() {
            series.frontier = produced.series.frontier;
        }
        if !produced.series.sweep_sustained.is_empty() {
            series.sweep_sustained = produced.series.sweep_sustained;
        }
        if !produced.series.rss.is_empty() {
            series.rss = produced.series.rss;
        }
        if !produced.series.sweep_streams.is_empty() {
            series.sweep_streams = produced.series.sweep_streams;
        }
        // THE IDLE WINDOW WAS MEASURED AND THEN DROPPED ON THE FLOOR. The memory group samples a full
        // idle window and returns it as `Series.idle_rss`, and this accumulator - a hand-written chain
        // with one clause per field - simply had no clause for it. So `CellMemory.idle_rss_series` was
        // published empty on every cell, the site's idle sparkline had nothing to draw, and the idle
        // verdict beside it described a series no reader could see. Nothing failed: an accumulator that
        // forgets a field looks exactly like a group that produced none.
        if !produced.series.idle_rss.is_empty() {
            series.idle_rss = produced.series.idle_rss;
        }
        if produced.series.gateway_down.is_some() {
            series.gateway_down = produced.series.gateway_down;
        }
        let filled: BTreeMap<&'static str, Measurement<f64>> =
            produced.fields.into_iter().collect();
        for field in m.fields() {
            let value = filled.get(field).cloned().unwrap_or_else(|| {
                Measurement::absent_because(
                    Absent::NotMeasured,
                    format!(
                        "the {} group declares {field} but returned no value for it",
                        m.name()
                    ),
                )
            });
            out.insert(*field, value);
        }
    }
    (out, series, timings)
}

// ── the groups ────────────────────────────────────────────────────────────────────────────────────

/// Throughput: one concurrency sweep, and the frontier read off its rungs. It declares no scalar
/// fields; both outputs travel on the series.
pub struct Throughput;

/// What an interrupted sweep says about the boundary it never reached. `bench-audit.py` and
/// `verify-frontier.py` recognise such a sweep by this sentence's opening words, so they are fixed.
fn interrupted_detail(i: &crate::run::SweepInterruption) -> String {
    format!(
        "sweep interrupted by the rig at c={}: {}; c={} was not completed and nothing above it was tested",
        i.conc, i.cause, i.conc
    )
}

/// The published frontier, read off one sweep's rungs.
///
/// AN INTERRUPTED SWEEP KEEPS ITS FRONTIER. When the rig stopped the climb (`CellPerf::interrupted`),
/// every window taken before the stop is still a real observation, so every reading is computed from
/// them as usual. A reading with no boundary rung below the stop names the cause and the rung instead
/// of claiming the sweep ran out of range, and a bound nothing met says where the sweep was cut short.
/// Once ANY reading says so, every rate is marked `lower_bound`: the rig, not the gateway, ended the
/// climb. When every bound broke below the stop, the stop cost the frontier nothing and marks nothing;
/// a floor the artifact gives no reason for is one the audit scripts and the site refuse.
/// Erasing these readings (as an earlier revision did) threw away measured rates and filed slow
/// gateways as rig faults.
pub(crate) fn frontier_for_perf(
    perf: &crate::run::CellPerf,
) -> Vec<crate::record::FrontierReading> {
    // THE FRONTIER, READ OFF THE RUNGS THIS SWEEP ALREADY PROBED. No extra measurement: the whole
    // point is that one sweep answers the throughput question at every bound, and the two scalars
    // below were that same sweep collapsed by a chosen ceiling. See `frontier.rs`.
    //
    // A rung with no window reading contributes nothing - not a zero. `ok`/`fail` of 0/0 fails
    // `served_cleanly`, so such a rung is disqualified from every bound rather than counted as a
    // clean one, which is the same rule the sweep points below follow when they publish an absent
    // `fail` rather than a fabricated 0.
    let rungs: Vec<crate::frontier::Rung> = perf
        .points
        .iter()
        .map(|pt| crate::frontier::Rung {
            concurrency: pt.concurrency,
            rps: pt.value,
            p99_us: pt.reading.and_then(|r| r.p99_us),
            ok: pt.reading.map(|r| r.ok).unwrap_or(0),
            fail: pt.reading.map(|r| r.fail).unwrap_or(0),
        })
        .collect();
    let bounds = || {
        crate::frontier::P99_BOUNDS_US
            .into_iter()
            .map(Some)
            .chain(std::iter::once(None))
    };
    // Whether some reading below names the interruption: it has no rate, or no boundary under the stop.
    let stop_recorded = perf.interrupted.as_ref().is_some_and(|i| {
        bounds().any(|bound| {
            crate::frontier::read_at(&rungs, bound)
                .and_then(|r| r.first_disqualified_conc)
                .is_none_or(|c| c >= i.conc)
        })
    });
    let frontier: Vec<crate::record::FrontierReading> = bounds()
        .map(|bound| match crate::frontier::read_at(&rungs, bound) {
            Some(r) => crate::record::FrontierReading {
                p99_bound_us: bound.map(|b| b as i64),
                rps: Measurement::Measured(r.rps),
                concurrency: Measurement::Measured(i64::from(r.concurrency)),
                // The tail the winning rung ACTUALLY produced. Absent when the rung carried no
                // latency reading, which only the unbounded reading can select.
                p99_us: match r.p99_us {
                    Some(p) => Measurement::Measured(p as i64),
                    None => Measurement::absent_because(
                        Absent::NotMeasured,
                        "no window behind this rung reported a tail latency".to_string(),
                    ),
                },
                first_disqualified_conc: match (r.first_disqualified_conc, &perf.interrupted) {
                    // The climb did not run out of range: the rig stopped it. Say where and why. The
                    // rung it stopped on is no boundary either, since its missing windows might have held.
                    (fd, Some(i)) if fd.is_none_or(|c| c >= i.conc) => {
                        Measurement::absent_because(
                            i.reason.clone(),
                            format!("{}, so this rate is a lower bound", interrupted_detail(i)),
                        )
                    }
                    (Some(c), _) => Measurement::Measured(i64::from(c)),
                    // Not a hole: nothing above the winner broke this bound. Whether anything above it
                    // was tested at all is what `lower_bound` beside it reports.
                    (None, _) => Measurement::absent_because(
                        Absent::SearchExhausted,
                        if r.is_lower_bound() {
                            "this was the highest concurrency tested and it still held this bound, so \
                             the sweep ran out of range rather than finding the boundary"
                        } else {
                            "every higher concurrency tested also held this bound and carried less, so \
                             the rate peaked here without the bound being broken"
                        },
                    ),
                },
                samples: Measurement::Measured(r.samples as i64),
                lower_bound: stop_recorded || r.is_lower_bound(),
            },
            // A bound nothing qualified for is still a published column, carrying WHY. Dropping the
            // entry would make the frontier's length vary per cell and a reader could not tell a
            // bound that yielded nothing from a bound we forgot to report.
            None => {
                let absent = crate::frontier::absence_for(&rungs, bound);
                // Interrupted: the finding only covers the windows taken before the stop, and says so.
                // With no window at all the only finding is the interruption, so its reason stands.
                let absent = match (&perf.interrupted, absent) {
                    (
                        Some(i),
                        Measurement::Absent {
                            reason,
                            detail: Some(d),
                        },
                    ) => Measurement::absent_because(
                        if rungs.is_empty() {
                            i.reason.clone()
                        } else {
                            reason
                        },
                        format!("{d}; {}", interrupted_detail(i)),
                    ),
                    (_, absent) => absent,
                };
                // Generic over the measurement's type: `rps` is f64 (fractional below 1/s) while
                // its siblings are counts, and one absence has to be spellable for both.
                let carry = |()| -> Measurement<f64> {
                    match (absent.reason().cloned(), absent.detail()) {
                        (Some(rr), Some(d)) => Measurement::absent_because(rr, d),
                        (Some(rr), None) => Measurement::absent(rr),
                        (None, _) => Measurement::absent(Absent::NotMeasured),
                    }
                };
                let carry_i = |()| -> Measurement<i64> {
                    match (absent.reason().cloned(), absent.detail()) {
                        (Some(rr), Some(d)) => Measurement::absent_because(rr, d),
                        (Some(rr), None) => Measurement::absent(rr),
                        (None, _) => Measurement::absent(Absent::NotMeasured),
                    }
                };
                crate::record::FrontierReading {
                    p99_bound_us: bound.map(|b| b as i64),
                    rps: carry(()),
                    concurrency: carry_i(()),
                    p99_us: carry_i(()),
                    first_disqualified_conc: match &perf.interrupted {
                        Some(i) => {
                            Measurement::absent_because(i.reason.clone(), interrupted_detail(i))
                        }
                        None => carry_i(()),
                    },
                    samples: carry_i(()),
                    lower_bound: false,
                }
            }
        })
        .collect();
    frontier
}

impl Metric for Throughput {
    fn name(&self) -> &'static str {
        "throughput"
    }

    /// NO SCALAR FIELDS. This group's whole output is the FRONTIER, which is a sequence and so travels
    /// on the series beside the sweep it is read from - `Filled` carries scalars.
    ///
    /// It used to declare five: `rps_max_proxy` / `conc_at_peak` and `rps_sustained_20ms` /
    /// `rps_sustained_20ms_concurrency` / `conc_at_sustained`. Those were one set of windows summarised
    /// twice, once by a plateau search and once by a gate bisection, each collapsing a tradeoff curve to
    /// a point chosen by a constant. See `frontier.rs`.
    fn fields(&self) -> &'static [&'static str] {
        &[]
    }

    fn measure(&self, ctx: &CellCtx<'_>) -> Measured {
        let perf = crate::run::sweep_cell(ctx.cfg, ctx.id, ctx.min_conc, ctx.max_conc);
        let frontier = frontier_for_perf(&perf);
        // THE SWEEP TRAVELS WITH THE PEAK. Each probed rung becomes a published point, so a reader
        // can see the shape the search walked and re-derive the maximum rather than trusting it.
        //
        // `p99_us` and `fail` come from the window itself. They used to be published absent here,
        // under the true-at-the-time note that the search's gate recorded only whether a rung PASSED
        // and not the latency behind that verdict - but the generator had measured both all along
        // and `Sample` was throwing them away. Re-deriving the maximum was possible from these
        // points; re-deriving the 20ms answer was not, which is why the engine went and measured the
        // cell a second time to get it. A rung that somehow arrives without a reading is still
        // absent rather than zero, because "measured no failures" and "nothing was measured" are
        // different facts and only one of them is true.
        let sweep = perf
            .points
            .iter()
            .map(|pt| crate::record::SweepPoint {
                conc: i64::from(pt.concurrency),
                // From the same window as everything else on this rung. Absent - never a fabricated 0 -
                // when no window reported, for the reason `fail` is: "completed nothing" and "nothing
                // was measured" are different facts, and only one of them is about the gateway.
                ok: match pt.reading {
                    Some(r) => Measurement::Measured(r.ok as i64),
                    None => Measurement::absent(Absent::NotMeasured),
                },
                rps: Measurement::Measured(pt.value),
                p99_us: match pt.reading.and_then(|r| r.p99_us) {
                    Some(v) => Measurement::Measured(v as i64),
                    None => Measurement::absent(Absent::NotMeasured),
                },
                fail: match pt.reading {
                    Some(r) => Measurement::Measured(r.fail as i64),
                    None => Measurement::absent(Absent::NotMeasured),
                },
            })
            .collect();
        Measured {
            fields: Vec::new(),
            series: Series {
                frontier,
                sweep,
                ..Series::default()
            },
        }
    }
}

/// The concurrency the memory window runs at.
///
/// A CONSTANT, not the cell's peak, and that is the whole point. Memory is compared ACROSS gateways,
/// so every gateway's window must be the same load; taking each one at its own peak concurrency
/// would measure thirteen different workloads and rank them as if they were one. It is deliberately
/// not derived from core count either: the search maxima are, because a search explores the box, but
/// a comparison recipe that moves with the hardware makes two boxes' numbers incomparable.
pub const MEMORY_WINDOW_CONCURRENCY: u32 = 32;

/// How often the resident-memory sampler reads the tree during the window.
const MEMORY_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// The trailing slice of the load the plateau verdict judges.
///
/// `Steady` is a settled number. `NotSteady` carries the growth rate, so a gateway that never levels
/// off is published as exactly that, with how fast it climbed. `Undecidable` means the window could
/// not be judged, which is deliberately NOT the same claim as "it moved".
pub const MEMORY_PLATEAU_WINDOW_S: f64 = 60.0;
/// How long every cell is loaded. FIXED, and the plateau verdict never ends it early: stopping on
/// "steady" loaded cells for anywhere from 6 to 301 seconds and then ranked their peaks together.
pub const MEMORY_LOAD_S: u64 = 300;

/// AND THEN WATCH IT FOR A MINUTE WITH THE LOAD GONE.
///
/// Peak answers what a gateway costs while working. It does not answer whether it gives any of that
/// back, and those are different questions about a service that will run for months. A gateway that
/// climbs to 120 MiB and returns to 8 is a different proposition from one that climbs to 120 and
/// stays there, and a peak alone cannot tell them apart.
///
/// So load stops, sampling continues for this long, and the trailing reading is published as
/// recovered. The same 60 seconds as the settle window, so the two halves of the curve are directly
/// comparable to a reader.
pub const MEMORY_RECOVERY_S: u64 = 60;
/// The trailing slice of that window the published `recovered_rss_mib` is the MEDIAN OF.
///
/// Not the whole 60 s, deliberately: the first half still holds the descent from peak as allocators
/// return pages, so a median over the full window would sit between the loaded and the recovered level
/// and report neither. The trailing half is the part that has stopped moving.
///
/// NAMED, AND PUBLISHED, because it was neither. It was the expression `MEMORY_RECOVERY_S / 2.0` inline
/// at the one call site, while `CellMemory.recovery_window_s` published 60 and the chart subtitle read
/// "recovered RSS at the end of the 60 s recovery window". The number was a median over the trailing 30.
/// A gateway still releasing memory across that minute therefore published a figure the stated window
/// would not produce, and nothing in the artifact let a reader tell. The artifact now discloses the slice
/// the number actually came from.
pub const MEMORY_RECOVERY_MEDIAN_S: u64 = MEMORY_RECOVERY_S / 2;
/// How long the process is watched BEFORE any load, and why it is a window rather than a reading.
///
/// Idle used to be one instantaneous sample taken the moment the restart returned. Two things are
/// wrong with that. A process that is still settling - lazy allocation, warm-up threads, a runtime
/// still building its pools - reads momentarily LOW, and every growth figure derived from idle is
/// then overstated, on a column the board ranks ascending. And a gateway that leaks while doing
/// NOTHING is invisible: with a single sample there is no second point to compare against.
///
/// The same 60 seconds as the recovery window, deliberately. It makes idle and `recovered_rss_mib`
/// the same kind of measurement taken the same way, which is the only footing on which "did it give
/// the memory back" is a fair question.
pub const MEMORY_IDLE_S: u64 = 60;
/// Percent the trailing window's two halves may differ by, and percent spread within it, before the
/// window counts as still moving. The values the shell suite used, kept so the two agree.
pub const MEMORY_TREND_PCT: f64 = 1.0;
pub const MEMORY_RANGE_PCT: f64 = 2.0;

/// Whether the series is still being fed, given how it grew since the last window.
///
/// A FROZEN SERIES LOOKS EXACTLY LIKE A SETTLED GATEWAY: its tail has zero drift and zero spread, the
/// textbook definition of steady, and a peak read off it is really "whatever was captured before the
/// readings stopped".
///
/// The discriminator is growth: a live sampler at ten readings a second adds samples between windows,
/// and a settled gateway still produces new samples that happen to be flat. No new samples at all is
/// not a measurement of the gateway, it is the absence of measurement. `exited_under_load` says whose.
fn steady_is_believable(samples_before: usize, samples_now: usize) -> bool {
    samples_now > samples_before
}

/// Whether a frozen series means the GATEWAY exited, which is its own finding, or (`None`) that our
/// sampler died, which is ours: a sampler still running beside a tree it can no longer read is the
/// first, and anything else is the second.
fn exited_under_load(
    sampler_finished: bool,
    tree_readable: bool,
    readings: usize,
) -> Option<(Absent, String)> {
    (!sampler_finished && !tree_readable).then(|| {
        (
            Absent::NotMeasured,
            format!(
                "the gateway's process exited during the memory load, after {readings} readings, so no \
                 figure describes it under the full load"
            ),
        )
    })
}

/// The gateway's process exited on its own during `group`. Restarted once, for the groups after it to
/// measure as they would after any other restart; `Some(why)` when there is still none to measure.
fn bring_back(cfg: &RunConfig, group: &str) -> Option<String> {
    let why = match &cfg.relaunch {
        Some(spec) => crate::run::restart_to_rest_with_companions(
            spec,
            &cfg.relaunch_companions,
            &cfg.relaunch_launcher,
            &cfg.relaunch_commands,
        )
        .err()
        .map(|e| format!("could not be restarted: {e}")),
        // Not ours to start, though whoever owns it may have.
        None => (!crate::rss::root_pids(&cfg.runtime, &cfg.companion_runtimes).is_measured())
            .then(|| "is not this harness's to start again".to_string()),
    };
    eprintln!(
        "{group}: the gateway's process exited during this group and {}",
        why.as_deref()
            .unwrap_or("is back for the groups after this one")
    );
    why.map(|w| format!("the gateway's process exited during the {group} group and {w}"))
}

/// How often a gateway's process is looked up before it is called gone, and how far apart: one empty
/// lookup is more likely the lookup than an exit.
const ROOT_LOOKUPS: u32 = 5;
const ROOT_LOOKUP_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

fn look_again<T>(mut look: impl FnMut() -> T, settled: impl Fn(&T) -> bool) -> T {
    let mut found = look();
    for _ in 1..ROOT_LOOKUPS {
        if settled(&found) {
            break;
        }
        std::thread::sleep(ROOT_LOOKUP_PAUSE);
        found = look();
    }
    found
}

fn roots_after_restart(look: impl FnMut() -> Measurement<Vec<u32>>) -> Measurement<Vec<u32>> {
    look_again(look, Measurement::is_measured)
}

/// Whether the gateway, or a companion it cannot serve without, is KNOWN not to be running. Docker not
/// answering and several processes matching are failures to look, and neither is worth a restart.
fn known_gone(source: &impl crate::rss::PidSource, cfg: &RunConfig) -> bool {
    use crate::manifest::Runtime;
    std::iter::once(&cfg.runtime)
        .chain(&cfg.companion_runtimes)
        .any(|runtime| match runtime {
            Runtime::Docker { .. } => {
                matches!(source.docker_lookup(&runtime.identity()), Ok(None))
            }
            Runtime::Native { proc_match } => {
                source.matching_pid(proc_match) == crate::rss::PidLookup::NotRunning
            }
        })
}

/// A load window the RIG drove as asked, or why it did not. The same three faults the throughput
/// sweep stops its climb on: a number taken beside any of them describes this host, not the gateway.
fn driven_window(
    window: Option<crate::gen::GenStats>,
) -> Result<crate::gen::GenStats, (Absent, String)> {
    let Some(w) = window else {
        return Err((
            Absent::HarnessError,
            "the load generator child returned no readable stats line, so no load is known to have run"
                .to_string(),
        ));
    };
    if w.spawn_failed {
        return Err((
            Absent::RigLimited,
            "the load generator could not run this window at this concurrency: its runtime could \
             not be built, its request could not be built, or a connection task was lost (see its \
             stderr)"
                .to_string(),
        ));
    }
    if w.rig_refused > 0 {
        return Err((
            Absent::RigLimited,
            // The rest of the window is stated too, or one refusal of ours would hide what the gateway
            // did with the others. `fail` counts our refusals as well, so they come off it here.
            format!(
                "this host refused {} of its own connections (ephemeral ports or descriptors \
                 exhausted); of the other requests {} succeeded and {} failed",
                w.rig_refused,
                w.answered(),
                w.fail.saturating_sub(w.rig_refused)
            ),
        ));
    }
    Ok(w)
}

/// Why a load that completed no request stands behind no number, or `None` when it completed some.
fn nothing_served(ok: u64, fail: u64) -> Option<(Absent, String)> {
    (ok == 0).then(|| {
        (
            Absent::NotMeasured,
            format!(
                "the gateway completed no request under this load (0 succeeded, {fail} failed)"
            ),
        )
    })
}

/// The highest reading taken while the load ran. Bounded at the load's end so that a spike in the
/// recovery window, with nothing asked of the gateway, is never published as its peak under load.
fn peak_under_load(taken: &[crate::stats::Sample], load_end_s: f64) -> Option<f64> {
    taken
        .iter()
        .filter(|s| s.t_s <= load_end_s)
        .map(|s| s.mib)
        .reduce(f64::max)
}

/// Has the series existed long enough for a steadiness verdict to MEAN anything?
///
/// `stats::window` selects by timestamp - everything at or after `last.t_s - window_s` - so a series
/// only six seconds long yields a "sixty second window" holding six seconds of data. `plateau_check`'s
/// own `n < 4` guard cannot catch that: this sampler takes ten readings a second, so six seconds is
/// sixty samples, comfortably past four.
///
/// It then judges those six seconds against `MEMORY_TREND_PCT` and `MEMORY_RANGE_PCT`, thresholds
/// chosen for a full minute, and a gateway still climbing slowly barely drifts across six seconds. So
/// the FIRST load window could come back Steady and publish a time-to-plateau the gateway had not
/// reached.
///
/// Kept OUT of `plateau_check`, which is a general statistic with other callers and its own tests
/// asserting that four samples suffice to judge.
///
/// Deliberately separate from `steady_is_believable`: the two answer different questions and demand
/// opposite responses. A series that stopped GROWING means nothing reads the gateway any more and the
/// load is void; a series that is merely too SHORT means keep measuring. Folding them together would abort a
/// perfectly healthy cell on its first window.
fn window_is_long_enough(span_s: f64) -> bool {
    span_s >= MEMORY_PLATEAU_WINDOW_S
}

/// The unsettled SHAPE as a number, because the metric surface carries `f64` and nothing else.
///
/// 1 climbing, 0 oscillating, -1 falling. Signed on purpose: the sign IS the direction, so a reader
/// or a consumer that only understands "greater than zero is bad" gets the right answer without a
/// lookup table, and the neutral shape sits at zero between the two.
fn shape_code(shape: crate::stats::Shape) -> f64 {
    match shape {
        crate::stats::Shape::Climbing => 1.0,
        crate::stats::Shape::Oscillating => 0.0,
        crate::stats::Shape::Falling => -1.0,
    }
}

/// What became of the idle window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleWindow {
    /// The harness does not own the gateway, so there was no process at rest to watch.
    NeverOpened,
    /// The gateway's process exited inside it, so its readings cover part of it.
    CutShort,
    /// It ran to its end, whatever could be read in it.
    Watched,
}

/// `memory_idle_static`, `memory_idle_growth_rate_mib_per_min` and `memory_idle_shape`. A window that
/// cannot be judged gives all three the one reason, so none of them claims it settled.
fn idle_verdict(window: IdleWindow, series: &[crate::stats::Sample]) -> [Measurement<f64>; 3] {
    let unjudged = |reason: Absent, why: String| {
        let m: Measurement<f64> = Measurement::absent_because(reason, why);
        [m.clone(), m.clone(), m]
    };
    let why = match window {
        IdleWindow::NeverOpened => Some(
            "no idle window was opened for this cell, so nothing was sampled - which is not the same \
             as sampling and finding too little"
                .to_string(),
        ),
        IdleWindow::CutShort => Some(idle_exit_detail(series.len())),
        IdleWindow::Watched => (series.len() < 2).then(|| {
            format!(
                "the {MEMORY_IDLE_S}s idle window produced too few readings to say whether memory moved"
            )
        }),
    };
    if let Some(why) = why {
        return unjudged(Absent::NotMeasured, why);
    }
    // THE SAME PLATEAU TEST THE LOAD WINDOW USES, pointed at the idle window. Reusing it rather than
    // inventing a second rule means "still" means the same thing on both halves of the curve, and a
    // reader comparing them is comparing like with like. It carries the rate too: the flag is the
    // verdict, the rate is the measurement, and a steady window still has a fitted slope.
    match crate::stats::plateau_check(
        series,
        MEMORY_IDLE_S as f64,
        MEMORY_TREND_PCT,
        MEMORY_RANGE_PCT,
    ) {
        crate::stats::Verdict::Steady {
            growth_rate_mib_per_min,
        } => [
            Measurement::Measured(1.0),
            growth_rate_mib_per_min,
            Measurement::absent_because(
                Absent::NotMeasured,
                "a settled idle window has no unsettled shape to describe",
            ),
        ],
        crate::stats::Verdict::NotSteady {
            growth_rate_mib_per_min,
            shape,
        } => [
            Measurement::Measured(0.0),
            growth_rate_mib_per_min,
            Measurement::Measured(shape_code(shape)),
        ],
        crate::stats::Verdict::Undecidable(cause) => unjudged(
            cause.absent_kind(),
            cause.detail(&format!("{MEMORY_IDLE_S}s idle window")),
        ),
    }
}

fn idle_exit_detail(readings: usize) -> String {
    format!(
        "the gateway's process exited during the {MEMORY_IDLE_S}s idle window, after {readings} \
         readings, so nothing describes it over the whole of that window or under a load"
    )
}

/// Memory: what the gateway's process tree costs at rest and under load.
///
/// FOUR READINGS OF ONE WINDOW, which is why this is a group. Taking idle from one window and peak
/// from another would publish two populations side by side for the same gateway, the same class of
/// defect `manifest.rs` describes for a reader whose identity is not declared once.
///
/// `peak` is sampled, so it can miss a spike between polls; `hwm` is the kernel's own high-water
/// mark, updated on every charge, so it cannot. Both are published because they answer different
/// questions and disagreeing is informative.
pub struct Memory;

impl Metric for Memory {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn fields(&self) -> &'static [&'static str] {
        &[
            "memory_idle_mib",
            // Whether the process was STILL or GROWING while nothing was asked of it, and the rate
            // if it grew. A leak with no load is the most damning memory result there is and the
            // single-sample idle could not see it at all.
            "memory_idle_static",
            "memory_idle_growth_rate_mib_per_min",
            // HOW each window failed to settle, when it did. See `shape_code`.
            "memory_idle_shape",
            "memory_shape",
            "memory_peak_mib",
            "memory_hwm_mib",
            "memory_recovered_mib",
            "memory_growth_rate_mib_per_min",
            "memory_load_s",
            "memory_plateaued",
            "memory_time_to_plateau_s",
        ]
    }

    fn measure(&self, ctx: &CellCtx<'_>) -> Measured {
        self.observe(
            ctx,
            std::time::Duration::from_secs(MEMORY_IDLE_S),
            std::time::Duration::from_secs(MEMORY_LOAD_S),
            std::time::Duration::from_secs(MEMORY_RECOVERY_S),
            |path, body, headers| {
                crate::run::load_window(ctx.cfg, path, body, headers, MEMORY_WINDOW_CONCURRENCY)
            },
        )
    }
}

impl Memory {
    /// The group over its window driver and its three durations, so what it publishes about a gateway
    /// that dies under it can be tested without seven minutes of real windows.
    fn observe(
        &self,
        ctx: &CellCtx<'_>,
        idle_for: std::time::Duration,
        load_for: std::time::Duration,
        recover_for: std::time::Duration,
        mut drive: impl FnMut(&str, &str, &[(String, String)]) -> Option<crate::gen::GenStats>,
    ) -> Measured {
        // ── PUT IT BACK AT REST FIRST ────────────────────────────────────────────────────────────
        //
        // METRICS runs Throughput BEFORE Memory on the same process with nothing in between, so
        // reading `idle` here without first restarting the process would read post-load RSS under
        // the name "idle": allocators do not return memory to the OS promptly, so the reading would
        // stay high and, worse, ORDER-DEPENDENT, since each cell would inherit whatever the previous
        // cell's load left resident, making the same gateway measure differently at cell 1 and cell
        // 20 and two gateways no longer comparable at all - the one thing this board exists to do.
        //
        // So the process is restarted and only then read. All four readings still come from ONE
        // window on ONE process, which is what this group is for; the window now simply starts where
        // it claims to. If the harness does not own the gateway's lifetime there is no way to return
        // it to rest, and idle is published ABSENT with that reason rather than as a number we know
        // was taken under load.
        // Filled by the idle window below and published beside the load series, so the site can draw
        // the two windows as two curves on one scale rather than collapsing idle to a single number.
        let mut idle_series: Vec<crate::stats::Sample> = Vec::new();
        let mut idle_window = IdleWindow::NeverOpened;
        // The tree(s) to measure come from the ONE declared identity (plus any declared companion
        // containers), the same ones the launcher's --name and the stop path use.
        let (idle, pids) = match &ctx.cfg.relaunch {
            None => match crate::rss::root_pids(&ctx.cfg.runtime, &ctx.cfg.companion_runtimes) {
                Measurement::Measured(ps) => (
                    Measurement::absent_because(
                        Absent::NotMeasured,
                        "the harness does not own this gateway's lifetime, so it could not be \
                         returned to rest before the reading; an idle taken after the throughput \
                         sweep would be post-load RSS under another name",
                    ),
                    ps,
                ),
                // No process to measure, and none this harness may start. Every field carries the
                // SAME reason: one cause, one explanation.
                Measurement::Absent { reason, detail } => {
                    return group_absences(
                        self,
                        reason,
                        detail
                            .as_deref()
                            .unwrap_or("the gateway's process tree could not be found"),
                    );
                }
            },
            // Restarted WITHOUT asking first whether it is still there: a gateway the sweep killed is
            // exactly the one the restart brings back.
            Some(spec) => match crate::run::restart_to_rest_with_companions(
                spec,
                &ctx.cfg.relaunch_companions,
                &ctx.cfg.relaunch_launcher,
                &ctx.cfg.relaunch_commands,
            ) {
                // A FAILED RESTART ABORTS THE WHOLE GROUP, not just the idle reading: the gateway is
                // in an unknown state (possibly relaunched with its post-boot configuration
                // half-replayed), so any number would be the rig's own failure wearing the
                // gateway's name. It ends the CELL too, through `gateway_down`.
                Err(e) => {
                    let mut out = group_absences(
                        self,
                        Absent::HarnessError,
                        &format!(
                            "the gateway could not be restarted to rest, so the memory window did \
                             not run: {e}"
                        ),
                    );
                    out.series.gateway_down = Some(format!(
                        "the gateway could not be restarted for the memory window: {e}"
                    ));
                    return out;
                }
                // The pids are resolved only now: a restart gives the trees NEW roots, and reading
                // the old ones would measure processes that no longer exist.
                //
                // A RESTART THAT LOSES THE TREE ABORTS THE GROUP TOO, exactly like a failed restart.
                Ok(()) => {
                    match roots_after_restart(|| {
                        crate::rss::root_pids(&ctx.cfg.runtime, &ctx.cfg.companion_runtimes)
                    }) {
                        Measurement::Absent { reason, detail } => {
                            let detail = format!(
                                "the gateway restarted but its process tree could not be found \
                                 afterwards, so the memory window did not run: {}",
                                detail
                                    .as_deref()
                                    .unwrap_or("no process matched its declared identity")
                            );
                            let mut out = group_absences(self, reason, &detail);
                            // The restart worked, so a lookup that failed is no word on the gateway: the
                            // groups after this one reach it by its port and may still measure it.
                            if known_gone(&crate::rss::RealPids, ctx.cfg) {
                                out.series.gateway_down = Some(detail);
                            }
                            return out;
                        }
                        Measurement::Measured(pids) => {
                            // WATCH IT DO NOTHING, FOR AS LONG AS THE RECOVERY WINDOW WATCHES IT REST.
                            //
                            // This was one instantaneous read. A process still settling read low, which
                            // overstated every growth figure derived from idle, and a gateway that leaks
                            // with no load at all was invisible because one sample has nothing to
                            // compare against. The window is sampled at the same interval as the load
                            // window, so `idle_series` is the same shape of evidence as `rss_series`.
                            let idle_start = std::time::Instant::now();
                            while idle_start.elapsed() < idle_for {
                                if let Some(v) = crate::rss::rss_trees_mib(&pids).copied() {
                                    idle_series.push(crate::stats::Sample {
                                        t_s: idle_start.elapsed().as_secs_f64(),
                                        mib: v,
                                    });
                                }
                                std::thread::sleep(MEMORY_SAMPLE_INTERVAL);
                            }
                            // Readable before and not now: the process went, and the readings stop there.
                            idle_window = if !idle_series.is_empty()
                                && !crate::rss::rss_trees_mib(&pids).is_measured()
                            {
                                IdleWindow::CutShort
                            } else {
                                IdleWindow::Watched
                            };
                            // The MEDIAN of the window, not its first or last reading: the same
                            // discipline `steady_state` uses, so one allocator spike cannot set the
                            // baseline every other memory figure is measured against.
                            let vals: Vec<f64> = idle_series.iter().map(|s| s.mib).collect();
                            let idle = if vals.is_empty() {
                                let msg = format!(
                                    "the {MEMORY_IDLE_S}s idle window produced no readable sample \
                                     of the process tree"
                                );
                                Measurement::absent_because(Absent::NotMeasured, msg)
                            } else if idle_window == IdleWindow::CutShort {
                                Measurement::absent_because(
                                    Absent::NotMeasured,
                                    idle_exit_detail(vals.len()),
                                )
                            } else {
                                crate::stats::median(&vals)
                            };
                            (idle, pids)
                        }
                    }
                }
            },
        };

        // Sample the tree while a window of load runs against it. The sampler is a plain thread
        // rather than a timer: it stops when the window's child exits, so a slow window is sampled
        // for as long as it actually ran instead of for as long as it was expected to.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // KEEP THE READINGS, not just their maximum. The sampler already visits the tree every
        // MEMORY_SAMPLE_INTERVAL, so folding each reading into a running max and discarding it would
        // leave `rss_series` empty and the peak a number with no curve behind it. Whether memory
        // climbed and plateaued or spiked once is the difference between a leak and a burst, and
        // neither is visible from a single scalar.
        let series = std::sync::Arc::new(std::sync::Mutex::new(Vec::<crate::stats::Sample>::new()));
        // The series' own clock, kept out here so the recovery window can be located on it.
        let sampler_started = std::time::Instant::now();
        let sampler = {
            let stop = std::sync::Arc::clone(&stop);
            let series = std::sync::Arc::clone(&series);
            let started = sampler_started;
            let sample_pids = pids.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Some(v) = crate::rss::rss_trees_mib(&sample_pids).copied() {
                        if let Ok(mut s) = series.lock() {
                            // Sub-second precision internally. The published series carries whole
                            // seconds, but the plateau test compares the two halves of a trailing
                            // window, and at ten readings a second a truncated stamp would put them
                            // all in the same bucket and make the trend meaningless.
                            s.push(crate::stats::Sample::new(
                                started.elapsed().as_secs_f64(),
                                v,
                            ));
                        }
                    }
                    std::thread::sleep(MEMORY_SAMPLE_INTERVAL);
                }
            })
        };

        let path = crate::run::path_for(ctx.cfg, ctx.dialect, &ctx.id.egress);
        // THE CELL'S OWN MODEL, never the bare declared one: most gateways route on the model name,
        // so a fixed model would drive this window at a different upstream than the cell it is
        // published under (run::model_for's own contract).
        let body = ctx
            .dialect
            .body(&crate::run::model_for(ctx.cfg, &ctx.id.egress));
        // The SAME headers the probe authenticated this cell with. A memory window driven with the
        // wrong credential measures a process serving 401s, which is a different workload from the
        // one every other gateway's window is compared against.
        let headers = crate::run::headers_for(ctx.cfg, ctx.dialect, &ctx.id.egress);

        // ── LOAD FOR A FIXED TIME ────────────────────────────────────────────────────────────────
        //
        // Repeated windows rather than one long one, because the plateau test needs to be asked
        // between windows: that is what says WHEN memory went flat. The verdict never ends the load.
        let load_started = std::time::Instant::now();
        // Why no valid load stands behind this window. Set, it is what every under-load field says.
        let mut load_fault: Option<(Absent, String)> = None;
        let (mut served, mut failed) = (0u64, 0u64);
        let mut verdict =
            crate::stats::Verdict::Undecidable(crate::stats::Undecidable::TooFewReadings {
                got: 0,
                need: 4,
            });
        let mut settled_at = None;
        // How many samples the series held when it was last looked at, so a series that stops growing
        // is distinguishable from a gateway that stopped moving.
        let mut samples_before = 0usize;
        // Whether `/proc` ever showed us this tree: only then does losing it mean the process went.
        let seen_at_rest = !idle_series.is_empty();
        let mut sampler_died = false;
        loop {
            let w = drive(&path, &body, &headers);
            // A window the rig did not drive is not this load, so the rest of it is not worth running.
            match driven_window(w) {
                Ok(stats) => {
                    served += stats.answered();
                    failed += stats.fail;
                }
                Err((reason, why)) => {
                    load_fault = Some((
                        reason,
                        format!("the c={MEMORY_WINDOW_CONCURRENCY} memory load did not run as asked: {why}"),
                    ));
                    break;
                }
            }
            let taken: Vec<crate::stats::Sample> =
                series.lock().map(|s| s.clone()).unwrap_or_default();
            verdict = crate::stats::plateau_check(
                &taken,
                MEMORY_PLATEAU_WINDOW_S,
                MEMORY_TREND_PCT,
                MEMORY_RANGE_PCT,
            );
            // A SERIES THAT DID NOT GROW ACROSS A WHOLE WINDOW IS NOT THE GATEWAY'S CALM. See
            // `steady_is_believable`.
            let span = taken.last().map(|s| s.t_s).unwrap_or(0.0)
                - taken.first().map(|s| s.t_s).unwrap_or(0.0);
            let grew = steady_is_believable(samples_before, taken.len());
            samples_before = taken.len();
            // TOO SOON TO BELIEVE IT. Not a failure and not the gateway's answer - just a window that
            // has not lasted long enough for `plateau_check`'s thresholds to mean what they were chosen
            // to mean. Keep loading. See `window_is_long_enough`.
            if verdict.is_steady() && !window_is_long_enough(span) {
                verdict =
                    crate::stats::Verdict::Undecidable(crate::stats::Undecidable::WindowTooShort);
            }
            // A tree that was never readable is neither, and the peak says so.
            if (seen_at_rest || !taken.is_empty()) && !grew {
                load_fault = exited_under_load(
                    sampler.is_finished(),
                    crate::rss::rss_trees_mib(&pids).is_measured(),
                    taken.len(),
                );
                sampler_died = load_fault.is_none();
                eprintln!(
                    "memory: the RSS series stopped growing at {} samples while the load was still \
                     running - {}",
                    taken.len(),
                    if sampler_died {
                        "the sampler thread is gone"
                    } else {
                        "the gateway's process exited"
                    }
                );
                break;
            }
            // THE VERDICT IS RECORDED, NOT ACTED ON. When the trailing window first reads flat this
            // notes WHEN, and keeps loading.
            //
            // It used to `break` here, and that is the same defect the throughput scalars had one lane
            // over: a threshold deciding when to stop measuring, and therefore deciding the number.
            // `MEMORY_TREND_PCT = 1.0` and `MEMORY_RANGE_PCT = 2.0` are the values the shell suite used,
            // kept so the two agree - nothing derives them - and stopping on them bounded
            // `peak_rss_mib`, `load_s` and everything read from the tail of the series. The field data
            // shows what that cost: across 66 cells on the 2026-07-29 board `load_s` ran from 6 seconds
            // to 301, median 201. A gateway that looked flat early was never asked the question a
            // gateway that looked busy was asked, and their peaks were then ranked against each other.
            //
            // So every cell now gets the same `MEMORY_LOAD_S`. That costs ~8.4 minutes per gateway
            // (+55% of this phase), which is wall-clock this run can afford because the gateways run one
            // to a box, and it buys a peak that means the same thing on every row.
            if verdict.is_steady() && settled_at.is_none() {
                settled_at = Some(load_started.elapsed().as_secs() as i64);
            }
            if load_started.elapsed() >= load_for {
                break;
            }
        }
        let load_s = load_started.elapsed().as_secs() as i64;
        let readings = series.lock().map(|s| s.len()).unwrap_or(0);
        // An exit inside the LAST window: no later one was there to notice the series stop.
        if load_fault.is_none() && !sampler_died && (seen_at_rest || readings > 0) {
            load_fault = exited_under_load(
                sampler.is_finished(),
                crate::rss::rss_trees_mib(&pids).is_measured(),
                readings,
            );
        }
        if load_fault.is_none() {
            load_fault = nothing_served(served, failed);
        }
        // It was already gone when the load began, so the load is not where it went.
        if idle_window == IdleWindow::CutShort {
            load_fault = Some((Absent::NotMeasured, idle_exit_detail(idle_series.len())));
        }
        // Where the load ends on the series' clock: the peak may only be read from samples taken before
        // this point, and `recovered` only from samples taken after it.
        let load_end_s = sampler_started.elapsed().as_secs_f64();

        // THE VERDICT, TAKEN OVER THE FULL LOAD. The loop's last `plateau_check` ran mid-load and only
        // to note `settled_at`; the published verdict must describe the window the artifact says was
        // measured, which is all of it. A cell that settled at 90s and then climbed again for 200 more
        // is NOT steady, and the mid-load reading would have said it was.
        if !sampler_died {
            let full: Vec<crate::stats::Sample> =
                series.lock().map(|s| s.clone()).unwrap_or_default();
            let span = full.last().map(|x| x.t_s).unwrap_or(0.0)
                - full.first().map(|x| x.t_s).unwrap_or(0.0);
            verdict = crate::stats::plateau_check(
                &full,
                MEMORY_PLATEAU_WINDOW_S,
                MEMORY_TREND_PCT,
                MEMORY_RANGE_PCT,
            );
            if verdict.is_steady() && !window_is_long_enough(span) {
                verdict =
                    crate::stats::Verdict::Undecidable(crate::stats::Undecidable::WindowTooShort);
            }
        }

        // The kernel's high-water mark is read BEFORE the recovery window, while it still describes
        // the loaded process. It survives the load ending, but reading it here keeps it beside the
        // peak it belongs to.
        let hwm = crate::rss::hwm_trees_mib(&pids);

        // ── THEN WATCH IT WITH THE LOAD GONE ─────────────────────────────────────────────────────
        //
        // The sampler is still running, so this is simply a minute of quiet appended to the same
        // series. What it shows is whether the gateway hands memory back, which a peak cannot say.
        // With no valid load there is nothing to recover from, so the minute is not spent.
        if load_fault.is_none() && !sampler_died {
            std::thread::sleep(recover_for);
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        // THE JOIN RESULT IS THE ONLY EVIDENCE THE SAMPLER PANICKED, and a sampler that died mid-window
        // leaves a plausible, self-consistent memory result with nothing saying the readings stopped.
        // Only a debug build gets here: the release profile aborts the whole process on a panic.
        if sampler.join().is_err() {
            sampler_died = true;
            eprintln!(
                "memory: the RSS sampler thread PANICKED during this cell's load window, so the \
                 readings stop at whatever it captured before dying and no plateau verdict taken \
                 from them describes this gateway"
            );
        }

        // Take the readings back off the sampler. A poisoned lock means the sampler thread panicked,
        // which is a lost series and not a reason to lose the scalars beside it.
        let taken: Vec<crate::stats::Sample> = series.lock().map(|s| s.clone()).unwrap_or_default();

        // WHATEVER ENDED THE LOAD, IS THERE STILL A GATEWAY? Asked last, so an exit in the recovery
        // minute counts too. The groups after this one would otherwise measure a dead port and publish it.
        let exited =
            (seen_at_rest || !taken.is_empty()) && !crate::rss::rss_trees_mib(&pids).is_measured();
        let gateway_down = if exited {
            bring_back(ctx.cfg, self.name())
        } else {
            None
        };

        // A DEAD SAMPLER ABORTS THE WHOLE GROUP, for the same reason a failed restart does above:
        // every number this window produced is the rig's own failure wearing the gateway's name. The
        // peak is whatever was captured before the thread died, the series stops there, and the
        // plateau verdict taken from that frozen tail describes our instrument rather than the
        // gateway. Publishing any of it - even as "settled" with a smaller peak - would be worse than
        // publishing nothing, because it is self-consistent and a reader has no way to tell.
        if sampler_died {
            let mut out = group_absences(
                self,
                Absent::HarnessError,
                "the RSS sampler stopped during the load window, so every memory reading for this cell \
                 ends where our instrument failed rather than where the gateway did",
            );
            out.series.gateway_down = gateway_down;
            return out;
        }

        let peak = match peak_under_load(&taken, load_end_s) {
            Some(v) if v.is_finite() => Measurement::Measured(v),
            _ => Measurement::absent_because(
                Absent::NotMeasured,
                format!(
                    "the load window ran but no /proc reading of the trees rooted at {pids:?} \
                     succeeded"
                ),
            ),
        };
        // RECOVERED: where the curve ends, after the load has been gone for a minute. Taken from the
        // trailing recovery window rather than the single last reading, so one sample cannot set it.
        // The figures taken under the load stand when the process only exited after it.
        let recovered = if exited {
            Measurement::absent_because(
                Absent::NotMeasured,
                "the gateway's process exited after the memory load, before the recovery window ended, \
                 so there is no recovered level to read",
            )
        } else {
            recovered_median(&taken, load_end_s)
        };
        // The plateau verdict, published rather than kept. "Never settled" is a real finding about a
        // gateway and it must arrive WITH the rate it was climbing at, which is what NotSteady
        // carries; "we could not tell" stays a third, distinct answer.
        // The shape rides with the verdict. "Never settled" describes both a gateway climbing without
        // bound and one oscillating around a level it keeps returning to, and only the first is a
        // leak - publishing them under one word brands a working garbage collector as a defect.
        let mut memory_shape = Measurement::absent_because(
            Absent::NotMeasured,
            "a settled window has no unsettled shape to describe".to_string(),
        );
        let (plateaued, growth) = match &verdict {
            // STEADY PUBLISHES THE MEASURED SLOPE, NOT A ZERO. This substituted `Measured(0.0)` for the
            // rate `plateau_check` had just fitted, so a window drifting 0.9% across the minute - inside
            // `MEMORY_TREND_PCT`, hence steady - published a growth rate of exactly 0.000, and the number
            // a reader would use to spot a slow leak was a constant a threshold chose. `plateaued` is the
            // verdict and this is the measurement; the artifact publishes both, and neither is derived
            // from the other.
            crate::stats::Verdict::Steady {
                growth_rate_mib_per_min,
            } => (Measurement::Measured(1.0), growth_rate_mib_per_min.clone()),
            crate::stats::Verdict::NotSteady {
                growth_rate_mib_per_min,
                shape,
            } => {
                memory_shape = Measurement::Measured(shape_code(*shape));
                (Measurement::Measured(0.0), growth_rate_mib_per_min.clone())
            }
            // THE CAUSE DECIDES THE VARIANT AND THE WORDS, because this arm used to assert one cause
            // for both. It published `NotMeasured` with "too few readings fell inside the settle
            // window" - on a FULL window - whenever a non-finite sample made the window unjudgeable,
            // filing a harness malfunction as a coverage gap and erasing the rig-vs-gateway distinction.
            crate::stats::Verdict::Undecidable(cause) => {
                /* AND THE SHAPE CANNOT CLAIM IT SETTLED EITHER. `memory_shape`'s default reads "a
                settled window has no unsettled shape to describe", which is right beside `Steady`
                and wrong beside this: the verdict's whole content is that we could NOT tell
                whether it settled. These details ride into the board's tooltips verbatim, so the
                cell said "we could not determine this" on one field and "it settled" on the one
                next to it, about the same window. */
                let unjudged = || {
                    Measurement::absent_because(cause.absent_kind(), cause.detail("settle window"))
                };
                memory_shape = unjudged();
                (unjudged(), unjudged())
            }
        };
        let [idle_static, idle_growth, idle_shape] = idle_verdict(idle_window, &idle_series);
        let idle_rss_samples: Vec<crate::record::RssSample> = idle_series
            .iter()
            .map(|s| crate::record::RssSample {
                t_s: s.t_s as i64,
                rss_mib: Measurement::Measured(s.mib),
            })
            .collect();
        let rss: Vec<crate::record::RssSample> = taken
            .iter()
            .map(|s| crate::record::RssSample {
                t_s: s.t_s as i64,
                rss_mib: Measurement::Measured(s.mib),
            })
            .collect();
        let mut fields: Filled = vec![
            ("memory_idle_mib", idle),
            ("memory_idle_static", idle_static),
            ("memory_idle_growth_rate_mib_per_min", idle_growth),
            ("memory_idle_shape", idle_shape),
            ("memory_shape", memory_shape),
            ("memory_peak_mib", peak),
            ("memory_hwm_mib", hwm),
            ("memory_recovered_mib", recovered),
            ("memory_growth_rate_mib_per_min", growth),
            ("memory_load_s", Measurement::Measured(load_s as f64)),
            ("memory_plateaued", plateaued),
            (
                "memory_time_to_plateau_s",
                time_to_plateau(settled_at, &verdict),
            ),
        ];
        // NO VALID LOAD, NO UNDER-LOAD FIGURE: everything but the idle window's own readings says why.
        if let Some((reason, why)) = load_fault {
            for (name, m) in fields.iter_mut() {
                if !name.starts_with("memory_idle") {
                    *m = Measurement::absent_because(reason.clone(), why.as_str());
                }
            }
        }
        Measured {
            fields,
            series: Series {
                rss,
                idle_rss: idle_rss_samples,
                gateway_down,
                ..Series::default()
            },
        }
    }
}

/// How long a streaming probe waits, and how many frames it reads.
///
/// Public because the CONCURRENT stream windows (`run::stream_window`, behind `StreamsSustained`) must
/// read a stream exactly the way the c=1 probe here does. Two readers with two budgets would measure
/// two different stream lengths and publish the difference as a property of the gateway.
pub const STREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
pub const STREAM_FRAME_BUDGET: usize = 64;

/// The hard ceiling on TOTAL SSE events a delivery-budgeted read will spend (`http::SseBudget`).
///
/// A read budgeted in CONTENT frames stops when the tokens arrive, so something else has to stop it
/// when they do not: a peer emitting nothing but `ping`s would otherwise be bounded only by
/// `STREAM_TIMEOUT`, and twenty seconds per lane at high concurrency is a search that never returns.
///
/// 4x the frame budget, which is 256 events for the 63 content frames an openai lane wants. That is
/// room for THREE framing events per token - far past anything a real protocol does (the mock spends
/// 3 events on openai framing and 5 on anthropic, in TOTAL, and a ping-heavy gateway adds one event
/// per keepalive interval) while still bounding the read at a fixed cost. Generous on purpose: the
/// ceiling exists to stop a pathological peer, not to judge a gateway's framing style, and a ceiling
/// tight enough to bind on a real stream would be the constant-denominator defect again in another
/// shape.
pub const STREAM_EVENT_CEILING: usize = 4 * STREAM_FRAME_BUDGET;

/// How many single-token streams the TTFT distribution is taken over, per leg.
///
/// A percentile needs samples, and one stream yields exactly one time-to-first-token - which is why
/// `added_ttft_p99_us` was absent on every cell ever published rather than measured. 100 is the
/// smallest sample where a 99th percentile is a real order statistic rather than a restatement of
/// the maximum, and it is affordable because a TTFT sample reads ONE frame and stops: milliseconds
/// each, not the ~1.3s a full paced stream takes.
pub const STREAM_TTFT_SAMPLES: usize = 100;

/// Streaming: what the gateway ADDS to a stream, rather than what the stream costs.
///
/// Every number here is a difference. The same stream is taken through the gateway and again
/// straight to the mock, and what is published is the gap between them, because the mock's own time
/// to first token is a property of the rig and would otherwise be charged to whichever gateway
/// happened to be measured on a slow box.
///
/// A dialect the RIG cannot stream is a rig limit, not a gateway failure. `Dialect::streams_as_client`
/// already records which dialects the engine can open a stream in, and its comment is explicit that a
/// dialect it returns false for must be reported as the rig being unable to pose the question.
/// Publishing a gateway as "does not stream" because our mock cannot ask is the exact
/// harness-bug-as-gateway-property inversion the project forbids.
pub struct Streaming;

impl Metric for Streaming {
    fn name(&self) -> &'static str {
        "streaming"
    }

    fn times_streams(&self) -> bool {
        true
    }

    /// The last two are surface-only, feeding `CellStream.stream_c1_note` rather than a published
    /// number of their own, for the same reason `AddedLatency` carries its sample counts: this group
    /// takes ONE stream per leg, and how many frames each leg actually produced is the difference
    /// between a gap p50 over sixty-odd intervals and one over two. Nothing else in the artifact
    /// records it, and it comes from the same two streams the differences do.
    fn fields(&self) -> &'static [&'static str] {
        &[
            "added_ttft_p50_us",
            "added_ttft_p99_us",
            "added_gap_p50_us",
            "added_gap_p99_us",
            "gateway_c1_frames",
            "direct_c1_frames",
            // HOW MANY TTFT PROBES SURVIVED, per leg. The percentiles above are taken over whatever
            // came back out of `STREAM_TTFT_SAMPLES` attempts, and a failed probe was dropped inside a
            // `filter_map` - so a p99 over three lucky samples published identically to one over a
            // hundred, and with a single survivor the p50 and p99 ranks collapse to the same index and
            // the pair reads as coherent. `AddedLatency` publishes `gateway_c1_samples` and
            // `direct_c1_samples` for exactly this reason; the streaming group stated no weight at all.
            "ttft_gw_samples",
            "ttft_direct_samples",
        ]
    }

    fn measure(&self, ctx: &CellCtx<'_>) -> Measured {
        // Streaming takes no series of its own; `into()` wraps its fields with an empty one.
        let all = |m: Measurement<f64>| -> Measured {
            let f: Filled = self.fields().iter().map(|x| (*x, m.clone())).collect();
            f.into()
        };

        // The rig, not the gateway, decides whether this question can be asked at all.
        if let Some(side) = stream_blocked_by(ctx) {
            return all(stream_untestable_named(&side));
        }

        // THE HEADER SHAPE IS THE DIALECT'S, NOT A HARDCODED BEARER. This was
        // `authorization: Bearer <auth>` for every dialect, which is the wrong header NAME for two of
        // the six (anthropic sends `x-api-key` plus a mandatory version header, gemini sends
        // `x-goog-api-key`), so those two rows' streaming legs were driven unauthenticated and their
        // 401s read as the gateway not streaming. The gateway leg additionally carries whatever
        // routing headers the manifest needs to select this egress column, exactly as the probe does;
        // the direct leg carries the dialect's own auth and nothing else, because routing headers
        // select an upstream INSIDE a gateway and mean nothing to the mock.
        let gw_headers = crate::run::headers_for(ctx.cfg, ctx.dialect, &ctx.id.egress);
        // An inbound-only dialect is referenced against the mock's openai stream, because the mock
        // stands in for providers and none of them speaks it (`Dialect::direct_reference`).
        let direct_dialect = ctx.dialect.direct_reference();
        let direct_headers = direct_dialect.auth_headers(&ctx.cfg.auth);
        // The cell's own model (run::model_for): a fixed model would stream against the wrong
        // upstream on any model-routed gateway's translation cell.
        let model = crate::run::model_for(ctx.cfg, &ctx.id.egress);
        let body = ctx.dialect.stream_body(&model);
        let direct_body = direct_dialect.stream_body(&model);

        let through_gateway = crate::http::post_json_sse(
            ctx.cfg.gateway_addr,
            &crate::run::path_for(ctx.cfg, ctx.dialect, &ctx.id.egress),
            body.as_bytes(),
            &gw_headers,
            STREAM_TIMEOUT,
            STREAM_FRAME_BUDGET,
            Some(ctx.dialect),
        );
        let direct = crate::http::post_json_sse(
            ctx.cfg.mock_addr,
            &direct_dialect.mock_direct_path(&model),
            direct_body.as_bytes(),
            &direct_headers,
            STREAM_TIMEOUT,
            STREAM_FRAME_BUDGET,
            Some(direct_dialect),
        );

        // A leg that produced no frame has no time to first token. Subtracting against a missing
        // reference would publish the gateway's own latency as its ADDED latency, which reads as the
        // gateway being slower than it is.
        //
        // AN ERROR ANSWER IS NOT A STREAM. A leg that answered non-2xx (a 401, a 429, a 5xx sent
        // with an event-stream content type or none) still yields frames, and timing them would
        // publish how fast the gateway REFUSED as how fast it streamed. Worded like the no-frame
        // case below because it is that case: none of those frames is a stream frame.
        if let Some((reason, why)) = unstreamed(&through_gateway, &direct) {
            return group_absences(self, reason, &why);
        }

        // The two legs above prove a stream arrives on each, and give the gap percentiles and the frame
        // counts. The published TTFT figures come from the sample set below instead, because one
        // observation cannot carry a percentile and a p50 from one stream beside a p99 from a hundred
        // is two populations wearing one name.

        // A TTFT DISTRIBUTION, because a column that can never hold a number should either be
        // measured or deleted.
        //
        // `added_ttft_p99_us` was absent on all 69 served cells of the 2026-07-28 run, suppressed
        // with "one stream was taken, which cannot support a 99th percentile". That was true and it
        // was not a reason to keep publishing the field: one stream yields exactly one
        // time-to-first-token, so the fix is more streams, not a better excuse.
        //
        // It is cheap, which is the part I had wrong when I called it a cost decision. A TTFT sample
        // does not need the whole stream - `post_json_sse` takes a frame budget, and a budget of ONE
        // returns on the first EVENT. Not the first token: `SseBudget::Events(1)` counts events, and a
        // dialect that opens with scaffolding (openai sends a role delta, anthropic a `message_start`)
        // satisfies it before any content arrives. What this measures is therefore time-to-first-EVENT,
        // which is the honest name for it - and it is the same quantity on both legs, so the difference
        // still isolates what the gateway added. That is milliseconds, not the ~1.3s a full
        // 64-frame paced stream takes. `STREAM_TTFT_SAMPLES` of them per leg is well under a second.
        //
        // Percentile per leg, THEN differenced - the same shape `AddedLatency` publishes for the
        // non-streaming case - so the two "added" families mean the same thing rather than two
        // things sharing a name.
        let gw_path = crate::run::path_for(ctx.cfg, ctx.dialect, &ctx.id.egress);
        let direct_path = direct_dialect.mock_direct_path(&model);
        let gw_probes = ttft_samples("gateway", || {
            crate::http::post_json_sse(
                ctx.cfg.gateway_addr,
                &gw_path,
                body.as_bytes(),
                &gw_headers,
                STREAM_TIMEOUT,
                1,
                Some(ctx.dialect),
            )
        });
        let direct_probes = ttft_samples("direct-to-mock", || {
            crate::http::post_json_sse(
                ctx.cfg.mock_addr,
                &direct_path,
                direct_body.as_bytes(),
                &direct_headers,
                STREAM_TIMEOUT,
                1,
                Some(direct_dialect),
            )
        });
        let ttft_fault = gw_probes
            .as_ref()
            .err()
            .or(direct_probes.as_ref().err())
            .cloned();
        let mut gw_ttfts = gw_probes.unwrap_or_default();
        let mut direct_ttfts = direct_probes.unwrap_or_default();
        // LOSS IS REPORTED, not merely counted. A leg that sheds most of its probes still produces a
        // publishable percentile, so the count below is what lets a reader weigh it - and a large loss
        // is worth a line on stderr while the run is still happening.
        for (leg, got) in [("gateway", gw_ttfts.len()), ("direct", direct_ttfts.len())] {
            if ttft_fault.is_none() && got < STREAM_TTFT_SAMPLES {
                eprintln!(
                    "streaming: the {leg} leg returned a first token on {got} of {STREAM_TTFT_SAMPLES} \
                     TTFT probes, so its added-TTFT percentiles carry that weight and no more"
                );
            }
        }
        let gw_n = gw_ttfts.len() as f64;
        let direct_n = direct_ttfts.len() as f64;
        gw_ttfts.sort_unstable();
        direct_ttfts.sort_unstable();
        // BOTH PERCENTILES COME FROM THE SAME SAMPLES, or they are not percentiles of one thing.
        //
        // The first version of this took p99 from the sample set and left p50 as the single full
        // stream measured above. The 2026-07-28 validation run showed exactly what that produces:
        // every cell published a p99 BELOW its p50 (523/428, 514/451, 501/359), which no percentile
        // pair over one distribution can do. Two populations wearing one name.
        //
        // The sample set is the distribution now, for both. It is also the better one: 100 samples
        // per leg against the single stream the p50 used to come from.
        let added_ttft_at = |pct: f64| {
            added_us(
                "time to first token",
                percentile_us(&gw_ttfts, pct),
                percentile_us(&direct_ttfts, pct),
                &format!(
                    "no time-to-first-token arrived on one of the two legs across \
                     {STREAM_TTFT_SAMPLES} samples, so there is no distribution to difference"
                ),
            )
        };
        let added_ttft_p50 = added_ttft_at(0.50);
        let added_ttft_p99 = added_ttft_at(0.99);

        // THE GAP DISTRIBUTION IS INSIDE ONE STREAM, and it is not small: a stream carries
        // `STREAM_FRAME_BUDGET` frames, so it yields that many gaps MINUS ONE. Nearest-rank through
        // `stats::nearest_rank_index`, the one convention `gen::GenStats::pct_of` and the search's
        // median now resolve through too, so a published percentile is always a gap some pair of
        // frames actually produced AND means the same thing as every other percentile on the board.
        let gap_pct = |o: &crate::http::SseOutcome, pct: f64| -> Option<f64> {
            gap_percentile_us(&o.frame_offsets_us, pct)
        };

        // Percentile per leg, THEN difference - the same shape `AddedLatency` publishes
        // (`gateway_c1_p99_us` minus `direct_c1_p99_us`), so the streaming and non-streaming added
        // figures mean the same thing rather than two things with one name.
        let added_gap_at = |pct: f64| {
            added_us(
                "inter-frame gap",
                gap_pct(&through_gateway, pct),
                gap_pct(&direct, pct),
                "a single frame on one of the two legs leaves no inter-frame gap to difference",
            )
        };

        let mut fields: Filled = vec![
            ("added_ttft_p50_us", added_ttft_p50),
            ("added_ttft_p99_us", added_ttft_p99),
            ("added_gap_p50_us", added_gap_at(0.50)),
            ("added_gap_p99_us", added_gap_at(0.99)),
            (
                "gateway_c1_frames",
                Measurement::Measured(through_gateway.frame_offsets_us.len() as f64),
            ),
            (
                "direct_c1_frames",
                Measurement::Measured(direct.frame_offsets_us.len() as f64),
            ),
            // The weight behind the two added-TTFT percentiles above. MEASURED even when it is zero
            // ("no probe came back" is a fact about this cell), unless this host stopped the probes.
            ("ttft_gw_samples", Measurement::Measured(gw_n)),
            ("ttft_direct_samples", Measurement::Measured(direct_n)),
        ];
        if let Some(fault) = ttft_fault {
            withhold_ttft(&mut fields, &fault);
        }
        fields.into()
    }
}

/// Added latency: what the gateway adds to a single request's round trip at concurrency 1, over the
/// same request taken straight to the mock.
///
/// ONE PAIRED COMPARISON, TWO NUMBERS PLUS THEIR OWN RAW READINGS - which is why this is a group
/// rather than two: `added_latency_p99_us` and `gateway_c1_p99_us`/`direct_c1_p99_us` come from the
/// SAME two windows, and re-running either leg to fill a field the other group forgot would put the
/// difference and its own operands on two different populations, exactly the defect this file's
/// module doc names for peak-and-concurrency.
///
/// Concurrency 1 on purpose: throughput is what a gateway does under load, but added latency is
/// asking a narrower question - what does ONE request cost, with nothing else contending for the
/// gateway's attention - and any concurrency above 1 reintroduces queueing delay into a number that
/// is supposed to isolate the gateway's own per-request overhead.
pub struct AddedLatency;

/// Whether a c=1 window's own reading may be trusted as a leg of the added-latency comparison: it
/// produced at least one success, and did so with no failure. A window that mixed successes and
/// failures is not "what this leg costs", it is a window neither leg completed cleanly - the same
/// clean-window bar `SweepProbe` uses for a throughput rung (`fail == 0 && ok > 0`). A free function,
/// like `run::sustained_gate_passes`, so the boundary can be pinned directly without a subprocess
/// load window behind it.
fn clean_c1_leg(ok: u64, fail: u64) -> bool {
    ok > 0 && fail == 0
}

/// One c=1 leg the comparison may use, or why not, with the leg named. A window the rig did not drive
/// is refused as the rig's BEFORE its counts are read: "0 ok, 0 fail" would claim the leg was asked.
fn usable_c1_leg(
    leg: &str,
    window: Option<crate::gen::GenStats>,
) -> Result<crate::gen::GenStats, (Absent, String)> {
    let s = driven_window(window).map_err(|(reason, why)| {
        (
            reason,
            format!("the {leg} leg at c=1 did not run as asked: {why}"),
        )
    })?;
    if clean_c1_leg(s.ok, s.fail) {
        return Ok(s);
    }
    // A LEG WITH ANY FAILURE IS NOT A LATENCY READING OF THAT LEG. The counts publish in the detail
    // because they ARE the finding when everything failed - the site renders "failed - 0/14201 ok" off
    // exactly this sentence - and the budget-exceeded share separates "the gateway refused" from "the
    // response outran a bound of ours".
    let budget = if s.budget_exceeded > 0 {
        format!(
            " ({} of them exceeded a bound of OURS rather than being refused: the response budget, or \
             the connect budget)",
            s.budget_exceeded
        )
    } else {
        String::new()
    };
    Err((
        Absent::NotMeasured,
        format!(
            "the {leg} leg at c=1 was not clean: {} ok, {} fail{budget}",
            s.ok, s.fail
        ),
    ))
}

/// The added-latency difference itself: the gateway leg's reading minus the direct-to-mock leg's, at
/// microsecond resolution. A gateway cannot legitimately answer faster than the upstream it proxies -
/// a negative raw difference is rig noise (two separate processes, two separate windows, run one
/// after the other on a real box), and publishing it as a negative added latency would claim the
/// gateway returned a response before the mock itself had produced one, which a proxy cannot do.
/// `BelowResolution` rather than a clamped 0, the SAME rule as `Streaming::measure`'s `added_ttft`
/// and `added_gap`: all six published differences say "too small for this rig to see" the same way,
/// instead of two of them claiming a measured zero with a precision the rig does not have.
fn added_latency_diff(gateway_us: u64, direct_us: u64) -> Measurement<f64> {
    if gateway_us >= direct_us {
        Measurement::Measured((gateway_us - direct_us) as f64)
    } else {
        Measurement::absent_because(
            Absent::BelowResolution,
            format!(
                "the gateway leg's c=1 reading ({gateway_us}us) came in under the direct-to-mock \
                 leg's ({direct_us}us), which a proxy cannot really do - the added latency here is \
                 below what this rig can resolve"
            ),
        )
    }
}

impl Metric for AddedLatency {
    fn name(&self) -> &'static str {
        "added_latency"
    }

    /// The last two say HOW MANY round trips each percentile was computed over: a p99 taken across
    /// four thousand samples and one taken across eleven are the same field with wildly different
    /// weight. Published as `CellPerf.gateway_c1_samples` / `direct_c1_samples` and quoted in
    /// `c1_note`. They ride the metric surface rather than being recomputed in `suite.rs`, because the
    /// counts belong to the SAME two windows the percentiles came from, and a second pair of windows to
    /// count them would be the two-populations defect this file's module doc names.
    fn fields(&self) -> &'static [&'static str] {
        &[
            "added_latency_p50_us",
            "added_latency_p99_us",
            "gateway_c1_p99_us",
            "direct_c1_p99_us",
            "gateway_c1_samples",
            "direct_c1_samples",
        ]
    }

    fn measure(&self, ctx: &CellCtx<'_>) -> Measured {
        // The cell's own model on BOTH legs (run::model_for): the gateway leg must reach this
        // cell's upstream, and the direct leg must ask the mock the same question.
        let model = crate::run::model_for(ctx.cfg, &ctx.id.egress);
        let body = ctx.dialect.body(&model);
        let gw_path = crate::run::path_for(ctx.cfg, ctx.dialect, &ctx.id.egress);
        let direct_path = ctx.dialect.mock_direct_path(&model);

        // THE SAME DURATION EVERY OTHER WINDOW IN THIS ENGINE USES, not a second magic number.
        //
        // At concurrency 1 a window's sample count is duration / round-trip-time rather than
        // duration * concurrency, so it is naturally smaller than a saturating sweep window's - but
        // `cfg.sweep_duration_s` is already sized to run a 36-cell grid across 13 gateways in a
        // reasonable box-time (6s in production, per `bin/otb.rs`'s default), and 6 seconds of
        // serial round trips against anything answering in single-digit milliseconds - every dialect
        // this rig drives - is hundreds to low thousands of samples, comfortably enough for a stable
        // p99. Reusing the constant that already governs every other window keeps one knob for "how
        // long is a load window" rather than two that can silently drift apart.
        // THE TWO LEGS AUTHENTICATE DIFFERENTLY, ON PURPOSE. The gateway leg carries everything the
        // probe carried, including whatever routing headers the manifest needs to select this egress
        // column. The direct leg carries the DIALECT's own auth shape and nothing else: routing
        // headers select an upstream INSIDE a gateway and mean nothing to the mock, exactly as
        // `mock_healthy` already reasons about its own request.
        let gw_headers = crate::run::headers_for(ctx.cfg, ctx.dialect, &ctx.id.egress);
        let direct_headers = ctx.dialect.auth_headers(&ctx.cfg.auth);
        let gw = crate::run::load_window(ctx.cfg, &gw_path, &body, &gw_headers, 1);
        let direct = crate::run::load_window_at(
            ctx.cfg,
            ctx.cfg.mock_addr,
            &direct_path,
            &body,
            &direct_headers,
            1,
        );

        // The gateway's leg is judged first, so its own failure is never hidden behind a fault of ours
        // on the other one.
        let legs = usable_c1_leg("gateway", gw)
            .and_then(|gw| usable_c1_leg("direct-to-mock", direct).map(|direct| (gw, direct)));
        let (gw, direct) = match legs {
            Ok(legs) => legs,
            Err((reason, why)) => return group_absences(self, reason, &why),
        };
        let (Some(gw_p99), Some(direct_p99)) = (gw.p99_us, direct.p99_us) else {
            return group_absences(
                self,
                Absent::NotMeasured,
                "one leg's c=1 window produced no p99 reading",
            );
        };

        let added_p99 = added_latency_diff(gw_p99, direct_p99);
        let added_p50 = match (gw.p50_us, direct.p50_us) {
            (Some(g), Some(d)) => added_latency_diff(g, d),
            _ => Measurement::absent_because(
                Absent::NotMeasured,
                "one leg's c=1 window produced no p50 reading",
            ),
        };

        let fields: Filled = vec![
            ("added_latency_p50_us", added_p50),
            ("added_latency_p99_us", added_p99),
            ("gateway_c1_p99_us", Measurement::Measured(gw_p99 as f64)),
            ("direct_c1_p99_us", Measurement::Measured(direct_p99 as f64)),
            // The successful round trips behind each percentile, the one still running when the window
            // closed included.
            (
                "gateway_c1_samples",
                Measurement::Measured(gw.answered() as f64),
            ),
            (
                "direct_c1_samples",
                Measurement::Measured(direct.answered() as f64),
            ),
        ];
        fields.into()
    }
}

// SUSTAINED THROUGHPUT WAS A METRIC GROUP AND IS NOT ONE ANY MORE.
//
// It measured the highest concurrency holding p99 under a fixed ceiling with errors under 0.1%, and
// the rate it sustained there. The FRONTIER replaced it: rather than one scalar under one chosen
// ceiling, the board now publishes a reading at each declared bound, so "how much can it carry under
// a tail I accept" is answered across the whole axis instead of at a single point somebody picked.
//
// The struct outlived the group. `pub struct SustainedThroughput;` sat here with a full doc comment
// describing a live bisection search, no `impl Metric` anywhere in the crate, and no entry in
// `METRICS` - and this file's own module doc says "a metric is in `METRICS` or it does not exist".
// Its doc also cited `search::saturation_plateau`, which is itself deleted. A test comment further
// down claimed the struct HAD been added to `METRICS`, so a reader had two mutually-contradicting
// statements and neither matched the list six lines from the top of the file.
//
// Deleted rather than left inert: an unreachable metric group with authoritative-sounding
// documentation is worse than no documentation, because it reads as a description of what runs.

// ── the two concurrent-stream groups ──────────────────────────────────────────────────────────────
//
// WHY TWO GROUPS AND NOT ONE, decided by this file's own rule: numbers from ONE search share a group,
// numbers from SEPARATE searches do not.
//
// `streams_sustained` and `streams_sustained_fps` come from one `bisect_ceiling` over a monotone
// pass/fail gate (`run::STREAM_MIN_DELIVERY_RATIO`, `STREAM_STALL_MULTIPLIER` and
// `STREAM_MAX_ERROR_RATIO`), and the frames/sec is read straight off the winning rung of that same bisection -
// so they are one group for the same reason `Throughput`'s peak and its concurrency are: two numbers
// off ONE search.
//
// THE SECOND GROUP IS GONE, AND SO IS THE FUNCTION THIS PARAGRAPH USED TO NAME. It said `cpu_fps` and
// `cpu_fps_concurrency` "come from a `saturation_plateau` over a saturating curve" - present tense,
// about a metric that was RETIRED (of the 16 cells publishing both it and `streams_sustained_fps`, 4
// had it inverted below the proven delivery boundary, 5 were redundant within 1%, and 7 were measured
// at a concurrency where the delivery gate did not hold) and a search function that has since been
// deleted outright. Two dead things described as live, in one sentence.
//
// The RULE it was illustrating still stands and is why this note survives at all: numbers from ONE
// search share a group, numbers from SEPARATE searches do not. Folding two searches into one group
// means either running the wrong algorithm for some of the numbers or running two searches and
// calling it one - the two failure modes the module doc names.
//
// Sharing a window driver (`run::stream_window`) is NOT sharing a search: sharing the instrument is
// what makes numbers comparable, sharing a search is what makes them one population.

/// The value at a percentile of an already SORTED sample set, or `None` when it is empty: a leg with no
/// samples has no percentile, and a 0 would read as "the gateway added nothing".
///
/// The rank is `stats::nearest_rank_index`, the engine's one percentile convention.
fn percentile_us(sorted: &[u64], pct: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    Some(sorted[crate::stats::nearest_rank_index(sorted.len(), pct)] as f64)
}

/// One added figure of the c=1 stream comparison: the gateway leg's percentile minus the direct leg's.
///
/// A NEGATIVE RAW DIFFERENCE IS BELOW RESOLUTION, NOT A MEASURED ZERO. A gateway cannot be faster than
/// the upstream it proxies, so it is noise, and clamping it to 0 would publish "the gateway added
/// nothing" with a precision this rig does not have (and a p99 below its own p50). The same rule as
/// `added_latency_diff`.
fn added_us(
    what: &str,
    gateway: Option<f64>,
    direct: Option<f64>,
    missing: &str,
) -> Measurement<f64> {
    match (gateway, direct) {
        (Some(g), Some(d)) if g >= d => Measurement::Measured(g - d),
        (Some(g), Some(d)) => Measurement::absent_because(
            Absent::BelowResolution,
            format!(
                "the gateway's own {what} at this percentile ({g:.0}us) came in under the mock's \
                 ({d:.0}us), which a proxy cannot really do - the added {what} here is below what \
                 this rig can resolve"
            ),
        ),
        _ => Measurement::absent_because(Absent::NotMeasured, missing),
    }
}

/// The inter-frame gap at a percentile, over the gaps INSIDE one stream.
///
/// A stream carrying `STREAM_FRAME_BUDGET` frames yields that many gaps minus one, so a gap
/// percentile is a real distribution even from a single stream - unlike time-to-first-token, of
/// which a stream produces exactly one. Conflating those two is what left `added_gap_p99_us` absent
/// on all 69 served cells of the 2026-07-28 run while charts.py drew a chart from it.
///
/// Nearest-rank through `stats::nearest_rank_index`, the engine's single percentile convention, so a
/// published percentile is always a gap some pair of frames actually produced rather than an
/// interpolation between two that neither did - and so it means the same thing as the load
/// generator's p99 it is published beside, which it did not before ledger SRCH-04 was closed.
/// `None` when there is no gap at all: a single frame has no inter-frame time, and a zero there
/// would read as instant delivery.
fn gap_percentile_us(frame_offsets_us: &[u64], pct: f64) -> Option<f64> {
    let mut gaps: Vec<u64> = frame_offsets_us
        .windows(2)
        .map(|w| w[1].saturating_sub(w[0]))
        .collect();
    gaps.sort_unstable();
    percentile_us(&gaps, pct)
}

// THE STREAM SEARCHES TAKE THE ENGINE'S FULL CEILING, like the throughput searches always did.
//
// They used to be clamped to their own lower bound and a helper relabelled anything that hit it as
// the rig's limit rather than the gateway's. Both are gone: `run::stream_window` drives one tokio
// task per lane now instead of one OS thread, so the reason for the clamp - 65536 threads being
// scheduler thrashing rather than a bigger gateway - no longer exists. Honest labelling of our own
// ceiling was the right thing while the ceiling was real; removing the ceiling is better.

/// WHICH SIDE OF THE CELL CANNOT BE STREAMED, if any.
///
/// Only the CLIENT side can block. The mock streams every provider dialect in that provider's own
/// framing (mock/src/main.rs `stream_lane`), so whichever upstream the gateway calls, real frames come
/// back. What the rig lacks is a client for four of the dialects (`Dialect::streams_as_client`).
///
/// This used to block on the egress too, because the mock streamed only openai and anthropic: in the
/// 2026-07-28 field run 20 served cells had an egress it could not stream, produced no frames at any
/// concurrency, and were published as the gateway failing to stream. An egress the mock cannot stream
/// must never come back without that guard coming back with it.
fn stream_blocked_by(ctx: &CellCtx<'_>) -> Option<String> {
    (!ctx.dialect.streams_as_client()).then(|| ctx.dialect.as_str().to_string())
}

/// A dialect the rig cannot stream is a rig limit, not a gateway failure. One wording for both stream
/// groups, or the same rig limit would be published two different ways in one cell.
fn stream_untestable_named(side: &str) -> Measurement<f64> {
    Measurement::absent_because(
        Absent::Untestable,
        format!(
            "the load generator has no streaming client for the {side} dialect, so the rig cannot pose the streaming question here"
        ),
    )
}

/// Streams sustained: the highest number of concurrent streams the gateway carries while every expected
/// content frame arrives, nothing stalls past `run::STREAM_STALL_MULTIPLIER` times the mock's pace, and
/// almost no stream fails - plus the frames/sec it carries THERE.
pub struct StreamsSustained;

impl Metric for StreamsSustained {
    fn name(&self) -> &'static str {
        "streams_sustained"
    }

    fn times_streams(&self) -> bool {
        true
    }

    fn fields(&self) -> &'static [&'static str] {
        &["streams_sustained", "streams_sustained_fps"]
    }

    fn measure(&self, ctx: &CellCtx<'_>) -> Measured {
        if let Some(side) = stream_blocked_by(ctx) {
            let m = stream_untestable_named(&side);
            let f: Filled = self.fields().iter().map(|x| (*x, m.clone())).collect();
            return f.into();
        }
        streams_measured(crate::run::sweep_streams_cell(
            ctx.cfg,
            ctx.id,
            ctx.min_conc,
            ctx.max_conc,
        ))
    }
}

/// A stream search's result on the metric surface. Separate from the search so it needs no gateway.
fn streams_measured(found: crate::run::CellStreams) -> Measured {
    let carry = |m: &Measurement<f64>| match (m.reason().cloned(), m.detail()) {
        (Some(r), Some(d)) => Measurement::absent_because(r, d),
        (Some(r), None) => Measurement::absent(r),
        (None, _) => Measurement::absent(Absent::NotMeasured),
    };
    let fps = match found.fps.value() {
        Some(v) => Measurement::Measured(*v),
        None => carry(&found.fps),
    };
    /* THE HEADLINE FIELD KEEPS ITS EVIDENCE. `fps` goes through `carry`, which preserves the
    detail; this used bare `absent()`, which drops it - so the rate published
    "still passing at the top of the range (4096)" while `streams_sustained`, the field this
    group is NAMED after, published a bare token with nothing to re-derive it from. The
    reader got the explanation on the sibling and a shrug on the number they came for.

    It also prefers the CONCURRENCY's own reason now. Mirroring the rate's was only correct
    while the two could not disagree; if the search ever resolves a rate without a
    concurrency, the old code discarded whatever the concurrency actually said and published
    `not_measured` over it.

    (The comment that stood here cited `Throughput`'s concurrency field as precedent. That
    field does not exist - `Throughput::fields()` returns `&[]` - and where `Throughput` does
    carry an absence it uses `carry_i`, which preserves the detail, i.e. the opposite of what
    this code did.) */
    let conc = match found.concurrency.value() {
        Some(c) => Measurement::Measured(f64::from(*c)),
        None => match (
            found.concurrency.reason().cloned(),
            found.concurrency.detail(),
        ) {
            (Some(r), Some(d)) => Measurement::absent_because(r, d),
            (Some(r), None) => Measurement::absent(r),
            // No reason of its own: the rate came from the same search, so its reason is the
            // honest stand-in - detail included, which is the whole point.
            (None, _) => carry(&found.fps),
        },
    };
    Measured {
        fields: vec![("streams_sustained", conc), ("streams_sustained_fps", fps)],
        series: Series {
            sweep_streams: found
                .points
                .iter()
                .map(crate::run::StreamPoint::to_json)
                .collect(),
            gateway_down: found.gateway_down,
            ..Series::default()
        },
    }
}

/// WHAT THE CELL COST, at one concurrency shared by every gateway.
///
/// The throughput ladder answers "how fast" and stops answering it the moment a gateway saturates
/// its pinned cores - past that point it measures the box. Cost per request does not have that
/// ceiling: at saturation two gateways deliver the same rps BY DEFINITION, and the one doing less
/// work per request still reads lower. It is also the figure that maps to money.
///
/// ONE CONCURRENCY, DECLARED, AND THE SAME FOR EVERYONE. There is no concurrency that is
/// sub-saturation for every entrant - this field spans 19 rps to 49,000 - so "matched load" is
/// impossible and matched CONCURRENCY is the honest substitute. The number is published beside the
/// cost so a reader knows what was held constant, rather than having to trust that something was.
pub struct Cost;

/// The rung every gateway's cost is taken at. Small enough that the fast entrants are not yet
/// queueing on their own cores, large enough that a gateway which only performs with concurrency is
/// not judged on a serial round trip. It is NOT tuned per gateway: the instant this varies by
/// entrant, the column stops being a comparison.
pub const COST_WINDOW_CONCURRENCY: u32 = 8;

/// The load a window's cost was divided by, as it is published: every request its counters cover, and
/// their rate over the `span_s` they cover. `cost_core_utilisation` divides by that same span, so
/// `cost_window_rps * cpu_us_per_request / 1e6 / cost_core_utilisation` is the pinned core count. The
/// rate is not cut to a whole number (`GenStats::rps`): at 1.9 a second that would halve the count.
fn charged_load(stats: &crate::gen::GenStats, span_s: f64) -> (f64, f64) {
    let requests = stats.answered() as f64;
    (requests, requests / span_s)
}

/// The cost window's own counts, or why nothing may be charged against them.
fn chargeable_window(
    window: Option<crate::gen::GenStats>,
) -> Result<crate::gen::GenStats, (Absent, String)> {
    let stats = driven_window(window)?;
    if let Some(fault) = nothing_served(stats.answered(), stats.fail) {
        return Err(fault);
    }
    // A WINDOW WITH FAILURES IS NOT A COST READING. CPU spent refusing requests is real CPU, but
    // dividing it by the requests that succeeded would report a gateway that failed most of the
    // window as extravagantly expensive - a statement about the failure, not about the work.
    if stats.fail > 0 {
        return Err((
            Absent::NotMeasured,
            format!(
                "it had {} failure(s) alongside {} success(es); CPU divided by only the successes \
                 would describe the failures, not the work",
                stats.fail,
                stats.answered()
            ),
        ));
    }
    Ok(stats)
}

/// Whether a streaming probe was answered with a 2xx. A probe with no status line, or a refusal sent
/// with an event-stream content type, still carries frames, and none of them is a stream to time.
fn answered_2xx(o: &crate::http::SseOutcome) -> bool {
    o.status.is_some_and(|s| (200..300).contains(&s))
}

/// Why THIS HOST never put a stream's question to the peer, with the leg named, or `None` when it did.
/// The two ends `run::stream_window` discards a window for: neither says anything about the gateway.
fn undriven_stream(leg: &str, o: &crate::http::SseOutcome) -> Option<(Absent, String)> {
    match &o.end {
        crate::http::SseEnd::RigExhausted(why) => Some((
            Absent::RigLimited,
            format!("this host could not open the {leg} leg's stream: {why}"),
        )),
        crate::http::SseEnd::RigRefused(why) => Some((
            Absent::HarnessError,
            format!("the harness would not send the {leg} leg's stream request: {why}"),
        )),
        _ => None,
    }
}

/// Why the two full streams leave nothing to difference, or `None` when both arrived. The gateway's leg
/// is judged whole before the mock's, so its own silence is never hidden behind a fault of ours.
fn unstreamed(
    gateway: &crate::http::SseOutcome,
    direct: &crate::http::SseOutcome,
) -> Option<(Absent, String)> {
    [
        ("the gateway", "gateway", gateway),
        ("the mock directly", "direct-to-mock", direct),
    ]
    .into_iter()
    .find_map(|(which, leg, o)| {
        // Asked first: read as a missing frame, our own exhausted ports publish as a gateway that does
        // not stream.
        if let Some(fault) = undriven_stream(leg, o) {
            return Some(fault);
        }
        let why = match o.status {
            Some(s) if !(200..300).contains(&s) => format!(
                ": it answered HTTP {s}, not 2xx, so what it sent is an error response rather than a \
                 stream to time"
            ),
            _ if o.frame_offsets_us.is_empty() => ", so there is nothing to difference".to_string(),
            _ => return None,
        };
        Some((
            Absent::NotMeasured,
            format!("no stream frame arrived from {which}{why}"),
        ))
    })
}

/// One leg's times to first event, over `STREAM_TTFT_SAMPLES` probes. A probe the peer did not answer
/// with a 2xx is lost, and the count says so; one this host could not drive ends the leg.
fn ttft_samples(
    leg: &str,
    mut probe: impl FnMut() -> crate::http::SseOutcome,
) -> Result<Vec<u64>, (Absent, String)> {
    let mut got = Vec::new();
    for _ in 0..STREAM_TTFT_SAMPLES {
        let o = probe();
        if let Some(fault) = undriven_stream(leg, &o) {
            return Err(fault);
        }
        if answered_2xx(&o) {
            got.extend(o.frame_offsets_us.first().copied());
        }
    }
    Ok(got)
}

/// This host stopped the TTFT probes, so every figure read off them says that. The gap figures come
/// from the two full streams, which did run, so they stand.
fn withhold_ttft(
    fields: &mut [(&'static str, Measurement<f64>)],
    (reason, why): &(Absent, String),
) {
    for (name, m) in fields {
        if name.contains("ttft") {
            *m = Measurement::absent_because(reason.clone(), why.as_str());
        }
    }
}

/// Why a cell has no time-to-plateau, in the words a reader sees.
///
/// IT NAMES THE SHAPE, because "no steady state" describes two opposite gateways. busbar
/// openai>openai ends its window at -0.43 MiB/min - still RELEASING memory - and read identically to
/// one still climbing toward a leak. `Shape` exists for exactly this distinction ("the opposite of a
/// leak, and it must never be labelled as one") and was being discarded one line before the sentence
/// that reaches the board.
///
/// Pure, so the wording can be tested: this string is the whole finding for a reader who never opens
/// the artifact.
fn no_plateau_detail(verdict: &crate::stats::Verdict) -> String {
    match verdict {
        crate::stats::Verdict::NotSteady { shape, .. } => format!(
            "memory was still {} when the {MEMORY_LOAD_S}s load window closed, so it has no \
             time-to-plateau; its rate is published beside this",
            match shape {
                crate::stats::Shape::Climbing => "climbing",
                crate::stats::Shape::Falling => "falling - releasing memory, not leaking it",
                crate::stats::Shape::Oscillating =>
                    "oscillating with no net trend - it returns to where it was, which is not a leak",
            }
        ),
        crate::stats::Verdict::Steady { .. } => {
            "the full load window settled, but no mid-load check had read it flat, so when it \
             settled is not known"
                .to_string()
        }
        crate::stats::Verdict::Undecidable(cause) => format!(
            "no steady state could be judged, so there is no time-to-plateau: {}",
            cause.detail("settle window")
        ),
    }
}

/// `memory_time_to_plateau_s`: WHEN the load window first read flat, published only beside a FINAL
/// verdict that it settled. The mid-load reading is kept going on purpose (see the load loop), so a
/// cell that read flat at 90s and climbed for 200 more ends `NotSteady`; publishing its 90s beside
/// `memory_plateaued = 0` stated two contradictory facts about one window (36 cells on the August
/// board did exactly that).
fn time_to_plateau(settled_at: Option<i64>, verdict: &crate::stats::Verdict) -> Measurement<f64> {
    match settled_at {
        Some(t) if verdict.is_steady() => Measurement::Measured(t as f64),
        // Reason strings ride into the board's tooltips verbatim, so this states what the window
        // measured and names the shape ("no steady state" describes opposite gateways: one still
        // releasing memory and one still climbing).
        _ => Measurement::absent_because(
            match verdict {
                crate::stats::Verdict::Undecidable(cause) => cause.absent_kind(),
                _ => Absent::NotMeasured,
            },
            no_plateau_detail(verdict),
        ),
    }
}

/// `memory_recovered_mib`: the median of the trailing `MEMORY_RECOVERY_MEDIAN_S` of the series, and
/// only of readings taken AFTER the load stopped (`load_end_s`, on the series' clock). If no
/// reading succeeded during recovery the trailing samples are load-phase readings, and publishing
/// them as "recovered" would label a loaded process as one at rest.
fn recovered_median(taken: &[crate::stats::Sample], load_end_s: f64) -> Measurement<f64> {
    let cut = (taken.last().map(|s| s.t_s).unwrap_or(0.0) - MEMORY_RECOVERY_MEDIAN_S as f64)
        .max(load_end_s);
    let tail: Vec<f64> = taken
        .iter()
        .filter(|s| s.t_s >= cut)
        .map(|s| s.mib)
        .collect();
    if tail.is_empty() {
        return Measurement::absent_because(
            Absent::NotMeasured,
            format!(
                "no reading of the process tree succeeded in the {MEMORY_RECOVERY_S}s after the load \
                 stopped, so there is no recovered figure"
            ),
        );
    }
    crate::stats::median(&tail)
}

impl Metric for Cost {
    fn name(&self) -> &'static str {
        "cost"
    }

    fn fields(&self) -> &'static [&'static str] {
        &[
            "cpu_us_per_request",
            "rps_per_cpu_second",
            "cost_window_conc",
            "cost_window_ok",
            "cost_window_rps",
            "cost_core_utilisation",
            "cost_threads",
            "cost_nonvol_ctxt_per_request",
            "cost_majflt",
        ]
    }

    fn measure(&self, ctx: &CellCtx<'_>) -> Measured {
        // The same request every other window on this cell drives, from the same helpers: a cost
        // measured against a different question is not this cell's cost.
        let model = crate::run::model_for(ctx.cfg, &ctx.id.egress);
        let body = ctx.dialect.body(&model);
        let path = crate::run::path_for(ctx.cfg, ctx.dialect, &ctx.id.egress);
        let headers = crate::run::headers_for(ctx.cfg, ctx.dialect, &ctx.id.egress);

        let (stats, cost, util, span_s) = crate::run::load_window_costed(
            ctx.cfg,
            &path,
            &body,
            &headers,
            COST_WINDOW_CONCURRENCY,
        );

        let stats = match chargeable_window(stats) {
            Ok(stats) => stats,
            Err((reason, why)) => {
                return group_absences(
                    self,
                    reason,
                    &format!(
                        "the c={COST_WINDOW_CONCURRENCY} window has no cost to charge against: {why}"
                    ),
                );
            }
        };

        let (charged, charged_rps) = charged_load(&stats, span_s);
        let mut f: Filled = vec![
            ("cpu_us_per_request", cost.cpu_us_per_request),
            ("rps_per_cpu_second", cost.rps_per_cpu_second),
            (
                "cost_window_conc",
                Measurement::Measured(f64::from(COST_WINDOW_CONCURRENCY)),
            ),
            // THE WINDOW'S OWN LOAD, published so the cost is CHECKABLE.
            //
            // Without these, `cpu_us_per_request` is unverifiable: it can only be re-derived from the
            // request count it was divided by, and that count lived nowhere. Auditing the first
            // cost-carrying snapshot, I could not tell whether a low utilisation meant the gateway
            // was cheap or the window had simply carried less load than the sweep's rung at the same
            // concurrency - two opposite readings of the same number, with nothing in the artifact to
            // separate them. Every published number must re-derive from what is published beside it.
            ("cost_window_ok", Measurement::Measured(charged)),
            ("cost_window_rps", Measurement::Measured(charged_rps)),
            // THE READING THAT SAYS WHETHER THE PEAK IS A CEILING. At ~1.0 the gateway had filled the
            // cores it was given and the throughput number is a wall; well below it, the limit is
            // somewhere else and the peak means something else.
            ("cost_core_utilisation", util),
            ("cost_threads", cost.threads_end),
            ("cost_nonvol_ctxt_per_request", cost.nonvol_ctxt_per_request),
            ("cost_majflt", cost.majflt),
        ];
        // A SWAPPING BOX IS NOT A SLOW GATEWAY. Major faults mean pages came from disk during the
        // window, so what was timed is the disk. The numbers still publish - a reader must see why the
        // row looks wrong rather than find a hole - but the cost figures are re-flagged as a HARNESS
        // fault so nothing ranks on them.
        if cost.swapped {
            let why = "the box took major page faults during this window, so it was swapping and \
                       this cost describes the disk rather than the gateway"
                .to_string();
            for (name, m) in f.iter_mut() {
                if matches!(*name, "cpu_us_per_request" | "rps_per_cpu_second") {
                    *m = Measurement::absent_because(Absent::HarnessError, why.clone());
                }
            }
        }
        f.into()
    }
}

#[cfg(test)]
mod tests {
    /* A GATEWAY HANDING MEMORY BACK MUST NEVER READ LIKE ONE LEAKING IT.

    39 cells on the 2026-08-03 board carry no time-to-plateau, and they got one sentence between
    them: "memory reached no steady state inside the load cap". busbar has the most (11), and its
    openai>openai cell ends the window at -0.43 MiB/min - RELEASING memory - which is the opposite
    of the reading that sentence invites. `Shape` already separated these three cases; the string
    a reader actually sees did not. */
    #[test]
    fn the_no_plateau_reason_says_which_way_memory_was_moving() {
        use crate::stats::{Shape, Verdict};
        let rate = crate::measurement::Measurement::Measured(-0.43);
        let falling = no_plateau_detail(&Verdict::NotSteady {
            growth_rate_mib_per_min: rate.clone(),
            shape: Shape::Falling,
        });
        assert!(falling.contains("falling"), "{falling}");
        assert!(
            falling.contains("not leaking it"),
            "a falling gateway must be told apart from a leak: {falling}"
        );

        let climbing = no_plateau_detail(&Verdict::NotSteady {
            growth_rate_mib_per_min: rate.clone(),
            shape: Shape::Climbing,
        });
        assert!(climbing.contains("climbing"), "{climbing}");
        assert!(
            !climbing.contains("not leaking"),
            "a climbing gateway must NOT be excused: {climbing}"
        );

        let osc = no_plateau_detail(&Verdict::NotSteady {
            growth_rate_mib_per_min: rate,
            shape: Shape::Oscillating,
        });
        assert!(osc.contains("oscillating"), "{osc}");
        assert!(osc.contains("returns to where it was"), "{osc}");

        // The three must not read alike: that identical wording is the whole defect.
        assert_ne!(falling, climbing);
        assert_ne!(falling, osc);
        assert_ne!(climbing, osc);

        // A window that could not be JUDGED is a different claim from one that moved, and keeps the
        // wording that says so rather than borrowing a shape it never established.
        let undecidable = no_plateau_detail(&Verdict::Undecidable(
            crate::stats::Undecidable::WindowTooShort,
        ));
        assert!(undecidable.contains("no steady state"), "{undecidable}");
        assert!(
            !undecidable.contains("climbing") && !undecidable.contains("falling"),
            "{undecidable}"
        );
    }

    // AN ERROR EVENT IS NOT A FIRST TOKEN. A refusal sent with an event-stream content type still
    // carries frames; its offset must not enter the TTFT sample set.
    #[test]
    fn a_ttft_probe_counts_only_when_it_was_answered_2xx() {
        let probe = |status: Option<u16>| crate::http::SseOutcome {
            status,
            frames: vec!["{\"error\":\"rate limited\"}".to_string()],
            frame_offsets_us: vec![120],
            content_frames: 1,
            end: crate::http::SseEnd::FrameBudgetReached,
        };
        assert!(answered_2xx(&probe(Some(200))));
        assert!(answered_2xx(&probe(Some(204))));
        for s in [Some(401), Some(429), Some(503), Some(302), None] {
            assert!(!answered_2xx(&probe(s)), "{s:?} is not a stream to time");
        }
    }

    // A STREAM OUR OWN HOST NEVER OPENED published "no stream frame arrived from the gateway", which the
    // board shows in red as the gateway failing to stream.
    #[test]
    fn a_stream_the_rig_never_opened_is_the_rigs_fault_and_names_its_leg() {
        use crate::http::SseEnd;
        let ended = |status: Option<u16>, end: SseEnd| crate::http::SseOutcome {
            status,
            frames: Vec::new(),
            frame_offsets_us: if status.is_some() { vec![120] } else { vec![] },
            content_frames: 0,
            end,
        };
        let exhausted = || ended(None, SseEnd::RigExhausted("EADDRNOTAVAIL".into()));
        let (kind, why) = undriven_stream("gateway", &exhausted()).expect("our ports ran out");
        assert_eq!(kind, Absent::RigLimited);
        assert!(
            why.contains("gateway leg") && why.contains("EADDRNOTAVAIL"),
            "{why}"
        );
        for theirs in [
            SseEnd::ConnectionFailed("refused".into()),
            SseEnd::StreamClosed,
            SseEnd::Timeout,
        ] {
            assert_eq!(undriven_stream("gateway", &ended(None, theirs)), None);
        }

        // The gateway's own silence, or its own refusal, comes before a fault of ours on the mock's leg.
        let streamed = || ended(Some(200), SseEnd::StreamClosed);
        let silent = crate::http::SseOutcome {
            frame_offsets_us: Vec::new(),
            ..streamed()
        };
        for theirs in [&silent, &ended(Some(503), SseEnd::StreamClosed)] {
            let (kind, why) = unstreamed(theirs, &exhausted()).expect("no stream to time");
            assert_eq!(kind, Absent::NotMeasured, "{why}");
            assert!(
                why.starts_with("no stream frame arrived from the gateway"),
                "{why}"
            );
        }
        let (kind, why) = unstreamed(&streamed(), &exhausted()).expect("no reference");
        assert_eq!(kind, Absent::RigLimited);
        assert!(why.contains("direct-to-mock leg"), "{why}");
        assert_eq!(unstreamed(&streamed(), &streamed()), None);

        // A lost probe costs weight and is counted; one the rig stopped ends the leg.
        let served = || ended(Some(200), SseEnd::FrameBudgetReached);
        let mut n = 0;
        let shed = ttft_samples("gateway", || {
            n += 1;
            if n == 1 {
                ended(Some(429), SseEnd::FrameBudgetReached)
            } else {
                served()
            }
        });
        assert_eq!(shed.map(|v| v.len()), Ok(STREAM_TTFT_SAMPLES - 1));
        let mut asked = 0;
        let stopped = ttft_samples("direct-to-mock", || {
            asked += 1;
            if asked < 3 {
                served()
            } else {
                exhausted()
            }
        });
        let fault = stopped.expect_err("the third probe never left this host");
        assert_eq!(fault.0, Absent::RigLimited);
        assert!(fault.1.contains("direct-to-mock leg"), "{}", fault.1);
        assert_eq!(
            asked, 3,
            "the rest would be taken on the same exhausted host"
        );

        // And only what was read off the probes is withheld for it.
        let mut fields: Filled = Streaming
            .fields()
            .iter()
            .map(|f| (*f, Measurement::Measured(1.0)))
            .collect();
        withhold_ttft(&mut fields, &fault);
        for (name, m) in &fields {
            if name.contains("ttft") {
                assert_eq!(m.reason(), Some(&Absent::RigLimited), "{name}");
            } else {
                assert_eq!(m.copied(), Some(1.0), "{name} came from a stream that ran");
            }
        }
    }

    // The same through the group itself: a credential the harness will not put on the wire stops the
    // request before any connection is made, so nothing here is the gateway's doing.
    #[test]
    fn a_stream_request_the_harness_would_not_send_is_never_the_gateways_silence() {
        let mut cfg = a_config();
        cfg.auth = "t\r\nx-injected: yes".into();
        let id = CellId::new("openai", "openai");
        let produced = Streaming.measure(&ctx_for(&cfg, &id));
        assert_eq!(produced.fields.len(), Streaming.fields().len());
        for (name, m) in &produced.fields {
            assert_eq!(m.reason(), Some(&Absent::HarnessError), "{name}: {m:?}");
            let d = m.detail().unwrap_or_default();
            assert!(d.contains("gateway leg"), "{name}: {d}");
            assert!(!d.contains("no stream frame arrived"), "{name}: {d}");
        }
    }

    /* A TIME-TO-PLATEAU IS ONLY PUBLISHED BESIDE A WINDOW THAT SETTLED. The load loop notes the
    first flat mid-load reading and keeps loading; a cell that read flat at 90s and then climbed for
    200 more ends `NotSteady`, and it published `memory_time_to_plateau_s = 90` beside
    `memory_plateaued = 0` - two contradictory facts about one window. */
    #[test]
    fn a_time_to_plateau_needs_the_final_verdict_to_have_settled() {
        use crate::measurement::{Absent, Measurement};
        use crate::stats::{Shape, Undecidable, Verdict};
        let steady = Verdict::Steady {
            growth_rate_mib_per_min: Measurement::Measured(0.1),
        };
        assert_eq!(time_to_plateau(Some(90), &steady).copied(), Some(90.0));

        let climbed_after = Verdict::NotSteady {
            growth_rate_mib_per_min: Measurement::Measured(2.0),
            shape: Shape::Climbing,
        };
        let t = time_to_plateau(Some(90), &climbed_after);
        assert_eq!(
            t.copied(),
            None,
            "a mid-load flat reading must not survive a final NotSteady verdict"
        );
        assert!(t.detail().is_some_and(|d| d.contains("climbing")), "{t:?}");

        let unjudged =
            time_to_plateau(Some(90), &Verdict::Undecidable(Undecidable::WindowTooShort));
        assert_eq!(unjudged.copied(), None);
        assert_eq!(unjudged.reason(), Some(&Absent::NotMeasured));

        // An unjudgeable window carries ITS cause: a sample of ours that was not a number is our fault.
        let broken = time_to_plateau(
            Some(90),
            &Verdict::Undecidable(Undecidable::NonFiniteSample),
        );
        assert_eq!(broken.reason(), Some(&Absent::HarnessError));
        assert!(
            broken.detail().is_some_and(|d| d.contains("not finite")),
            "{broken:?}"
        );

        // Settled overall but never read flat mid-load: when it settled is unknown, not zero.
        let unknown = time_to_plateau(None, &steady);
        assert_eq!(unknown.copied(), None);
        assert_eq!(unknown.reason(), Some(&Absent::NotMeasured));
        assert!(
            unknown.detail().is_some_and(|d| d.contains("settled")),
            "{unknown:?}"
        );
    }

    /* RECOVERED IS READ FROM THE RECOVERY WINDOW, NEVER FROM THE LOAD. It was the median of the 30s
    before the series' LAST sample with no check where that sample fell, so a gateway whose tree
    stopped being readable once the load ended published its loaded readings as "recovered". */
    #[test]
    fn recovered_memory_comes_only_from_readings_taken_after_the_load_stopped() {
        use crate::measurement::Absent;
        let at = |t_s: f64, mib: f64| crate::stats::Sample { t_s, mib };
        // Load until t=300 at ~120 MiB, recovery from t=300 settling at ~10 MiB.
        let mut series: Vec<crate::stats::Sample> =
            (0..300).map(|t| at(f64::from(t), 120.0)).collect();
        let load_only = series.clone();
        series.extend((300..360).map(|t| at(f64::from(t), 10.0)));

        assert_eq!(recovered_median(&series, 300.0).copied(), Some(10.0));

        // No reading succeeded after t=300: the trailing samples are load readings, so there is no
        // recovered figure - before the fix this published 120 MiB as "recovered".
        let none = recovered_median(&load_only, 300.0);
        assert_eq!(none.copied(), None, "load readings published as recovered");
        assert_eq!(none.reason(), Some(&Absent::NotMeasured));

        // A recovery window with only a few late readings uses those alone, not the load before them.
        let mut sparse = load_only;
        sparse.push(at(355.0, 12.0));
        assert_eq!(recovered_median(&sparse, 300.0).copied(), Some(12.0));
    }

    // EVERY `Series` FIELD MUST SURVIVE THE ACCUMULATOR.
    //
    // `process_cell_with` merges each group's Series into the cell's with a hand-written chain, one
    // clause per field - and it had no clause for `idle_rss`. The memory group measured a full idle
    // window, returned it, and the accumulator dropped it, so `CellMemory.idle_rss_series` published
    // empty on every cell and the site's idle sparkline had nothing to draw. Nothing failed, because an
    // accumulator that forgets a field is indistinguishable from a group that produced none.
    //
    // This drives a metric that returns EVERY field populated and asserts every one arrives. A field
    // added to `Series` and forgotten in the merge now fails here instead of publishing silence.
    #[test]
    fn no_series_field_is_dropped_by_the_accumulator() {
        struct FullSeries;
        impl Metric for FullSeries {
            fn name(&self) -> &'static str {
                "full_series"
            }
            fn fields(&self) -> &'static [&'static str] {
                &[]
            }
            fn measure(&self, _ctx: &CellCtx<'_>) -> Measured {
                let rss = vec![crate::record::RssSample {
                    t_s: 1,
                    rss_mib: Measurement::Measured(10.0),
                }];
                let pt = || crate::record::SweepPoint {
                    conc: 1,
                    ok: Measurement::Measured(1_000),
                    rps: Measurement::Measured(10.0),
                    p99_us: Measurement::Measured(20),
                    fail: Measurement::Measured(0),
                };
                Measured {
                    fields: vec![],
                    series: Series {
                        frontier: Vec::new(),
                        sweep: vec![pt()],
                        sweep_sustained: vec![pt()],
                        rss: rss.clone(),
                        idle_rss: rss,
                        sweep_streams: vec![serde_json::Value::Null],
                        gateway_down: Some("stopped".to_string()),
                    },
                }
            }
        }
        let cfg = crate::run::test_fixture(
            "127.0.0.1:1".parse().expect("addr"),
            "127.0.0.1:1".parse().expect("addr"),
        );
        let id = crate::cell::CellId::new("openai", "openai");
        let ctx = CellCtx {
            cfg: &cfg,
            id: &id,
            dialect: crate::ingress::Dialect::Openai,
            min_conc: 1,
            max_conc: 2,
        };
        let metrics: Vec<&dyn Metric> = vec![&FullSeries];
        let (_fields, series, _timings) = process_cell_with(&ctx, &metrics);
        assert!(!series.sweep.is_empty(), "sweep was dropped");
        assert!(
            !series.sweep_sustained.is_empty(),
            "sweep_sustained was dropped"
        );
        assert!(!series.rss.is_empty(), "rss was dropped");
        assert!(
            !series.idle_rss.is_empty(),
            "idle_rss was dropped - this is the field that was silently discarded on every cell"
        );
        assert!(
            !series.sweep_streams.is_empty(),
            "sweep_streams was dropped"
        );
        assert_eq!(series.gateway_down.as_deref(), Some("stopped"));
    }

    // A SIX-SECOND WINDOW CANNOT SETTLE A SIXTY-SECOND QUESTION.
    //
    // `stats::window` selects by timestamp, so a series only six seconds long yields a "sixty second
    // window" holding six seconds of data - and `plateau_check`'s `n < 4` guard waves it through,
    // because at ten readings a second six seconds is sixty samples. Those six seconds were then
    // judged against thresholds chosen for a full minute, and a gateway still climbing slowly barely
    // drifts across six seconds, so the FIRST load window could declare a plateau and publish a steady
    // state the gateway had not reached.
    #[test]
    fn a_plateau_verdict_needs_a_window_that_actually_lasted() {
        assert!(
            !super::window_is_long_enough(6.0),
            "six seconds cannot answer a question posed over sixty"
        );
        assert!(
            !super::window_is_long_enough(super::MEMORY_PLATEAU_WINDOW_S - 0.1),
            "just short is still short: the thresholds were chosen for the full span"
        );
        assert!(
            super::window_is_long_enough(super::MEMORY_PLATEAU_WINDOW_S),
            "the full window is exactly what the thresholds were calibrated on"
        );
        assert!(super::window_is_long_enough(300.0), "and longer is fine");
    }

    // A FROZEN SERIES MUST NOT READ AS A SETTLED GATEWAY.
    //
    // A frozen tail has zero drift and zero spread, which is exactly what steady looks like. The
    // discriminator is growth: at ten readings a second a LIVE sampler adds samples between windows,
    // and a genuinely settled gateway still produces new samples that happen to be flat.
    #[test]
    fn a_frozen_rss_series_is_not_a_settled_gateway() {
        assert!(
            !super::steady_is_believable(120, 120),
            "a series that did not grow between windows is the sampler's death, not the gateway's calm"
        );
        assert!(
            !super::steady_is_believable(120, 119),
            "a series that SHRANK cannot be evidence of anything"
        );
        assert!(
            super::steady_is_believable(120, 121),
            "one new sample is a live sampler, and a settled gateway still produces flat samples"
        );
        assert!(
            super::steady_is_believable(0, 40),
            "the first window has nothing to compare against and must be allowed to settle"
        );
    }

    // WHOSE DEATH FROZE IT decides whose failure is published: the gateway's exit is a finding about
    // the gateway, the sampler's is ours.
    #[test]
    fn a_frozen_series_names_the_gateways_exit_apart_from_our_samplers_death() {
        let (reason, why) = super::exited_under_load(false, false, 120)
            .expect("a live sampler that can no longer read the tree has watched the process go");
        assert_eq!(reason, Absent::NotMeasured);
        assert!(why.contains("process exited"), "{why}");
        assert!(why.contains("120"), "{why}");

        for tree_readable in [true, false] {
            assert!(
                super::exited_under_load(true, tree_readable, 120).is_none(),
                "a finished sampler thread is our failure whatever became of the gateway"
            );
        }
        assert!(super::exited_under_load(false, true, 120).is_none());
    }

    // THE PEAK IS THE PEAK UNDER LOAD. The sampler keeps running through the recovery minute, so an
    // unbounded maximum published a spike taken with no load as the figure under load.
    #[test]
    fn the_peak_is_read_from_the_load_and_never_from_the_recovery_after_it() {
        let at = |t_s: f64, mib: f64| crate::stats::Sample { t_s, mib };
        let series = [at(1.0, 50.0), at(2.0, 80.0), at(3.0, 60.0), at(4.0, 500.0)];
        assert_eq!(super::peak_under_load(&series, 3.0), Some(80.0));
        assert_eq!(super::peak_under_load(&series, 0.5), None);
    }

    // A LOAD THE RIG DID NOT DRIVE STANDS BEHIND NO NUMBER, and neither does one that did no work.
    #[test]
    fn a_window_the_rig_did_not_drive_is_refused_with_the_rigs_own_cause() {
        let ok = crate::gen::GenStats {
            ok: 900,
            fail: 3,
            ..Default::default()
        };
        assert_eq!(
            driven_window(Some(ok.clone())).map(|w| w.ok),
            Ok(900),
            "some failures alongside successes is still a load the rig drove"
        );

        let reason = |w: Option<crate::gen::GenStats>| driven_window(w).unwrap_err();
        assert_eq!(reason(None).0, Absent::HarnessError);
        let (kind, why) = reason(Some(crate::gen::GenStats {
            spawn_failed: true,
            ..ok.clone()
        }));
        assert_eq!(kind, Absent::RigLimited);
        assert!(why.contains("runtime could not be built"), "{why}");
        let (kind, why) = reason(Some(crate::gen::GenStats {
            rig_refused: 7,
            ..ok
        }));
        assert_eq!(kind, Absent::RigLimited);
        assert!(why.contains("refused 7 of its own"), "{why}");
    }

    // ONE REFUSAL OF OURS MUST NOT HIDE FOUR THOUSAND OF THE GATEWAY'S, so the counts travel with it. Our
    // own are taken off `fail`, and the words are not the pair the board paints as a gateway failure.
    #[test]
    fn a_window_with_our_own_refusals_still_says_what_the_other_requests_did() {
        let (_, why) = driven_window(Some(crate::gen::GenStats {
            ok: 3,
            fail: 4_001,
            rig_refused: 1,
            ..Default::default()
        }))
        .unwrap_err();
        assert!(why.contains("refused 1 of its own"), "{why}");
        assert!(why.contains("3 succeeded and 4000 failed"), "{why}");
        assert!(!why.contains(" ok, "), "{why}");
    }

    #[test]
    fn a_load_that_completed_nothing_says_how_much_it_failed() {
        assert_eq!(nothing_served(1, 5_000), None);
        let (kind, why) = nothing_served(0, 41).expect("no success is no load");
        assert_eq!(kind, Absent::NotMeasured);
        assert!(why.contains("41 failed"), "{why}");
    }

    // COST IS CPU DIVIDED BY COMPLETED WORK, so a window the rig cut short, one that completed nothing
    // and one with failures in it are all refused, each for its own reason.
    #[test]
    fn a_cost_is_charged_only_against_a_clean_window_that_did_work() {
        let stats = |ok: u64, fail: u64| crate::gen::GenStats {
            ok,
            fail,
            ..Default::default()
        };
        assert_eq!(chargeable_window(Some(stats(10, 0))).map(|w| w.ok), Ok(10));

        let refused = |w: crate::gen::GenStats| {
            chargeable_window(Some(w)).expect_err("this window must not carry a cost")
        };
        let (kind, why) = refused(stats(0, 0));
        assert_eq!(kind, Absent::NotMeasured);
        assert!(why.contains("completed no request"), "{why}");
        let (kind, why) = refused(stats(10, 2));
        assert_eq!(kind, Absent::NotMeasured);
        assert!(why.contains("2 failure(s) alongside 10"), "{why}");
        // Requests that all outlasted the window were still served, and their CPU is in the counters.
        let late = crate::gen::GenStats {
            late_ok: 8,
            ..stats(0, 0)
        };
        assert_eq!(chargeable_window(Some(late)).map(|w| w.answered()), Ok(8));
        // The rig's fault wins over what the window happened to complete.
        let (kind, _) = refused(crate::gen::GenStats {
            rig_refused: 1,
            ..stats(10, 0)
        });
        assert_eq!(kind, Absent::RigLimited);
        let (kind, _) = refused(crate::gen::GenStats {
            spawn_failed: true,
            ..stats(0, 0)
        });
        assert_eq!(kind, Absent::RigLimited);
        assert_eq!(chargeable_window(None).unwrap_err().0, Absent::HarnessError);
    }

    // THE THREE COST FIELDS RE-DERIVE THE PINNED CORES, which is how a reader checks them. The requests
    // still running when the window closed are in the CPU, so they are in the divisor and in the rate.
    #[test]
    fn a_cost_window_whose_requests_outlast_it_still_re_derives_the_pinned_cores() {
        // 900 answered in a 6 s window and 100 in the 2 s after it, on four cores that were half busy.
        let stats = crate::gen::GenStats {
            ok: 900,
            late_ok: 100,
            elapsed_s: 6.0,
            ..Default::default()
        };
        let read_at = |cpu_jiffies: u64| {
            Measurement::Measured(crate::procsample::Counters {
                cpu_jiffies,
                ..Default::default()
            })
        };
        let span_s = 8.0;
        let (cost, util) =
            crate::run::charge_window(Some(&stats), &read_at(50), &read_at(1_650), span_s, 4);
        assert_eq!(cost.cpu_us_per_request.copied(), Some(16_000.0));
        assert_eq!(util.copied(), Some(0.5));

        let (requests, rps) = charged_load(&stats, span_s);
        assert_eq!((requests, rps), (1_000.0, 125.0));
        assert_eq!(rps * 16_000.0 / 1e6 / 0.5, 4.0);
        assert_eq!(stats.rps(), 150.0, "the window's own rate is untouched");

        // A slow gateway's rate keeps its fraction, or the core count would not come back out of it.
        let slow = crate::gen::GenStats {
            late_ok: 12,
            ..Default::default()
        };
        assert_eq!(charged_load(&slow, 8.0), (12.0, 1.5));
    }

    // ── the frontier of an interrupted sweep ────────────────────────────────────────────────────

    fn window_at(concurrency: u32, rps: f64, p99_us: u64, fail: u64) -> crate::search::ProbedPoint {
        crate::search::ProbedPoint {
            concurrency,
            passed: fail == 0,
            value: rps,
            reading: Some(crate::search::Reading {
                p99_us: Some(p99_us),
                ok: 1_000,
                fail,
            }),
        }
    }

    fn frontier_of(
        points: Vec<crate::search::ProbedPoint>,
        stopped_at: Option<u32>,
    ) -> Vec<crate::record::FrontierReading> {
        frontier_for_perf(&crate::run::CellPerf {
            points,
            interrupted: stopped_at.map(|conc| crate::run::SweepInterruption {
                conc,
                reason: Absent::RigLimited,
                cause: "this host refused 3 of its own connections".to_string(),
            }),
        })
    }

    const INTERRUPTED: &str = "sweep interrupted by the rig at c=";

    // NO WINDOW IS NOT A GATEWAY THAT FAILED EVERY WINDOW. A sweep the rig stopped before its first
    // window published "no concurrency served every request" about a gateway nobody had asked.
    #[test]
    fn a_sweep_stopped_before_its_first_window_publishes_the_interruption_and_nothing_else() {
        for r in frontier_of(Vec::new(), Some(1)) {
            assert_eq!(r.rps.reason(), Some(&Absent::RigLimited), "{r:?}");
            let d = r.rps.detail().unwrap_or_default();
            assert!(d.contains("no window was measured"), "{d}");
            assert!(d.contains("c=1"), "{d}");
            let fd = r.first_disqualified_conc.detail().unwrap_or_default();
            assert!(fd.starts_with(INTERRUPTED), "{fd}");
            assert!(!r.lower_bound, "an absence is not a floor under anything");
        }
    }

    // A RUNG THE RIG CUT SHORT IS NEITHER UNTESTED NOR A BOUNDARY. Its finished windows are kept, so
    // the winner can sit on it; its missing ones might have held, so one bad window there proves
    // nothing. The audit scripts recognise such a sweep by the opening words, so they are pinned.
    #[test]
    fn a_rung_the_rig_cut_short_may_win_but_is_never_the_boundary() {
        let at = |r: &[crate::record::FrontierReading], bound: Option<i64>| {
            r.iter()
                .find(|x| x.p99_bound_us == bound)
                .cloned()
                .expect("every declared bound is published")
        };

        // The first c=4 window finished and was the fastest; the second never ran.
        let won = frontier_of(
            vec![window_at(2, 100.0, 500, 0), window_at(4, 200.0, 600, 0)],
            Some(4),
        );
        let r = at(&won, None);
        assert_eq!(r.concurrency.copied(), Some(4));
        assert!(r.lower_bound);
        let d = r.first_disqualified_conc.detail().unwrap_or_default();
        assert!(d.starts_with(INTERRUPTED), "{d}");
        assert!(d.contains("c=4 was not completed"), "{d}");
        assert!(
            !d.contains("at or above"),
            "a window at c=4 WAS measured: {d}"
        );

        // The first c=4 window failed: with two windows missing that is no boundary, and the
        // interruption must still be named somewhere.
        let failed = frontier_of(
            vec![window_at(2, 100.0, 500, 0), window_at(4, 200.0, 600, 9)],
            Some(4),
        );
        let r = at(&failed, None);
        assert_eq!(r.concurrency.copied(), Some(2));
        let d = r.first_disqualified_conc.detail().unwrap_or_default();
        assert!(d.starts_with(INTERRUPTED), "{d}");

        // A rung BELOW the stop had all its windows, so it stays a measured boundary.
        let below = frontier_of(
            vec![
                window_at(2, 100.0, 500, 0),
                window_at(4, 200.0, 1_500, 0),
                window_at(8, 300.0, 1_600, 0),
            ],
            Some(8),
        );
        assert_eq!(
            at(&below, Some(1_000)).first_disqualified_conc.copied(),
            Some(4)
        );
        assert!(
            below.iter().all(|r| r.lower_bound),
            "the looser bounds never reached a boundary, so the stop is recorded and every rate is a floor"
        );

        // And a bound nothing met names the interruption the same way.
        let none_met = frontier_of(vec![window_at(2, 100.0, 9_000, 0)], Some(4));
        let r = at(&none_met, Some(1_000));
        assert_eq!(r.rps.reason(), Some(&Absent::BoundNotMet));
        let d = r.first_disqualified_conc.detail().unwrap_or_default();
        assert!(d.starts_with(INTERRUPTED), "{d}");
    }

    // A STOP ABOVE EVERY BOUNDARY COST THE FRONTIER NOTHING. No reading names it, and a floor with no
    // reason beside it is one the audit scripts and the site refuse.
    #[test]
    fn a_stop_above_every_boundary_leaves_the_rates_as_ceilings() {
        // Two of three windows failed requests at c=4, so the climb went on for the third and the rig
        // stopped it at c=8.
        let stopped = frontier_of(
            vec![
                window_at(1, 100.0, 500, 0),
                window_at(2, 200.0, 600, 0),
                window_at(4, 300.0, 700, 3),
                window_at(4, 300.0, 700, 0),
                window_at(4, 300.0, 700, 5),
            ],
            Some(8),
        );
        assert_eq!(stopped.len(), crate::frontier::P99_BOUNDS_US.len() + 1);
        for r in &stopped {
            assert_eq!(r.rps.copied(), Some(200.0), "{r:?}");
            assert_eq!(r.first_disqualified_conc.copied(), Some(4), "{r:?}");
            assert!(!r.lower_bound, "{r:?}");
        }
    }

    // A RATE THAT TURNED OVER DID NOT RUN OUT OF RANGE. Both cases leave no boundary, and only one of
    // them is a floor.
    #[test]
    fn a_missing_boundary_says_whether_the_sweep_ran_out_or_the_rate_turned_over() {
        let detail = |points| {
            let f = frontier_of(points, None);
            let r = f.last().cloned().expect("the unbounded reading");
            (
                r.lower_bound,
                r.first_disqualified_conc
                    .detail()
                    .unwrap_or_default()
                    .to_string(),
            )
        };
        let (floor, why) = detail(vec![
            window_at(2, 100.0, 500, 0),
            window_at(4, 200.0, 600, 0),
        ]);
        assert!(floor);
        assert!(why.contains("ran out of range"), "{why}");
        let (floor, why) = detail(vec![
            window_at(2, 200.0, 500, 0),
            window_at(4, 100.0, 600, 0),
        ]);
        assert!(!floor);
        assert!(!why.contains("ran out of range"), "{why}");
        assert!(why.contains("peaked here"), "{why}");
    }

    use super::*;

    /// A group that lies: it declares two fields and returns one. The engine must fill the gap with
    /// an absence carrying a reason, never leave the key out, because a missing key and a null are
    /// different statements and only one of them is true.
    struct Forgetful;
    impl Metric for Forgetful {
        fn name(&self) -> &'static str {
            "forgetful"
        }
        fn fields(&self) -> &'static [&'static str] {
            &["present", "forgotten"]
        }
        fn measure(&self, _ctx: &CellCtx<'_>) -> Measured {
            let f: Filled = vec![("present", Measurement::Measured(1.0))];
            f.into()
        }
    }

    fn ctx_for<'a>(cfg: &'a RunConfig, id: &'a CellId) -> CellCtx<'a> {
        CellCtx {
            cfg,
            id,
            dialect: Dialect::Openai,
            min_conc: 1,
            max_conc: 2,
        }
    }

    fn a_config() -> RunConfig {
        RunConfig {
            probe_timeout: std::time::Duration::from_millis(1),
            ..crate::run::test_fixture(
                "127.0.0.1:1"
                    .parse()
                    .expect("a literal loopback address parses"),
                "127.0.0.1:2"
                    .parse()
                    .expect("a literal loopback address parses"),
            )
        }
    }

    #[test]
    fn a_declared_field_that_a_group_does_not_return_becomes_an_absence_not_a_missing_key() {
        let cfg = a_config();
        let id = CellId::new("openai", "openai");
        let ctx = ctx_for(&cfg, &id);

        let (out, _, _) = process_cell_with(&ctx, &[&Forgetful]);

        assert!(
            out.contains_key("forgotten"),
            "the key must exist even though the group skipped it"
        );
        assert_eq!(out["forgotten"].reason(), Some(&Absent::NotMeasured));
        assert!(
            out["forgotten"]
                .detail()
                .is_some_and(|d| d.contains("forgetful")),
            "the absence must name the group that failed to fill it: {:?}",
            out["forgotten"].detail()
        );
        assert_eq!(out["present"].value(), Some(&1.0));
    }

    /// The list is the engine's measurement surface, so a group appearing in it twice, or two groups
    /// claiming the same artifact field, would publish one number under two procedures.
    #[test]
    fn no_two_groups_claim_the_same_artifact_field() {
        let mut seen: BTreeMap<&'static str, &'static str> = BTreeMap::new();
        for m in METRICS {
            for f in m.fields() {
                if let Some(other) = seen.insert(f, m.name()) {
                    panic!("field {f} is claimed by both {other} and {}", m.name());
                }
            }
        }
        assert!(
            !seen.is_empty(),
            "the engine must declare at least one metric"
        );
    }

    /// Every group must be OBSERVABLE - it declares scalar fields, or it fills a series lane.
    ///
    /// It used to demand scalar fields from every group, on the reasoning that a group with none is a
    /// procedure with no way to be observed. That reasoning is right and the test was too narrow: the
    /// `throughput` group's entire output is the FRONTIER, which is a sequence and so travels on the
    /// series rather than in `Filled` (see `frontier.rs`). It is observable - more so than the two
    /// scalars it replaced, since every reading carries its own evidence - just not through `fields()`.
    ///
    /// So the property is unchanged in spirit and widened in letter: a group must produce SOMETHING.
    /// The series-only exception is named explicitly rather than allowed by a blanket, so a group that
    /// silently stops filling anything still fails here.
    const SERIES_ONLY_GROUPS: &[&str] = &["throughput"];

    #[test]
    fn every_group_declares_what_it_fills() {
        for m in METRICS {
            assert!(!m.name().is_empty());
            if SERIES_ONLY_GROUPS.contains(&m.name()) {
                assert!(
                    m.fields().is_empty(),
                    "{} is listed series-only but declares scalar fields - one or the other is stale",
                    m.name()
                );
                continue;
            }
            assert!(!m.fields().is_empty(), "{} declares no fields", m.name());
        }
    }

    // IDLE MUST COME FROM A PROCESS AT REST.
    //
    // METRICS runs Throughput before Memory on the same process, so by the time Memory reads RSS the
    // gateway has just been driven through a full peak-finding sweep, and a post-load reading
    // published as "idle" would badly overstate a cold process's footprint.
    //
    // When the harness does not own the gateway's lifetime (relaunch: None) it cannot put it back at
    // rest, and the only honest answer is an absence carrying that reason - never the post-load
    // number. This pins the absence so the polluted reading cannot come back as a silent default.
    //
    // A live marker process stands in for the gateway tree, so the group really reaches that arm. The
    // load generator is pinned to a core list no `taskset` accepts, so the load never runs and the same
    // pass pins what THAT publishes: every under-load field is our failure, and none is a number.
    #[test]
    fn an_unowned_gateway_has_no_idle_figure_and_an_undriven_load_has_no_loaded_ones() {
        let Some((mut child, mut cfg)) = a_stand_in_gateway("memory-unowned") else {
            return;
        };
        cfg.load_cores = Some("not-a-core-list".into());

        let id = CellId::new("openai", "openai");
        let started = std::time::Instant::now();
        let produced = Memory.measure(&ctx_for(&cfg, &id));
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            started.elapsed().as_secs() < MEMORY_RECOVERY_S,
            "there is nothing to recover from when no load ran"
        );
        assert_eq!(
            produced.series.gateway_down, None,
            "the gateway is still up, so the groups after this one have one to measure"
        );

        let filled: BTreeMap<_, _> = produced.fields.into_iter().collect();
        let idle = &filled["memory_idle_mib"];
        assert_eq!(
            idle.copied(),
            None,
            "idle must not be published from a process that served load"
        );
        assert!(
            idle.detail().unwrap_or_default().contains("does not own"),
            "the absence must say why it could not be taken: {idle:?}"
        );
        for field in Memory.fields() {
            if field.starts_with("memory_idle") {
                continue;
            }
            let m = &filled[field];
            assert_eq!(m.copied(), None, "{field}: no load ran");
            assert_eq!(m.reason(), Some(&Absent::HarnessError), "{field}");
            assert!(
                m.detail().unwrap_or_default().contains("memory load"),
                "{field}: {m:?}"
            );
        }
    }

    /// A live process standing in for a gateway the harness does not own, and the config that finds it.
    /// `None` without python3 or /proc: the field and CI are Linux, where these run for real.
    fn a_stand_in_gateway(tag: &str) -> Option<(std::process::Child, RunConfig)> {
        let python = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !python || !std::path::Path::new("/proc/self/status").exists() {
            eprintln!("skipping the {tag} case: no python3 or no /proc on this platform");
            return None;
        }
        let marker = format!("otb-test-{tag}-{}", std::process::id());
        let child = std::process::Command::new("python3")
            .args(["-c", "import time,sys; time.sleep(120)", &marker])
            .spawn()
            .expect("spawn a marker process to stand in for the gateway tree");
        let mut cfg = a_config();
        cfg.runtime = crate::manifest::Runtime::Native { proc_match: marker };
        assert!(
            cfg.relaunch.is_none(),
            "this fixture owns no gateway lifetime"
        );
        // Visible before the group runs, or the test would exercise the "no process tree" path.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !crate::rss::root_pid(&cfg.runtime).is_measured()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            crate::rss::root_pid(&cfg.runtime).is_measured(),
            "the marker process never became visible to root_pid"
        );
        Some((child, cfg))
    }

    type SharedChild = std::sync::Arc<std::sync::Mutex<std::process::Child>>;

    fn end(child: &SharedChild) {
        let mut c = child.lock().expect("the child's lock");
        let _ = c.kill();
        let _ = c.wait();
    }

    /// The memory group over a stand-in gateway and a scripted load, which may end it.
    fn memory_over(
        tag: &str,
        load_for: std::time::Duration,
        recover_for: std::time::Duration,
        mut window: impl FnMut(&SharedChild) -> Option<crate::gen::GenStats>,
    ) -> Option<Measured> {
        let (child, cfg) = a_stand_in_gateway(tag)?;
        let child: SharedChild = std::sync::Arc::new(std::sync::Mutex::new(child));
        let id = CellId::new("openai", "openai");
        let produced = Memory.observe(
            &ctx_for(&cfg, &id),
            std::time::Duration::ZERO,
            load_for,
            recover_for,
            |_path, _body, _headers| {
                // Long enough for the sampler to have read the tree.
                std::thread::sleep(std::time::Duration::from_millis(400));
                window(&child)
            },
        );
        end(&child);
        Some(produced)
    }

    fn a_served_window() -> Option<crate::gen::GenStats> {
        Some(crate::gen::GenStats {
            ok: 10,
            ..Default::default()
        })
    }

    // A GATEWAY THAT DIED UNDER THE MEMORY LOAD LEFT A DEAD PORT FOR FOUR MORE GROUPS, and a stream
    // search against one publishes a measured zero. Wherever in the load it went, memory names the exit
    // and the cell hears that there is no gateway.
    #[test]
    fn a_gateway_that_exits_under_the_memory_load_is_named_and_reported_down() {
        use std::time::Duration;
        let mut calls = 0;
        let mid_load = memory_over(
            "exit-mid-load",
            Duration::from_secs(60),
            Duration::ZERO,
            |c| {
                calls += 1;
                if calls > 1 {
                    end(c);
                }
                a_served_window()
            },
        );
        // One window only, so no later one could notice that the series had stopped.
        let last_window = memory_over("exit-last-window", Duration::ZERO, Duration::ZERO, |c| {
            end(c);
            a_served_window()
        });
        for produced in [mid_load, last_window].into_iter().flatten() {
            let down = produced.series.gateway_down.as_deref().unwrap_or_default();
            assert!(down.contains("process exited"), "{down}");
            for (name, m) in &produced.fields {
                if name.starts_with("memory_idle") {
                    continue;
                }
                assert_eq!(m.reason(), Some(&Absent::NotMeasured), "{name}: {m:?}");
                assert!(
                    m.detail()
                        .is_some_and(|d| d.contains("process exited during the memory load")),
                    "{name}: {m:?}"
                );
            }
        }

        // A load the rig could not drive keeps the rig's own reason, and the exit is still reported.
        let undriven = memory_over("exit-undriven", Duration::ZERO, Duration::ZERO, |c| {
            end(c);
            None
        });
        if let Some(produced) = undriven {
            assert!(produced.series.gateway_down.is_some());
            let peak = produced
                .fields
                .iter()
                .find(|(f, _)| *f == "memory_peak_mib");
            assert_eq!(
                peak.and_then(|(_, m)| m.reason()),
                Some(&Absent::HarnessError)
            );
        }
    }

    // AN EXIT IN THE RECOVERY MINUTE takes the recovered level with it and nothing else: the peak was
    // read from a process that carried the whole load.
    #[test]
    fn a_gateway_that_exits_after_the_load_keeps_its_peak_and_loses_its_recovery() {
        use std::time::Duration;
        let recover_for = Duration::from_secs(3);
        let gone = memory_over("exit-in-recovery", Duration::ZERO, recover_for, |c| {
            let c = std::sync::Arc::clone(c);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1_500));
                end(&c);
            });
            a_served_window()
        });
        let stayed = memory_over("stays-up", Duration::ZERO, recover_for, |_| {
            a_served_window()
        });
        let (Some(gone), Some(stayed)) = (gone, stayed) else {
            return;
        };
        assert!(gone.series.gateway_down.is_some());
        assert_eq!(stayed.series.gateway_down, None);
        let gone: BTreeMap<_, _> = gone.fields.into_iter().collect();
        let stayed: BTreeMap<_, _> = stayed.fields.into_iter().collect();
        for (fields, recovered) in [(&gone, false), (&stayed, true)] {
            assert!(
                fields["memory_peak_mib"].is_measured(),
                "{:?}",
                fields["memory_peak_mib"]
            );
            assert_eq!(
                fields["memory_recovered_mib"].is_measured(),
                recovered,
                "{:?}",
                fields["memory_recovered_mib"]
            );
        }
        let why = gone["memory_recovered_mib"].detail().unwrap_or_default();
        assert!(why.contains("exited after the memory load"), "{why}");
    }

    // The restart after an exit: a gateway that comes back is one the later groups may measure, and one
    // that does not ends the cell.
    #[test]
    fn a_gateway_that_exited_is_restarted_once_and_only_a_failed_restart_ends_the_cell() {
        let marker = format!("otb-test-bring-back-{}", std::process::id());
        let mut cfg = a_config();
        cfg.runtime = crate::manifest::Runtime::Native {
            proc_match: marker.clone(),
        };
        let unowned =
            bring_back(&cfg, "memory").expect("nothing matches the marker and nobody may start it");
        assert!(unowned.contains("not this harness's to start"), "{unowned}");
        assert!(unowned.contains("during the memory group"), "{unowned}");

        cfg.relaunch = Some(unlaunchable_spec(&marker));
        let failed = bring_back(&cfg, "streaming").expect("there is no such binary");
        assert!(failed.contains("could not be restarted"), "{failed}");
        assert!(failed.contains("during the streaming group"), "{failed}");

        let Some(spec) = a_launchable_spec(&marker) else {
            return;
        };
        cfg.relaunch = Some(spec);
        let back = bring_back(&cfg, "memory");
        let running = crate::rss::root_pid(&cfg.runtime);
        stop_owned(&cfg);
        assert_eq!(back, None, "it came back, so the cell goes on");
        assert!(running.is_measured(), "{running:?}");
    }

    /// A gateway the harness can really start: a listener that answers on its port and nothing more. `None`
    /// without taskset, which pins every native launch, or without python3 or /proc.
    fn a_launchable_spec(marker: &str) -> Option<crate::launch::LaunchSpec> {
        let has = |program: &str| {
            std::process::Command::new(program)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !has("taskset") || !has("python3") || !std::path::Path::new("/proc/self/status").exists()
        {
            eprintln!("skipping {marker}: no taskset, python3 or /proc on this platform");
            return None;
        }
        let mut spec = unlaunchable_spec(marker);
        let listen = "import socket,sys
s=socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', int(sys.argv[1])))
s.listen(1)
while True:
    s.accept()[0].close()
";
        spec.kind = crate::launch::LaunchKind::Native {
            binary: "python3".into(),
            args: vec![
                "-c".into(),
                listen.into(),
                spec.port.to_string(),
                marker.to_string(),
            ],
            env: vec![],
            env_unset: vec![],
        };
        spec.ready_budget = std::time::Duration::from_secs(10);
        Some(spec)
    }

    /// Ends whatever this config's launcher started, children included.
    fn stop_owned(cfg: &RunConfig) {
        cfg.relaunch_launcher
            .lock()
            .expect("the launcher's lock")
            .reap_previous_native_child();
    }

    // ONE IDLE WINDOW, ONE STORY. The three fields used to describe a window that was never opened, one
    // that ran and read nothing, and one that settled, side by side in one cell.
    #[test]
    fn an_idle_window_that_cannot_be_judged_says_why_in_all_three_fields() {
        let flat: Vec<crate::stats::Sample> = (0..600)
            .map(|i| crate::stats::Sample::new(f64::from(i) * 0.1, 50.0))
            .collect();
        let cases = [
            (IdleWindow::NeverOpened, 0, "no idle window was opened"),
            (IdleWindow::Watched, 0, "too few readings"),
            (IdleWindow::Watched, 1, "too few readings"),
            (IdleWindow::Watched, 3, "only 3 of the 4 readings"),
            (IdleWindow::CutShort, 600, "process exited during the"),
        ];
        for (window, readings, says) in cases {
            for m in idle_verdict(window, &flat[..readings]) {
                assert!(
                    m.detail().is_some_and(|d| d.contains(says)),
                    "{window:?} with {readings} reading(s): {m:?}"
                );
            }
        }

        let [still, rate, shape] = idle_verdict(IdleWindow::Watched, &flat);
        assert_eq!(still.copied(), Some(1.0));
        assert!(rate.is_measured(), "{rate:?}");
        assert!(shape.detail().is_some_and(|d| d.contains("settled")));
    }

    // A GATEWAY THAT DIES AT REST LEFT HALF A WINDOW, and half a window was judged as a whole one: a
    // process gone after its first readings published the smallest idle figure on the board.
    #[test]
    fn a_gateway_that_exits_while_idle_publishes_the_exit_and_no_idle_figure() {
        use std::time::Duration;
        let marker = format!("otb-test-exit-while-idle-{}", std::process::id());
        let Some(mut spec) = a_launchable_spec(&marker) else {
            return;
        };
        if let crate::launch::LaunchKind::Native { args, .. } = &mut spec.kind {
            args[1] = format!(
                "import os,threading\nthreading.Timer(3, os._exit, [0]).start()\n{}",
                args[1]
            );
        }
        let mut cfg = a_config();
        cfg.runtime = spec.runtime.clone();
        cfg.relaunch = Some(spec);
        let id = CellId::new("openai", "openai");
        let produced = Memory.observe(
            &ctx_for(&cfg, &id),
            Duration::from_secs(5),
            Duration::ZERO,
            Duration::ZERO,
            |_, _, _| a_served_window(),
        );
        stop_owned(&cfg);

        assert!(
            !produced.series.idle_rss.is_empty(),
            "it was read while it lived, and the readings are kept as evidence"
        );
        for (name, m) in &produced.fields {
            assert!(
                m.detail()
                    .is_some_and(|d| d.contains("process exited during the 60s idle window")),
                "{name}: {m:?}"
            );
        }
        assert_eq!(
            produced.series.gateway_down, None,
            "it was started again for the groups after this one"
        );
    }

    // NOT FINDING THE PROCESS IS NOT THE PROCESS BEING GONE. The restart answered on its port, so a
    // lookup that cannot tell which process is the gateway costs the memory group and nothing else.
    #[test]
    fn a_lookup_that_fails_after_a_good_restart_does_not_call_the_gateway_down() {
        use std::time::Duration;
        let marker = format!("otb-test-lost-tree-{}", std::process::id());
        let Some(spec) = a_launchable_spec(&marker) else {
            return;
        };
        let mut cfg = a_config();
        cfg.relaunch = Some(spec);
        let id = CellId::new("openai", "openai");
        let measured = |cfg: &RunConfig| {
            Memory.observe(
                &ctx_for(cfg, &id),
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                |_, _, _| a_served_window(),
            )
        };

        let nobody = format!("otb-test-nobody-{}", std::process::id());
        cfg.runtime = crate::manifest::Runtime::Native { proc_match: nobody };
        let gone = measured(&cfg);

        let twin = format!("otb-test-twin-{}", std::process::id());
        let mut twins: Vec<std::process::Child> = (0..2)
            .map(|_| {
                std::process::Command::new("python3")
                    .args(["-c", "import time; time.sleep(120)", &twin])
                    .spawn()
                    .expect("spawn one of two unrelated processes with one name")
            })
            .collect();
        cfg.runtime = crate::manifest::Runtime::Native {
            proc_match: twin.clone(),
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while crate::supervise::matching_pids(&twin).len() < 2
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        let unclear = measured(&cfg);
        for t in &mut twins {
            let _ = t.kill();
            let _ = t.wait();
        }
        stop_owned(&cfg);

        for (produced, down) in [(&gone, true), (&unclear, false)] {
            assert_eq!(
                produced.series.gateway_down.is_some(),
                down,
                "{:?}",
                produced.series.gateway_down
            );
            for (name, m) in &produced.fields {
                assert!(
                    m.detail()
                        .is_some_and(|d| d.contains("process tree could not be found")),
                    "{name}: {m:?}"
                );
            }
        }
    }

    /// Counts how often it was let near the gateway, and reports the count.
    #[derive(Default)]
    struct Visits(std::sync::atomic::AtomicU32);
    impl Visits {
        fn made(&self) -> u32 {
            self.0.load(std::sync::atomic::Ordering::Relaxed)
        }
    }
    impl Metric for Visits {
        fn name(&self) -> &'static str {
            "visits"
        }
        fn fields(&self) -> &'static [&'static str] {
            &["visits_made"]
        }
        fn measure(&self, _ctx: &CellCtx<'_>) -> Measured {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let f: Filled = vec![("visits_made", Measurement::Measured(f64::from(self.made())))];
            f.into()
        }
    }

    // ANY GROUP CAN BE THE ONE THE GATEWAY DIES UNDER, and only memory looked. The rest left a dead port
    // that the next group measured: a stream search against one publishes a ceiling of zero.
    #[test]
    fn a_gateway_that_exits_under_one_group_is_back_before_the_next() {
        struct EndsTheGateway;
        impl Metric for EndsTheGateway {
            fn name(&self) -> &'static str {
                "ends_the_gateway"
            }
            fn fields(&self) -> &'static [&'static str] {
                &["seen_before_the_exit"]
            }
            fn measure(&self, ctx: &CellCtx<'_>) -> Measured {
                let spec = ctx.cfg.relaunch.as_ref().expect("an owned gateway");
                let budget = std::time::Duration::from_secs(5);
                crate::supervise::stop_and_wait(&spec.runtime, spec.port, budget)
                    .expect("the stand-in gateway stops");
                let f: Filled = vec![("seen_before_the_exit", Measurement::Measured(7.0))];
                f.into()
            }
        }
        struct AsksThePort;
        impl Metric for AsksThePort {
            fn name(&self) -> &'static str {
                "asks_the_port"
            }
            fn fields(&self) -> &'static [&'static str] {
                &["answered"]
            }
            fn measure(&self, ctx: &CellCtx<'_>) -> Measured {
                let port = ctx.cfg.relaunch.as_ref().expect("an owned gateway").port;
                let up = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
                let f: Filled = vec![("answered", Measurement::Measured(f64::from(u8::from(up))))];
                f.into()
            }
        }

        let marker = format!("otb-test-exit-under-a-group-{}", std::process::id());
        let Some(spec) = a_launchable_spec(&marker) else {
            return;
        };
        let mut cfg = a_config();
        cfg.runtime = spec.runtime.clone();
        crate::run::restart_to_rest(&spec, &cfg.relaunch_launcher, &[]).expect("it starts");
        cfg.relaunch = Some(spec);
        let id = CellId::new("openai", "openai");
        let (out, series, timings) =
            process_cell_with(&ctx_for(&cfg, &id), &[&EndsTheGateway, &AsksThePort]);
        stop_owned(&cfg);

        assert_eq!(out["answered"].copied(), Some(1.0), "a live gateway again");
        assert_eq!(series.gateway_down, None, "so the cell goes on");
        assert_eq!(
            out["seen_before_the_exit"].copied(),
            Some(7.0),
            "the group that saw the exit keeps what it found"
        );
        assert!(
            timings["asks_the_port"] < (ROOT_LOOKUP_PAUSE * (ROOT_LOOKUPS - 1)).as_secs_f64(),
            "neither the lookups nor the restart are this group's time: {timings:?}"
        );
    }

    // A RESTART THAT FAILS LEAVES ABSENCES, NOT ZEROES, and names the group the gateway went under. A
    // gateway this harness does not own is left to its owner, and the groups go on as before.
    #[test]
    fn a_gateway_that_does_not_come_back_leaves_the_later_groups_absent_and_not_zero() {
        // Nothing carries this marker, which is what an exit under the first group looks like.
        let marker = format!("otb-test-gone-for-good-{}", std::process::id());
        let mut cfg = a_config();
        cfg.runtime = crate::manifest::Runtime::Native {
            proc_match: marker.clone(),
        };
        let id = CellId::new("openai", "openai");

        let unowned = Visits::default();
        let (_, series, _) = process_cell_with(&ctx_for(&cfg, &id), &[&Forgetful, &unowned]);
        assert_eq!((unowned.made(), series.gateway_down), (1, None));

        cfg.relaunch = Some(unlaunchable_spec(&marker));
        let owned = Visits::default();
        let (out, series, _) = process_cell_with(&ctx_for(&cfg, &id), &[&Forgetful, &owned]);
        assert_eq!(owned.made(), 0, "there was no gateway to measure");
        assert_eq!(out["present"].copied(), Some(1.0), "what ran before stands");
        let later = &out["visits_made"];
        assert_eq!(later.copied(), None, "absent, not zero");
        assert_eq!(later.reason(), Some(&Absent::HarnessError));
        let why = later.detail().unwrap_or_default();
        assert!(why.contains("during the forgetful group"), "{why}");
        assert!(why.contains("could not be restarted"), "{why}");
        assert!(series.gateway_down.is_some(), "the grid must hear of it");

        // Memory opens with a restart, so a restart before it would be the second one in a row.
        let (out, _, _) = process_cell_with(&ctx_for(&cfg, &id), &[&Forgetful, &Memory]);
        let why = out["memory_peak_mib"].detail().unwrap_or_default();
        assert!(why.contains("could not be restarted to rest"), "{why}");
    }

    // A GATEWAY THAT IS STILL THERE IS LEFT ALONE. This restart could only fail, and would stop the
    // process first.
    #[test]
    fn a_gateway_that_is_still_up_is_not_restarted_between_groups() {
        let Some((mut child, mut cfg)) = a_stand_in_gateway("still-up") else {
            return;
        };
        cfg.relaunch = Some(unlaunchable_spec(&cfg.runtime.identity()));
        let id = CellId::new("openai", "openai");
        let visits = Visits::default();
        let (out, series, _) = process_cell_with(&ctx_for(&cfg, &id), &[&Forgetful, &visits]);
        let still_running = matches!(child.try_wait(), Ok(None));
        let _ = child.kill();
        let _ = child.wait();
        assert!(still_running, "nothing may stop a gateway that is up");
        assert_eq!(series.gateway_down, None);
        assert_eq!(out["visits_made"].copied(), Some(1.0));
    }

    // ONLY AN ANSWER THAT NOTHING RUNS IS AN EXIT. A restart over a lookup that failed would throw away a
    // gateway that is still serving.
    #[test]
    fn a_lookup_that_could_not_answer_is_not_an_exit() {
        use crate::manifest::Runtime;
        use crate::rss::PidLookup;
        struct Answers(Result<Option<u32>, String>, PidLookup);
        impl crate::rss::PidSource for Answers {
            fn docker_pid(&self, _container: &str) -> Option<u32> {
                self.0.clone().ok().flatten()
            }
            fn docker_lookup(&self, _container: &str) -> Result<Option<u32>, String> {
                self.0.clone()
            }
            fn matching_pid(&self, _pattern: &str) -> PidLookup {
                self.1.clone()
            }
        }
        let mut cfg = a_config();
        cfg.runtime = Runtime::Native {
            proc_match: "gw".into(),
        };
        let up = || Ok(Some(7));
        assert!(!known_gone(&Answers(up(), PidLookup::Found(7)), &cfg));
        let several = PidLookup::Ambiguous(vec![7, 8]);
        assert!(!known_gone(&Answers(up(), several), &cfg));
        assert!(known_gone(&Answers(up(), PidLookup::NotRunning), &cfg));

        // With a companion, either one gone is enough.
        cfg.companion_runtimes = vec![Runtime::Docker {
            container: "db".into(),
            run_scope: None,
        }];
        assert!(!known_gone(&Answers(up(), PidLookup::Found(7)), &cfg));
        assert!(known_gone(&Answers(Ok(None), PidLookup::Found(7)), &cfg));
        let unreachable = Err("the daemon did not answer".to_string());
        assert!(!known_gone(
            &Answers(unreachable, PidLookup::Found(7)),
            &cfg
        ));

        // And one such answer is not enough.
        let mut asked = 0;
        let first_only = || {
            asked += 1;
            asked == 1
        };
        assert!(!look_again(first_only, |gone| !gone));
        assert_eq!(asked, 2);
    }

    // THE MEMORY GROUP LOOKS MORE THAN ONCE. Here the port answers a moment before a process carries the
    // declared name, so a single lookup finds nothing and gives up a gateway that is running.
    #[test]
    fn the_memory_group_waits_for_a_restarted_gateways_process_to_be_found() {
        let marker = format!("otb-test-found-late-{}", std::process::id());
        let Some(mut spec) = a_launchable_spec(&marker) else {
            return;
        };
        // The name reaches the listener by environment, so only its child's command line matches.
        let listen = "import os,socket,subprocess,sys,time
s=socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', int(sys.argv[1])))
s.listen(1)
s.accept()[0].close()
time.sleep(0.15)
subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(120)', os.environ['OTB_TEST_NAME']])
while True:
    s.accept()[0].close()
";
        spec.kind = crate::launch::LaunchKind::Native {
            binary: "python3".into(),
            args: vec!["-c".into(), listen.into(), spec.port.to_string()],
            env: vec![("OTB_TEST_NAME".into(), marker)],
            env_unset: vec![],
        };
        let mut cfg = a_config();
        cfg.runtime = spec.runtime.clone();
        cfg.relaunch = Some(spec);
        let id = CellId::new("openai", "openai");
        let none = std::time::Duration::ZERO;
        let produced = Memory.observe(
            &ctx_for(&cfg, &id),
            none,
            none,
            none,
            |_path, _body, _headers| {
                // Long enough for the sampler to have read the tree.
                std::thread::sleep(std::time::Duration::from_millis(400));
                a_served_window()
            },
        );
        stop_owned(&cfg);
        assert_eq!(produced.series.gateway_down, None);
        let peak = produced
            .fields
            .iter()
            .find(|(field, _)| *field == "memory_peak_mib");
        assert!(peak.is_some_and(|(_, m)| m.is_measured()), "{peak:?}");
    }

    // ONE EMPTY LOOKUP IS NOT A LOST GATEWAY: it has just answered its readiness check.
    #[test]
    fn a_restarted_gateways_pids_are_looked_up_again_before_its_tree_is_called_lost() {
        let missing = || Measurement::absent_because(Absent::HarnessError, "docker did not answer");
        let mut asked = 0;
        let found = roots_after_restart(|| {
            asked += 1;
            if asked < 3 {
                missing()
            } else {
                Measurement::Measured(vec![7])
            }
        });
        assert_eq!(found.value(), Some(&vec![7]));
        assert_eq!(asked, 3, "and no further once it is found");

        let mut asked = 0;
        let lost = roots_after_restart(|| {
            asked += 1;
            missing()
        });
        assert_eq!(asked, ROOT_LOOKUPS);
        assert_eq!(lost.detail(), Some("docker did not answer"));
    }

    /// A relaunch that always fails fast, on any platform: its stop path matches nothing, so stopping
    /// "succeeds" at once, and its binary does not exist. No taskset is needed to FAIL.
    fn unlaunchable_spec(marker: &str) -> crate::launch::LaunchSpec {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("bind an ephemeral port to pick one")
            .port();
        crate::launch::LaunchSpec {
            runtime: crate::manifest::Runtime::Native {
                proc_match: marker.to_string(),
            },
            kind: crate::launch::LaunchKind::Native {
                binary: "/nonexistent-otb-gateway-binary".into(),
                args: vec![marker.to_string()],
                env: vec![],
                env_unset: vec![],
            },
            cores: "0".into(),
            port,
            ready_budget: std::time::Duration::from_millis(200),
            boot_backoff: std::time::Duration::from_millis(10),
            pre_launch: None,
        }
    }

    // A FAILED RESTART ABORTS THE WHOLE MEMORY GROUP, and says the gateway is down so nothing after it
    // is measured: EVERY declared field is absent with reason HarnessError, the shared detail says the
    // window never ran, and no series is produced.
    //
    // NO PROCESS STANDS IN FOR THE GATEWAY. The sweep before this group can kill one, and a group that
    // looked for the tree first gave up on exactly the gateway its own restart exists to bring back.
    #[test]
    fn a_failed_restart_to_rest_makes_every_memory_field_a_harness_error_and_skips_the_window() {
        let marker = format!("otb-test-memory-restart-abort-{}", std::process::id());
        let mut cfg = a_config();
        cfg.runtime = crate::manifest::Runtime::Native {
            proc_match: marker.clone(),
        };
        cfg.relaunch = Some(unlaunchable_spec(&marker));

        let id = CellId::new("openai", "openai");
        let ctx = ctx_for(&cfg, &id);
        let produced = Memory.measure(&ctx);
        assert!(
            produced
                .series
                .gateway_down
                .as_deref()
                .is_some_and(|w| w.contains("could not be restarted")),
            "the cell must learn that this group left the gateway down: {:?}",
            produced.series.gateway_down
        );

        let filled: BTreeMap<_, _> = produced.fields.into_iter().collect();
        for field in Memory.fields() {
            let m = filled
                .get(field)
                .unwrap_or_else(|| panic!("the memory group declares {field} and must fill it"));
            assert_eq!(
                m.copied(),
                None,
                "{field}: nothing may be measured against a gateway in an unknown state"
            );
            assert_eq!(
                m.reason(),
                Some(&Absent::HarnessError),
                "{field}: a failed restart is the HARNESS's failure, and every field says so"
            );
            assert!(
                m.detail()
                    .unwrap_or_default()
                    .contains("could not be restarted to rest"),
                "{field}: the detail must name the restart failure: {:?}",
                m.detail()
            );
            assert!(
                m.detail().unwrap_or_default().contains("did not run"),
                "{field}: the detail must say the memory window never ran: {:?}",
                m.detail()
            );
        }
        assert!(
            produced.series.rss.is_empty(),
            "no sampler ran, so there is no series to carry"
        );
    }

    /// Leaves the gateway stopped, the way the memory group does when its restart fails.
    struct LeavesItStopped;
    impl Metric for LeavesItStopped {
        fn name(&self) -> &'static str {
            "leaves_it_stopped"
        }
        fn fields(&self) -> &'static [&'static str] {
            &[]
        }
        fn measure(&self, _ctx: &CellCtx<'_>) -> Measured {
            Measured {
                fields: Vec::new(),
                series: Series {
                    gateway_down: Some("the restart failed: no such binary".to_string()),
                    ..Series::default()
                },
            }
        }
    }

    // The stream search restarts the gateway too, and its failed restart ends the cell like memory's.
    #[test]
    fn a_stream_search_that_lost_the_gateway_says_so_to_the_groups_after_it() {
        let m = streams_measured(crate::run::CellStreams {
            concurrency: Measurement::absent_because(Absent::HarnessError, "the restart failed"),
            fps: Measurement::absent_because(Absent::HarnessError, "the restart failed"),
            points: Vec::new(),
            gateway_down: Some("the gateway could not be restarted".to_string()),
        });
        assert_eq!(
            m.series.gateway_down.as_deref(),
            Some("the gateway could not be restarted")
        );
        for (field, value) in &m.fields {
            assert_eq!(value.reason(), Some(&Absent::HarnessError), "{field}");
        }
        assert_eq!(
            m.fields.iter().map(|(f, _)| *f).collect::<Vec<_>>(),
            StreamsSustained.fields()
        );
    }

    // NOTHING IS MEASURED AGAINST A GATEWAY WE STOPPED. Memory runs second, and its failed restart used
    // to leave four groups measuring a refused connection and publishing it: a zero streams ceiling, a
    // cost, a latency, all of them ours.
    #[test]
    fn a_group_that_leaves_the_gateway_stopped_ends_the_cell_for_every_group_after_it() {
        struct MustNotRun;
        impl Metric for MustNotRun {
            fn name(&self) -> &'static str {
                "must_not_run"
            }
            fn fields(&self) -> &'static [&'static str] {
                &["a_later_field"]
            }
            fn measure(&self, _ctx: &CellCtx<'_>) -> Measured {
                panic!("measured against a gateway that was not there");
            }
        }
        // Ours when our restart failed. A gateway we do not own went by itself, and "rig fault" is not
        // the word for that.
        let ours = unlaunchable_spec("otb-test-left-stopped");
        for (relaunch, reason) in [
            (Some(ours), Absent::HarnessError),
            (None, Absent::NotMeasured),
        ] {
            let mut cfg = a_config();
            cfg.relaunch = relaunch;
            let id = CellId::new("openai", "openai");
            let ctx = ctx_for(&cfg, &id);
            let (out, series, timings) =
                process_cell_with(&ctx, &[&LeavesItStopped, &MustNotRun, &Throughput]);
            let later = &out["a_later_field"];
            assert_eq!(later.reason(), Some(&reason));
            assert!(
                later
                    .detail()
                    .is_some_and(|d| d.contains("must_not_run") && d.contains("no such binary")),
                "it names the group and the cause: {later:?}"
            );
            assert_eq!(
                series.frontier.len(),
                crate::frontier::P99_BOUNDS_US.len() + 1,
                "the frontier keeps its columns"
            );
            assert!(series
                .frontier
                .iter()
                .all(|r| r.rps.reason() == Some(&reason)));
            assert_eq!(timings.len(), 3, "every group still reports: {timings:?}");
            assert!(series.gateway_down.is_some(), "the grid must hear of it");
        }
    }

    // AND NEITHER IS THE NEXT CELL. The grid gives the gateway one more restart, and when that fails
    // too the rest of it is recorded as ours instead of being probed.
    #[test]
    fn a_gateway_left_down_by_a_group_is_never_probed_for_the_next_cell() {
        use std::io::{Read as _, Write as _};
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let mut b = [0u8; 8192];
                let _ = c.read(&mut b);
                let body = crate::run::TEST_PROTOCOL_OK;
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let mut cfg = crate::run::test_fixture(addr, addr);
        cfg.dialects = vec![Dialect::Openai, Dialect::Anthropic];
        cfg.relaunch = Some(unlaunchable_spec(&format!(
            "otb-test-left-down-{}",
            std::process::id()
        )));
        let rows = crate::run::run_grid_with(&cfg, 1, 2, &[&LeavesItStopped]);
        assert_eq!(rows.len(), 4, "every pairing is still recorded");
        assert_eq!(rows[0].outcome.served, crate::cell::Served::Yes);
        assert!(rows[0].metrics.is_some());
        for row in &rows[1..] {
            match &row.outcome.served {
                crate::cell::Served::Untestable(why) => {
                    assert!(why.contains("no such binary"), "the first cause: {why}");
                    assert!(why.contains("vouch"), "{why}");
                }
                other => panic!(
                    "{}: probed a gateway the harness left down, got {other:?}",
                    row.outcome.id
                ),
            }
            assert!(row.metrics.is_none());
        }
    }

    // ── AddedLatency's pure helpers ─────────────────────────────────────────────────────────────

    #[test]
    fn a_clean_leg_needs_at_least_one_success_and_zero_failures() {
        assert!(clean_c1_leg(1, 0));
        assert!(clean_c1_leg(500, 0));
        assert!(
            !clean_c1_leg(0, 0),
            "no requests completed at all is not a clean reading"
        );
        assert!(!clean_c1_leg(0, 3), "all failures is not a clean reading");
        assert!(
            !clean_c1_leg(497, 3),
            "even one failure disqualifies the leg"
        );
    }

    // A LEG THE RIG DID NOT DRIVE IS NOT A LEG THAT FAILED. It published "not clean: 0 ok, 0 fail", and
    // with some of our own refusals in it, counts the board reads as the gateway's failures.
    #[test]
    fn an_added_latency_leg_the_rig_did_not_drive_names_the_leg_and_the_rigs_fault() {
        let stats = |ok: u64, fail: u64| crate::gen::GenStats {
            ok,
            fail,
            ..Default::default()
        };
        for leg in ["gateway", "direct-to-mock"] {
            assert_eq!(usable_c1_leg(leg, Some(stats(10, 0))).map(|w| w.ok), Ok(10));

            let faults = [
                (None, Absent::HarnessError, "no readable stats line"),
                (
                    Some(crate::gen::GenStats {
                        spawn_failed: true,
                        ..stats(0, 0)
                    }),
                    Absent::RigLimited,
                    "runtime could not be built",
                ),
                (
                    Some(crate::gen::GenStats {
                        rig_refused: 7,
                        ..stats(0, 12)
                    }),
                    Absent::RigLimited,
                    "refused 7 of its own",
                ),
            ];
            for (window, kind, cause) in faults {
                let (reason, why) = usable_c1_leg(leg, window).unwrap_err();
                assert_eq!(reason, kind, "{why}");
                assert!(why.starts_with(&format!("the {leg} leg at c=1")), "{why}");
                assert!(why.contains(cause), "{why}");
                assert!(!why.contains(" ok, "), "the board reads that pair: {why}");
            }

            // A leg that WAS driven and failed keeps the sentence the board reads its counts from.
            let (reason, why) = usable_c1_leg(leg, Some(stats(0, 14_201))).unwrap_err();
            assert_eq!(reason, Absent::NotMeasured);
            assert_eq!(
                why,
                format!("the {leg} leg at c=1 was not clean: 0 ok, 14201 fail")
            );
            let outran = crate::gen::GenStats {
                budget_exceeded: 5,
                ..stats(0, 5)
            };
            let (_, why) = usable_c1_leg(leg, Some(outran)).unwrap_err();
            assert!(why.contains("(5 of them exceeded a bound of OURS"), "{why}");
        }
    }

    #[test]
    fn added_latency_diff_publishes_below_resolution_never_a_clamped_zero() {
        assert_eq!(
            added_latency_diff(1_200, 80).copied(),
            Some(1_120.0),
            "the ordinary case is a plain subtraction"
        );
        assert_eq!(
            added_latency_diff(0, 0).copied(),
            Some(0.0),
            "an exact tie is a measured zero, not an absence"
        );
        // The gateway leg reading BELOW the direct leg is rig noise (two separate windows on a real
        // box), not the gateway outrunning the upstream it proxies. It must publish as
        // BelowResolution - the same rule as added_ttft/added_gap - never as a clamped 0 that claims
        // a precision the rig does not have, and never as a wrap or a negative.
        let below = added_latency_diff(50, 200);
        assert_eq!(below.copied(), None);
        assert_eq!(below.reason(), Some(&Absent::BelowResolution));
        assert!(
            below
                .detail()
                .unwrap_or_default()
                .contains("below what this rig can resolve"),
            "the absence must say it is a resolution limit, not a hole"
        );
    }

    // ── the reachability list itself carries the two new groups ────────────────────────────────
    //
    // `no_two_groups_claim_the_same_artifact_field` and `every_group_declares_what_it_fills` above
    // already run over `METRICS`, so being IN that list is what makes a group reachable per this
    // file's own module doc ("a metric is in `METRICS` or it does not exist"). This test names the
    // field those tests would silently miss if a future edit dropped `AddedLatency` back out of the
    // list without anything else failing.
    //
    // It used to say "adding `AddedLatency`/`SustainedThroughput` to that list", which was false for
    // the second: `SustainedThroughput` was never in `METRICS`, had no `impl Metric`, and has now
    // been deleted along with the group the frontier replaced.
    // ── the two concurrent-stream groups ────────────────────────────────────────────────────────

    // The same gate for the concurrent-stream group. `CellStream` declared these fields and NOTHING in
    // the engine ever filled them: the artifact carried the keys, always null, on every cell of every
    // gateway ever published. A group that falls back out of `METRICS` returns the board to exactly
    // that state with nothing else failing, which is what this holds.
    //
    // ONE GROUP, NOT TWO. `cpu_fps` is retired - see `run.rs`'s own note for the field evidence: 4 of
    // 16 cells had it INVERTED below the proven delivery boundary, 5 were redundant with
    // `streams_sustained_fps`, and 7 were measured at a concurrency where the delivery gate did not
    // hold at all.
    #[test]
    fn the_stream_group_is_reachable_from_metrics() {
        let names: Vec<&str> = METRICS.iter().map(|m| m.name()).collect();
        assert!(names.contains(&"streams_sustained"), "METRICS = {names:?}");
        let all_fields: Vec<&str> = METRICS
            .iter()
            .flat_map(|m| m.fields().iter().copied())
            .collect();
        for f in ["streams_sustained", "streams_sustained_fps"] {
            assert!(
                all_fields.contains(&f),
                "{f} is not declared by any group in METRICS: {all_fields:?}"
            );
        }
        // The two advisory-note inputs are on the surface too: `c1_note`/`stream_c1_note` are built
        // from them in `suite.rs`, and a group that stopped filling them would silently drop the note
        // rather than fail, since a note is a plain `Option<String>` with no absence to carry.
        for f in [
            "gateway_c1_samples",
            "direct_c1_samples",
            "gateway_c1_frames",
            "direct_c1_frames",
        ] {
            assert!(
                all_fields.contains(&f),
                "{f} is not declared by any group in METRICS: {all_fields:?}"
            );
        }
    }

    // THE FRAMES COME FROM THE EGRESS, SO THE EGRESS DECIDES WHETHER THERE ARE ANY.
    //
    // The mock streams every provider dialect, so only the client side can make a cell unposable, and
    // the dialect it cannot speak is the one named.
    #[test]
    fn only_an_ingress_the_rig_cannot_stream_blocks_a_cell_and_no_egress_does() {
        let cfg = crate::run::test_fixture(
            "127.0.0.1:1".parse().expect("addr"),
            "127.0.0.1:1".parse().expect("addr"),
        );
        let ctx = |ing: Dialect, eg: &str| CellCtx {
            cfg: &cfg,
            id: Box::leak(Box::new(crate::cell::CellId::new(ing.as_str(), eg))),
            dialect: ing,
            min_conc: 1,
            max_conc: 4,
        };

        for eg in Dialect::ALL {
            for ing in Dialect::INGRESS {
                let want = (!ing.streams_as_client()).then(|| ing.as_str().to_string());
                assert_eq!(
                    stream_blocked_by(&ctx(ing, eg.as_str())),
                    want,
                    "{ing}>{eg}"
                );
            }
        }
        assert_eq!(
            stream_blocked_by(&ctx(Dialect::Gemini, "openai")).as_deref(),
            Some("gemini")
        );
        assert_eq!(stream_blocked_by(&ctx(Dialect::AgUi, "bedrock")), None);
        assert_eq!(stream_blocked_by(&ctx(Dialect::Openai, "gemini")), None);
    }

    // An inbound-only cell runs the stream groups and records every request-timing group as untestable
    // with one stated reason: a rate or round trip taken there would be the mock's pacing. No field may
    // go missing, and the frontier keeps every bound.
    #[test]
    fn an_inbound_only_cell_records_request_timing_groups_as_untestable_without_running_them() {
        let cfg = crate::run::test_fixture(
            "127.0.0.1:1".parse().expect("addr"),
            "127.0.0.1:1".parse().expect("addr"),
        );
        for ing in Dialect::INBOUND_ONLY {
            let id = crate::cell::CellId::new(ing.as_str(), "openai");
            let ctx = CellCtx {
                cfg: &cfg,
                id: &id,
                dialect: ing,
                min_conc: 1,
                max_conc: 4,
            };
            let groups: Vec<&dyn Metric> = METRICS
                .iter()
                .copied()
                .filter(|m| !m.times_streams())
                .collect();
            assert_eq!(groups.len(), 4, "throughput, memory, added latency, cost");
            let started = std::time::Instant::now();
            let (out, series, _) = process_cell_with(&ctx, &groups);
            assert!(started.elapsed() < std::time::Duration::from_secs(1));
            for m in &groups {
                for f in m.fields() {
                    assert_eq!(out[f].reason(), Some(&Absent::Untestable), "{ing} {f}");
                    assert!(out[f].detail().is_some_and(|d| d.contains(ing.as_str())));
                }
            }
            assert_eq!(
                series.frontier.len(),
                crate::frontier::P99_BOUNDS_US.len() + 1
            );
            for r in &series.frontier {
                assert_eq!(r.rps.reason(), Some(&Absent::Untestable));
                assert_eq!(r.concurrency.reason(), Some(&Absent::Untestable));
            }
            assert!(series.sweep.is_empty());
        }
        let streams: Vec<&str> = METRICS
            .iter()
            .filter(|m| m.times_streams())
            .map(|m| m.name())
            .collect();
        assert_eq!(streams, ["streaming", "streams_sustained"]);
    }

    // THE GAP DISTRIBUTION IS INSIDE THE STREAM.
    //
    // `added_gap_p99_us` was absent on all 69 served cells of the 2026-07-28 run, suppressed with
    // "one stream was taken, which cannot support a 99th percentile". That is true of TTFT, which a
    // stream produces exactly one of. It is not true of gaps: a stream carrying STREAM_FRAME_BUDGET
    // frames yields that many gaps minus one. charts.py draws two charts from these fields, so the
    // board had a permanently empty chart while the data sat in the frame offsets.
    #[test]
    fn the_gap_percentiles_come_from_the_gaps_inside_one_stream() {
        // Offsets in us: gaps of 10, 10, 10, 10, 100. The tail is the whole point of a p99, and a
        // missing one costs a reader exactly that.
        let offs: [u64; 6] = [0, 10, 20, 30, 40, 140];
        assert_eq!(gap_percentile_us(&offs, 0.50), Some(10.0));
        assert_eq!(
            gap_percentile_us(&offs, 0.99),
            Some(100.0),
            "the p99 must reach the tail, not repeat the median"
        );
        // Nearest-rank never interpolates: every published percentile is a gap that really occurred.
        let real: Vec<f64> = vec![10.0, 100.0];
        for p in [0.5, 0.9, 0.99, 1.0] {
            let v = gap_percentile_us(&offs, p).expect("five gaps have a percentile");
            assert!(
                real.contains(&v),
                "p{p} returned {v}, which no pair of frames produced"
            );
        }
        // A stream with one frame has no inter-frame time. Absent, never a zero - a zero would read
        // as instant delivery.
        assert_eq!(gap_percentile_us(&[0], 0.99), None);
        assert_eq!(gap_percentile_us(&[], 0.5), None);
    }

    // A COLUMN THAT CAN NEVER HOLD A NUMBER IS EITHER MEASURED OR DELETED.
    //
    // `added_ttft_p99_us` was absent on all 69 served cells of the 2026-07-28 run - and on every run
    // before it - because one stream yields exactly one time-to-first-token. The excuse was true;
    // keeping the field anyway was the defect. charts.py draws from it.
    //
    // The fix is samples, and they are cheap: a TTFT reads ONE frame and stops, so a sample is
    // milliseconds rather than the ~1.3s a full 64-frame paced stream takes.
    #[test]
    fn a_ttft_percentile_needs_samples_and_the_sample_count_makes_one_real() {
        // 100 is the smallest count where a 99th percentile is a real order statistic rather than a
        // restatement of the maximum: nearest-rank puts it at index 99 of 100, not at the top.
        // (No `assert!(SAMPLES >= 100)` here: an assertion over a constant cannot fail, which is the
        // exact species of dead guard this audit spent the day removing. The rank checks below use
        // the constant and would break if it were lowered, which is the real protection.)
        // The rank is the ENGINE's, not this module's: `stats::nearest_rank_index` is what
        // `ttft_pct` calls, and calling it here too is what makes this a check on production rather
        // than on a formula retyped in a test. It used to be retyped, and it was retyped with the
        // ceil convention while `gen.rs` and `search.rs` used floor - ledger SRCH-04, the split this
        // now cannot come back from.
        let idx_of = crate::stats::nearest_rank_index;
        assert_eq!(idx_of(STREAM_TTFT_SAMPLES, 0.99), 98);
        assert!(
            idx_of(STREAM_TTFT_SAMPLES, 0.99) < STREAM_TTFT_SAMPLES - 1,
            "the p99 must not be the max, or it is not a percentile"
        );
        // One sample cannot support one: that was the whole problem, and it is why the field was
        // empty rather than wrong.
        assert_eq!(
            idx_of(1, 0.99),
            0,
            "with a single sample the p99 IS that sample"
        );

        // Nearest-rank on the one convention, so a published percentile is always a value some
        // stream actually produced and the same word means the same rank everywhere on the board.
        let v: Vec<u64> = (1..=100).collect();
        assert_eq!(v[idx_of(v.len(), 0.99)], 99);
        assert_eq!(v[idx_of(v.len(), 0.50)], 50);
    }

    // WHAT A CELL COST, PER GROUP, IN THE ARTIFACT.
    //
    // A wall-clock total cannot answer the only question worth asking about a slow run. "Thirteen
    // minutes a cell" might be the TTFT sample set, a stream ladder reaching a higher rung, or a
    // gateway that got slower, and those have nothing in common as responses. Without per-group
    // seconds the answer is another run with a stopwatch; with them it is arithmetic on committed
    // JSON.
    #[test]
    fn every_group_that_runs_reports_what_it_cost() {
        let cfg = crate::run::test_fixture(
            "127.0.0.1:1".parse().expect("addr"),
            "127.0.0.1:1".parse().expect("addr"),
        );
        let id = crate::cell::CellId::new("openai", "openai");
        let ctx = CellCtx {
            cfg: &cfg,
            id: &id,
            dialect: Dialect::Openai,
            min_conc: 1,
            max_conc: 2,
        };

        // A group that measures nothing still took time and still reports it: a zero-cost group and
        // an unreported one are different facts, and only one of them is true.
        let (_, _, timings) = process_cell_with(&ctx, &[&Streaming]);
        assert_eq!(
            timings.len(),
            1,
            "one group ran, so one cost is reported: {timings:?}"
        );
        assert!(
            timings.contains_key("streaming"),
            "keyed by the group's own name: {timings:?}"
        );
        assert!(timings["streaming"] >= 0.0 && timings["streaming"].is_finite());

        // Every group in the list is accounted for, so a breakdown always sums to the whole - a
        // missing group would silently make the expensive one look cheaper than it was.
        let (_, _, all) = process_cell_with(&ctx, METRICS);
        assert_eq!(all.len(), METRICS.len(), "every group must report: {all:?}");
        for m in METRICS {
            assert!(all.contains_key(m.name()), "{} reported no cost", m.name());
        }
    }

    // A p99 BELOW ITS OWN p50 IS TWO POPULATIONS WEARING ONE NAME.
    //
    // The 2026-07-28 validation run published exactly that on every streaming cell it measured:
    // 523/428, 514/451, 501/359, 513/461. No percentile pair over one distribution can do it. The
    // cause was that the p50 came from a single full stream while the p99 came from a hundred
    // single-token samples - both defensible numbers, neither comparable to the other.
    //
    // Asserted as an ordering over one sample set, which is the property that was violated.
    #[test]
    fn the_ttft_percentiles_come_from_one_sample_set_so_p99_can_never_sit_below_p50() {
        let pct = |v: &[u64], p: f64| percentile_us(v, p).expect("a non-empty sample set");
        // A realistic spread: most tokens fast, a slow tail. The tail is what a p99 is FOR, and the
        // old shape hid it behind a median taken from a different measurement.
        let mut samples: Vec<u64> = (0..99).map(|i| 400 + i % 30).collect();
        samples.push(9_000);
        samples.sort_unstable();

        let p50 = pct(&samples, 0.50);
        let p99 = pct(&samples, 0.99);
        assert!(
            p99 >= p50,
            "p99 {p99} sits below p50 {p50}, which one distribution cannot produce"
        );
        assert!(
            p99 > p50,
            "and on a distribution with a real tail it must be strictly above"
        );

        // The differencing keeps that ordering: both legs are percentiles of their own sample set at
        // the same rank, so a gateway that adds a constant adds it at every percentile.
        let direct: Vec<u64> = samples.iter().map(|v| v / 2).collect();
        let add = |p: f64| {
            added_us(
                "time to first token",
                percentile_us(&samples, p),
                percentile_us(&direct, p),
                "no samples",
            )
            .copied()
        };
        assert!(add(0.50).is_some());
        assert!(
            add(0.99) >= add(0.50),
            "the ADDED figures must hold the same ordering"
        );

        // One sample cannot support a p99 that means anything: it is that sample, and it equals the
        // p50 rather than sitting below it.
        assert_eq!(pct(&[500], 0.99), pct(&[500], 0.50));
        assert_eq!(percentile_us(&[], 0.99), None, "no samples, no percentile");
    }

    // A DIFFERENCE THE RIG CANNOT SEE IS NOT A MEASURED ZERO.
    //
    // Both streaming legs carry the mock's ~20ms pacing, so an added-gap figure is a microsecond
    // signal extracted by differencing two ~20,000us numbers. When the gateway's tail at a percentile
    // lands under the mock's, the raw difference is negative - impossible for a proxy, therefore
    // noise. Clamping it to 0 published "added nothing" with precision this rig does not have, and
    // produced pairs that cannot exist: aisix p50=4 p99=0, helicone p50=3 p99=0, plano p50=1 p99=0,
    // tensorzero p50=1 p99=0 in the 2026-07-28 run.
    #[test]
    fn a_percentile_difference_below_the_rigs_resolution_is_absent_not_zero() {
        let judge = |gw: f64, mock: f64| {
            added_us("inter-frame gap", Some(gw), Some(mock), "one leg is empty")
        };

        // A real addition survives, unchanged.
        assert_eq!(judge(20_015.0, 20_000.0).copied(), Some(15.0));
        // Equal legs are a genuine, measurable zero: the gateway added nothing detectable AND the
        // comparison was valid. That must still publish 0, not absent.
        assert_eq!(judge(20_000.0, 20_000.0).copied(), Some(0.0));
        // The gateway "faster" than the upstream it proxies is the impossible case.
        let impossible = judge(19_996.0, 20_000.0);
        assert_eq!(
            impossible.copied(),
            None,
            "a proxy cannot beat its own upstream"
        );
        assert_eq!(impossible.reason(), Some(&Absent::BelowResolution));
        // A leg with no percentile is a hole, never the win above it.
        for (gw, mock) in [(None, Some(1.0)), (Some(1.0), None), (None, None)] {
            let m = added_us("inter-frame gap", gw, mock, "one leg is empty");
            assert_eq!(m.reason(), Some(&Absent::NotMeasured));
            assert_eq!(m.detail(), Some("one leg is empty"));
        }

        // And the property that was violated: whatever the rule returns, a p99 that IS published can
        // never sit below a p50 that is published from the same distribution.
        let samples: Vec<u64> = (0..100).map(|i| 20_000 + i % 7).collect();
        let offsets = |per_gap: &dyn Fn(u64) -> u64| {
            let mut at = 0;
            std::iter::once(0)
                .chain(samples.iter().map(|g| {
                    at += per_gap(*g);
                    at
                }))
                .collect::<Vec<u64>>()
        };
        let (gw, mock) = (offsets(&|g| g), offsets(&|g| g - 3));
        let added = |p: f64| {
            added_us(
                "inter-frame gap",
                gap_percentile_us(&gw, p),
                gap_percentile_us(&mock, p),
                "one leg is empty",
            )
            .copied()
        };
        let (p50, p99) = (added(0.50), added(0.99));
        assert_eq!(p50, Some(3.0), "every gap is 3us longer");
        if let (Some(a), Some(b)) = (p50, p99) {
            assert!(b >= a, "p99 {b} sits below p50 {a}");
        }
    }
}
