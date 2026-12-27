// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// THE STEADINESS GATE: a timer says when WE stopped looking, not when the series stopped moving, so
// a fixed-duration load would publish a gateway's mid-climb value as if it were a settled one.
//
// A pure spread test ("max minus min in the window is small") is not enough: a leak that is
// asymptoting has tiny sample-to-sample deltas near its tail, so it passes a spread test while still
// genuinely rising. The trend test (second-half mean vs first-half mean) is what catches that shape,
// which is why `plateau_check` requires BOTH tests rather than either alone. See `plateau_check` for
// the one-sided drift rule and the undecidable-sample-count rule.
//
// Not reaching a plateau is a measured result, not a failure: it is returned as `Verdict::NotSteady`
// carrying the growth rate, which is the most informative thing this gate can say about a series that
// never settles. A caller must publish that rather than quietly substituting the last sample.

use crate::measurement::{Absent, Measurement};
use serde::{Deserialize, Serialize};

/// One point of a memory (or any monotone-ish quantity) series: seconds since the series began, and
/// the value in MiB at that instant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub t_s: f64,
    pub mib: f64,
}

impl Sample {
    pub fn new(t_s: f64, mib: f64) -> Self {
        Sample { t_s, mib }
    }
}

/// HOW a window failed to settle. A gateway whose memory oscillates around a stable level - a
/// garbage collector doing its job, an allocator returning and reclaiming arenas - is not leaking,
/// however far it swings. A gateway whose memory trends upward for the whole window and is still
/// rising at the end has no level at all, and that is the finding a reader needs.
///
/// Both fail the steadiness test, so publishing them under one word ("NEVER SETTLES", in red, beside
/// a leak rate) brands a healthy sawtooth as a leak. The two are separable from numbers the test
/// already computes: `drift` is the net movement between the window's halves, `spread` is how far it
/// ranged. A climb has large drift. A wave has large spread and near-zero drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// Trending in one direction across the window and still going at the end. Unbounded growth is
    /// the real defect this metric exists to catch.
    Climbing,
    /// Ranging widely but with no net trend: it returns to where it was. Not a leak.
    Oscillating,
    /// Trending DOWNWARD across the window - still releasing memory when the window closed. Not
    /// steady, but the opposite of a leak, and it must never be labelled as one.
    Falling,
}

/// The outcome of the steadiness gate over a trailing window.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Both the trend test and the range test passed: the window is not moving in any direction that
    /// matters, and a caller may publish a steady-state number from it.
    ///
    /// IT CARRIES THE MEASURED RATE TOO, and that is the point. This was a unit variant, and the caller
    /// answered a Steady verdict by publishing `growth_rate_mib_per_min: Measured(0.0)` - substituting an
    /// exact zero for the slope this function had just fitted. So a gateway drifting 0.9% across the
    /// window (inside `MEMORY_TREND_PCT`, therefore "steady") published a growth rate of exactly zero,
    /// and the number a reader would use to judge a slow leak was a constant chosen by a threshold rather
    /// than anything measured. "Steady" is a verdict; the rate is a measurement; the artifact publishes
    /// both, in separate fields, and neither may be derived from the other here.
    Steady {
        growth_rate_mib_per_min: Measurement<f64>,
    },
    /// A real, publishable result: the window did not settle. Carries the growth rate so a caller can
    /// never say "not steady" without also saying how fast it moved, and the SHAPE of the movement,
    /// because "did not settle" describes two very different gateways and only one of them is a
    /// defect. See `Shape`.
    NotSteady {
        growth_rate_mib_per_min: Measurement<f64>,
        shape: Shape,
    },
    /// The window could not be judged - AND IT CARRIES WHY, because there are now two causes and they
    /// belong to different parties.
    ///
    /// This was a unit variant documented as meaning only "fewer than four samples". Then a second
    /// producer appeared: `min`/`max` refuse a non-finite sample and return `Absent::HarnessError`,
    /// which `plateau_check` turned into this same bare `Undecidable`. Both of its callers in
    /// `metric.rs` then published `Absent::NotMeasured` with the reason "too few readings fell inside
    /// the window" - on a FULL window, for a failure that was OURS. The evidence naming it as the rig's
    /// was generated by `refuse_non_finite` and discarded one line later, which is the exact shape the
    /// refusal was added to prevent.
    ///
    /// A unit variant cannot be published honestly by a caller that has two things to distinguish, so
    /// the cause rides with the verdict - the same reasoning as `NotSteady` carrying its growth rate and
    /// `StreamStop` carrying its ending.
    Undecidable(Undecidable),
}

/// Why a window could not be judged. The two are not interchangeable: one is a coverage gap in the
/// measurement, the other is the harness malfunctioning, and the board must never file the second as
/// the first (invariant: never attribute the rig to the gateway).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undecidable {
    /// Fewer than four samples fell inside the window. A fact about the MEASUREMENT: not enough
    /// evidence to judge either way, and distinct from `NotSteady` on purpose - "we could not tell"
    /// and "we could tell and it moved" are different claims.
    TooFewReadings { got: usize, need: usize },
    /// A sample was NaN or an infinity, so no order statistic over this window is answerable. A fact
    /// about the RIG, and it must reach the artifact as `Absent::HarnessError`.
    NonFiniteSample,
    /// The window held enough readings but did not span enough TIME to call a plateau. Distinct from
    /// `TooFewReadings` because a dense short window and a sparse long one fail for different reasons
    /// and a reader deserves to know which - `metric.rs` demotes a `Steady` verdict here rather than
    /// publish "it settled" about a window too brief for settling to mean anything.
    WindowTooShort,
}

impl Undecidable {
    /// The absence variant a caller must publish for this cause. Provided here rather than left to each
    /// caller because getting it backwards is the failure this enum exists to prevent, and there are
    /// two callers who both got it wrong when the choice was theirs.
    pub fn absent_kind(&self) -> Absent {
        match self {
            Undecidable::TooFewReadings { .. } | Undecidable::WindowTooShort => Absent::NotMeasured,
            Undecidable::NonFiniteSample => Absent::HarnessError,
        }
    }

    /// The reason string, so the two callers cannot describe the same cause differently.
    pub fn detail(&self, window_label: &str) -> String {
        match self {
            Undecidable::TooFewReadings { got, need } => format!(
                "only {got} of the {need} readings needed fell inside the {window_label}, so whether \
                 memory moved cannot be judged either way"
            ),
            Undecidable::NonFiniteSample => format!(
                "a sample in the {window_label} was not finite, so no order statistic over it is \
                 answerable - this is the RIG malfunctioning, not a property of the gateway"
            ),
            Undecidable::WindowTooShort => format!(
                "the {window_label} did not span enough time to call a plateau, so \"it settled\" \
                 would be a claim about a window too brief for settling to mean anything"
            ),
        }
    }
}

impl Verdict {
    /// Did the window settle? A NAMED PREDICATE rather than `matches!(v, Verdict::Steady { .. })` at each
    /// site: `Steady` gained a field (the fitted slope it used to make its caller invent), and a
    /// brace-pattern inside `prop_assert!` breaks that macro's stringification of the expression. Callers
    /// that only ask the yes/no question should not have to spell the payload they are ignoring.
    pub fn is_steady(&self) -> bool {
        matches!(self, Verdict::Steady { .. })
    }
}

/// Keep only the trailing `window_s` seconds of `samples`, anchored to the LAST sample's own
/// timestamp rather than wall-clock time, so a series that ended before "now" still windows correctly.
/// The steadiness test only ever looks at recent history: a window anchored at the start would be
/// diluted by every series' initial ramp, so a fast-settling series would be judged on samples from
/// before it settled.
pub fn window(samples: &[Sample], window_s: f64) -> Vec<Sample> {
    match samples.last() {
        None => Vec::new(),
        Some(last) => {
            let cut = last.t_s - window_s;
            samples.iter().filter(|s| s.t_s >= cut).copied().collect()
        }
    }
}

/// Least-squares slope of `mib` against `t_s`, in MiB per minute. A fit rather than
/// endpoint-minus-endpoint on purpose: a single noisy first or last sample would otherwise set the
/// whole reported rate. Absent when there are fewer than two samples, or when every sample shares the
/// same timestamp (no slope is defined). Absent must stay distinguishable from a measured zero: "we
/// did not measure a rate" and "the rate was zero" are different claims.
pub fn growth_rate(samples: &[Sample]) -> Measurement<f64> {
    let n = samples.len();
    if n < 2 {
        return Measurement::absent(Absent::NotMeasured);
    }
    let mean_t = samples.iter().map(|s| s.t_s).sum::<f64>() / n as f64;
    let mean_v = samples.iter().map(|s| s.mib).sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for s in samples {
        let dt = s.t_s - mean_t;
        num += dt * (s.mib - mean_v);
        den += dt * dt;
    }
    if den <= 0.0 {
        return Measurement::absent(Absent::NotMeasured);
    }
    // A NaN or an infinity in the series (a bad /proc read, a division in the sampler) makes the
    // fitted rate non-finite. That is ours, not the gateway's, and must not publish as a number.
    let rate = (num / den) * 60.0;
    if !rate.is_finite() {
        return Measurement::absent_because(
            Absent::HarnessError,
            "the series holds a non-finite sample or timestamp, so no rate can be fitted",
        );
    }
    Measurement::Measured(rate)
}

/// The steadiness gate. Windows `samples` to the trailing `window_s` seconds, then requires BOTH:
///   trend: the two halves' means differ by less than `trend_pct`, IN EITHER DIRECTION.
///   range: (max - min) across the window is less than `range_pct` of the window's mean.
///
/// The trend test is TWO-SIDED, and this comment used to say the opposite - that only a rise
/// disqualified, on the reasoning that a falling series is releasing rather than leaking. The code
/// deliberately compares `drift.abs()` instead, and the note at that comparison explains why: a
/// signed value against a positive threshold bounds growth ONLY, so any decline however steep is
/// always less than the threshold and would read as settled. `Verdict::Steady`'s own contract is "not
/// moving in any direction that matters", and a window still handing memory back at speed is moving.
/// Falling is not treated as leaking either - it is published as its own shape (`Shape::Falling`), so
/// the honest reading survives without the gate having to wave it through.
///
/// The range test then bounds how far the series may travel within the window regardless of trend, so
/// one oscillating hard around a flat mean - no net drift, but the value read depends on which instant
/// you sampled - is still correctly rejected.
///
/// An odd-sized window gives its extra sample to the SECOND half, so a late upward sample is never the
/// one a rounding choice drops.
///
/// CALIBRATION NOTE, load-bearing: for a linear ramp, the window size and the thresholds trade off
/// directly, because both tests reduce to "how far did the value move, relative to the mean, across
/// (about) half the window". Halving `window_s` halves the elapsed time the trend test can see, so it
/// takes DOUBLE the rate to produce the same measured drift. Concretely, on a ~120 MiB base at the
/// default 1% trend gate: a leak has to hold under ~2.4 MiB/min to certify steady at a 60s window, but
/// under ~4.8 MiB/min at a 30s window. Shrinking the window is not a free way to detect leaks faster;
/// it loosens the bar. See the halving-window test below, which pins this ratio exactly.
pub fn plateau_check(samples: &[Sample], window_s: f64, trend_pct: f64, range_pct: f64) -> Verdict {
    let win = window(samples, window_s);
    let n = win.len();
    if n < 4 {
        return Verdict::Undecidable(Undecidable::TooFewReadings { got: n, need: 4 });
    }
    // CHECKED FIRST: a `-inf` sample used to be classified by the non-positive-mean arm below (a
    // NotSteady verdict about the gateway's memory) before the min/max refusal could fire.
    if win.iter().any(|s| !s.mib.is_finite()) {
        return Verdict::Undecidable(Undecidable::NonFiniteSample);
    }
    let h = n / 2;
    let (first, second) = win.split_at(h);
    let sum1: f64 = first.iter().map(|s| s.mib).sum();
    let sum2: f64 = second.iter().map(|s| s.mib).sum();
    let mean1 = sum1 / first.len() as f64;
    let mean2 = sum2 / second.len() as f64;
    let mean = (sum1 + sum2) / n as f64;
    let growth_rate_mib_per_min = growth_rate(&win);

    // A non-positive mean makes both percentages meaningless (division by zero or sign flip), so this
    // cannot be called steady; it is a real result (not undecidable), matching the shell original.
    if mean <= 0.0 {
        return Verdict::NotSteady {
            growth_rate_mib_per_min,
            // No usable mean means no usable drift percentage either, so the shape cannot be told
            // from these samples. `Oscillating` is the conservative answer: it is the one that does
            // not accuse the gateway of leaking.
            shape: Shape::Oscillating,
        };
    }

    let drift = (mean2 - mean1) / mean * 100.0;
    // THROUGH `min`/`max`, not a second inline fold. These two lines used to roll their own
    // `fold(f64::INFINITY, f64::min)` while `stats::min` and `stats::max` sat unused a hundred lines
    // below with unit tests of their own - so the tests read as coverage of this engine's min/max
    // handling while the number that actually reaches the board's spread and plateau figures came from
    // code they never touched.
    //
    // THE ABSENT CASE IS REACHABLE NOW, and this comment used to say it was not. It read "`win` is
    // non-empty here ... so the absent case cannot arise" - true when min/max only failed on an empty
    // slice. They now REFUSE a non-finite sample (a NaN or an infinity out of a /proc read or a
    // division in the sampler) and return `Absent::HarnessError` naming how many samples were bad.
    // `unwrap_or(±INFINITY)` threw that away: `hi - lo` became negative infinity, and the function went
    // on to publish a `NotSteady` verdict about the GATEWAY'S memory for a window the engine had just
    // proved was OUR malfunction. The one piece of evidence naming it as ours was generated and
    // discarded on the same line - which is the defect shape this whole audit keeps finding.
    //
    // Undecidable is the honest answer: the window cannot be judged, and that is not a fact about the
    // gateway. The caller already publishes an absence with a reason for this verdict.
    let samples: Vec<f64> = win.iter().map(|s| s.mib).collect();
    let (Some(lo), Some(hi)) = (min(&samples).copied(), max(&samples).copied()) else {
        return Verdict::Undecidable(Undecidable::NonFiniteSample);
    };
    let spread = (hi - lo) / mean * 100.0;

    // MAGNITUDE, NOT SIGN. `drift` is signed - positive when the window is still climbing, negative
    // when it is declining - but `Verdict::Steady`'s own contract is "not moving in any direction
    // that matters", so the comparison uses `drift.abs()`: comparing the signed value against a
    // positive threshold would bound growth only, since any decline, however steep, is always less
    // than a positive threshold and would read as settled.
    if drift.abs() < trend_pct && spread < range_pct {
        // The fitted slope travels WITH the verdict. It is already computed above for every path, and it
        // was being dropped on exactly the path where the caller would otherwise invent a zero.
        Verdict::Steady {
            growth_rate_mib_per_min,
        }
    } else {
        // The shape is decided by DRIFT, the net movement between the two halves, not by spread.
        // A window that ranged 40% but ended where it started is a wave; one that drifted upward is
        // a climb even if it did so smoothly. The same `trend_pct` bar that decides "settled"
        // decides "has a direction", so a window cannot be called directionless by one test and
        // directional by the other.
        let shape = if drift >= trend_pct {
            Shape::Climbing
        } else if drift <= -trend_pct {
            Shape::Falling
        } else {
            Shape::Oscillating
        };
        Verdict::NotSteady {
            growth_rate_mib_per_min,
            shape,
        }
    }
}

/// A NON-FINITE SAMPLE MAKES AN ORDER STATISTIC UNANSWERABLE, SO IT IS REFUSED RATHER THAN SORTED.
///
/// `median` and `percentile` both sorted with `a.partial_cmp(b).unwrap_or(Ordering::Equal)`, which
/// makes a NaN compare EQUAL TO EVERYTHING. That is not a total order, and an inconsistent comparator
/// does not merely misplace the NaN - it leaves the whole slice in an unspecified permutation. Measured
/// on this comparator:
///
/// ```text
/// one NaN in ten samples          -> [10,20,30,40,50,60,70,80,90,NaN], p99 reads NaN
/// the same values, NaN rotated    -> [80,90,NaN,10,20,30,40,50,60,70], not sorted at all
/// median of the same five values, NaN first vs NaN in the middle -> 30 vs 20
/// ```
///
/// (Fenced as `text` deliberately: an indented block in a doc comment is a DOCTEST, and rustdoc tried
/// to compile this table as Rust. CI caught it - `expected one of ! or ::, found NaN` - on the very
/// commit that fixed a correctness bug, which is how a real fix gets reverted for a cosmetic reason.)
///
/// The last line is the one that matters: THE SAME SET OF SAMPLES PRODUCED A DIFFERENT PUBLISHED NUMBER
/// DEPENDING ON THE ORDER THEY ARRIVED IN. A board whose premise is that every number regenerates from
/// committed JSON cannot contain a figure that depends on arrival order, and "NaN sorts as equal to
/// everything" is exactly the kind of undeclared rule that has no business authoring a measurement -
/// the same fault as the frontier's tie-break falling out of `max_by` keeping the last maximum.
///
/// So this is a HarnessError, not a NotMeasured: a non-finite latency is the rig malfunctioning, and it
/// must be reported as the rig's failure rather than quietly absorbed into a percentile or blamed on the
/// gateway. `run.rs` already refuses a non-finite stream rate the same way (`StreamWindow::engine_fault`).
fn refuse_non_finite(values: &[f64], what: &str) -> Option<Measurement<f64>> {
    let bad = values.iter().filter(|v| !v.is_finite()).count();
    if bad == 0 {
        return None;
    }
    Some(Measurement::absent_because(
        Absent::HarnessError,
        format!(
            "{bad} of {} samples were not finite, so the {what} cannot be computed: ordering a slice \
             containing NaN or an infinity leaves it in an unspecified permutation, and the answer \
             would depend on the order the samples arrived in rather than on the samples",
            values.len()
        ),
    ))
}

/// The median of `values`. Even counts average the two middle values after sorting, matching the
/// shell harness's own median helpers. Absent (never zero) on an empty slice, and refused outright if
/// any sample is non-finite - see `refuse_non_finite`.
pub fn median(values: &[f64]) -> Measurement<f64> {
    if values.is_empty() {
        return Measurement::absent(Absent::NotMeasured);
    }
    if let Some(refusal) = refuse_non_finite(values, "median") {
        return refusal;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = sorted.len();
    let mid = n / 2;
    let v = if n % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    };
    Measurement::Measured(v)
}

/// The smallest value in `values`. Absent (never zero, never an arbitrary sentinel) on an empty slice,
/// and REFUSED on a non-finite one for the same reason `median` and `percentile` refuse it.
///
/// `f64::min` and `f64::max` IGNORE NaN - they return the other operand - so `reduce(f64::min)` over a
/// slice containing one silently drops it and reports a min over the remaining samples as though the
/// window were clean. That is quieter than the sort corruption those two had, and worse in one respect:
/// there is no disagreement for anyone to notice. A rig that produced a non-finite latency is
/// malfunctioning, and every order statistic over that window must say so rather than each deciding
/// separately how much of the window to believe.
pub fn min(values: &[f64]) -> Measurement<f64> {
    if let Some(refusal) = refuse_non_finite(values, "minimum") {
        return refusal;
    }
    match values.iter().copied().reduce(f64::min) {
        Some(v) => Measurement::Measured(v),
        None => Measurement::absent(Absent::NotMeasured),
    }
}

/// The largest value in `values`. Absent on an empty slice, refused on a non-finite one - see `min`.
pub fn max(values: &[f64]) -> Measurement<f64> {
    if let Some(refusal) = refuse_non_finite(values, "maximum") {
        return refusal;
    }
    match values.iter().copied().reduce(f64::max) {
        Some(v) => Measurement::Measured(v),
        None => Measurement::absent(Absent::NotMeasured),
    }
}

/// THE ONE PERCENTILE CONVENTION THIS ENGINE USES. Every published percentile - the load
/// generator's p50/p99, the search's rung median, the streaming TTFT and inter-frame-gap
/// percentiles - resolves its rank through here, so no two of them can mean different things by the
/// same name.
///
/// NEAREST RANK, CEILING: the 0-based index of the `ceil(n * p)`-th smallest value, clamped into
/// `0..n`. Never interpolates, so a published percentile is always a value some sample really
/// produced.
///
/// CEIL WON, and the engine used to be split. `metric.rs` computed `ceil(n*p)` (1-based) while
/// `gen.rs`, `stats.rs` and `search.rs` computed `floor(n*p)` (0-based), and comments in all three
/// places claimed the conventions matched. They agree whenever `n * p` is fractional and disagree by
/// exactly one rank whenever it is a whole number - which is precisely the sample counts this rig
/// chooses: n=100 TTFT samples per leg (`metric::STREAM_TTFT_SAMPLES`) puts p99 at index 98 under
/// ceil and index 99 under floor, and index 99 of 100 IS THE MAXIMUM. That is the defect, and it is
/// not cosmetic: floor turns a p99 into "the single worst sample", the one order statistic a tail
/// percentile exists to avoid. `gen.rs`'s own test asserted it outright - `pct_us(0.99) == 100` over
/// ten samples, commented "the last value" - and `metric.rs`'s asserted the opposite rule in the
/// same crate ("the p99 must not be the max, or it is not a percentile"). Ceil is also the textbook
/// nearest-rank definition (the smallest value at or above which at least `p` of the data falls), so
/// the convention that survives is the one a reader of the board would assume.
///
/// This moves published percentiles by at most one rank, downward, on the whole-number cases. That
/// is expected and it is the correction: the numbers it changes were the maximum wearing a
/// percentile's name.
///
/// `n` must be non-zero; an empty sample set has no percentile at all and every caller answers that
/// with an absence rather than a rank.
pub fn nearest_rank_index(n: usize, p: f64) -> usize {
    let rank = ((n as f64) * p).ceil() as usize;
    rank.clamp(1, n.max(1)) - 1
}

/// The `p`-th percentile of `values`, for `p` in `0.0..=1.0`, by NEAREST RANK - see
/// `nearest_rank_index` for the convention and why it is that one. Absent on an empty slice.
pub fn percentile(values: &[f64], p: f64) -> Measurement<f64> {
    if values.is_empty() {
        return Measurement::absent(Absent::NotMeasured);
    }
    // Same refusal as `median`, and for the same reason: with a NaN present the sort's output is an
    // unspecified permutation, so `sorted[nearest_rank_index(..)]` would return whichever element the
    // arrival order happened to leave at that index. Every p50 and p99 on the board comes through here.
    if let Some(refusal) = refuse_non_finite(values, "percentile") {
        return refusal;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Measurement::Measured(sorted[nearest_rank_index(sorted.len(), p)])
}

#[cfg(test)]
mod tests {
    // AN ORDER STATISTIC OVER A NON-FINITE SAMPLE IS REFUSED, NOT GUESSED.
    //
    // The comparator was `a.partial_cmp(b).unwrap_or(Ordering::Equal)`, under which NaN is equal to
    // everything - not a total order, so the sort's output is an unspecified permutation of the whole
    // slice. The consequence was not a misplaced NaN but an ARRIVAL-ORDER-DEPENDENT ANSWER, which is
    // disqualifying on a board whose premise is that every number regenerates from committed JSON.
    #[test]
    fn a_non_finite_sample_is_refused_rather_than_sorted() {
        let with_nan = [10.0, 20.0, 30.0, f64::NAN, 50.0];
        match percentile(&with_nan, 0.99) {
            Measurement::Absent { reason, detail } => {
                assert!(
                    matches!(reason, Absent::HarnessError),
                    "a non-finite latency is the RIG malfunctioning, so it must be a HarnessError - \
                     NotMeasured would file the rig's fault under the gateway's results"
                );
                let detail = detail.unwrap_or_default();
                assert!(
                    detail.contains("not finite"),
                    "the refusal must say what was wrong with the input, got: {detail}"
                );
            }
            other => panic!("percentile published {other:?} over a slice containing NaN"),
        }
        assert!(
            matches!(median(&with_nan), Measurement::Absent { .. }),
            "median must refuse the same input percentile refuses; they share the broken comparator"
        );
        assert!(
            matches!(
                percentile(&[1.0, f64::INFINITY], 0.5),
                Measurement::Absent { .. }
            ),
            "an infinity is equally unorderable in practice and equally a rig fault"
        );

        // MIN AND MAX TOO, and they failed differently and far more quietly. `f64::min` and `f64::max`
        // IGNORE NaN - they return the other operand - so `reduce(f64::min)` silently DROPPED the bad
        // sample and reported a minimum over the remaining ones as though the window were clean. There
        // is no sort to corrupt and no disagreement for anyone to notice, which is why this outlived
        // the two order statistics that were fixed first. Every statistic over one window has to reach
        // the same verdict about whether that window is usable.
        assert!(
            matches!(min(&with_nan), Measurement::Absent { .. }),
            "min silently skipped the NaN and reported a minimum over the remaining samples"
        );
        assert!(
            matches!(max(&with_nan), Measurement::Absent { .. }),
            "max silently skipped the NaN and reported a maximum over the remaining samples"
        );
        assert_eq!(
            min(&[3.0, 1.0, 2.0]),
            Measurement::Measured(1.0),
            "the clean path must still answer"
        );
        assert_eq!(
            max(&[3.0, 1.0, 2.0]),
            Measurement::Measured(3.0),
            "the clean path must still answer"
        );
    }

    // THE PROPERTY THE BUG ACTUALLY VIOLATED, pinned directly: a permutation of one sample set must
    // never change the answer. This is what makes the number a measurement rather than an artifact of
    // arrival order, and it is the assertion that fails loudest if the refusal is ever removed - the
    // old code returned 30 for one ordering and 20 for the other.
    #[test]
    fn an_order_statistic_never_depends_on_the_order_samples_arrived_in() {
        let a = [10.0, 20.0, 30.0, f64::NAN, 50.0];
        let b = [f64::NAN, 10.0, 20.0, 30.0, 50.0];
        assert_eq!(
            format!("{:?}", median(&a)),
            format!("{:?}", median(&b)),
            "the same five samples in a different order produced different medians"
        );

        // And the clean path keeps its ordering-independence, so the fix is not merely refusing
        // everything: a real window must still answer, and answer identically under permutation.
        let clean = [50.0, 10.0, 40.0, 20.0, 30.0];
        let rotated = [30.0, 50.0, 10.0, 40.0, 20.0];
        assert_eq!(median(&clean), Measurement::Measured(30.0));
        assert_eq!(median(&clean), median(&rotated));
        assert_eq!(percentile(&clean, 1.0), Measurement::Measured(50.0));
        assert_eq!(percentile(&clean, 1.0), percentile(&rotated, 1.0));
    }

    // A STEADY WINDOW STILL HAS A SLOPE, AND PUBLISHES IT.
    //
    // `Verdict::Steady` was a unit variant, and `metric.rs` answered it with
    // `growth_rate_mib_per_min: Measured(0.0)` - substituting an exact zero for the rate this function
    // had just fitted. So a window drifting a little under `trend_pct` (steady, correctly) published a
    // growth rate of precisely 0.000, and the number a reader would use to spot a SLOW leak was a
    // constant chosen by the threshold rather than anything measured. Reverting the variant to a unit
    // and the caller to `Measured(0.0)` fails on the second assertion below.
    #[test]
    fn a_steady_verdict_carries_the_slope_it_fitted_rather_than_an_assumed_zero() {
        // Ten readings climbing gently: about 0.5% across the window, inside a 1% trend bar, so this is
        // genuinely Steady - and genuinely still moving.
        let s: Vec<super::Sample> = (0..10)
            .map(|i| super::Sample {
                t_s: i as f64 * 6.0,
                mib: 100.0 + i as f64 * 0.05,
            })
            .collect();
        let v = super::plateau_check(&s, f64::INFINITY, 1.0, 2.0);
        assert!(
            v.is_steady(),
            "a 0.5% drift inside a 1% bar is steady: {v:?}"
        );
        let super::Verdict::Steady {
            growth_rate_mib_per_min,
        } = &v
        else {
            unreachable!("just asserted steady")
        };
        let rate = growth_rate_mib_per_min
            .copied()
            .expect("ten readings over a minute fit a slope");
        assert!(
            rate > 0.0,
            "the window IS climbing at {rate} MiB/min - publishing 0.0 here would tell a reader the \
             memory was flat when this function measured that it was not"
        );
        // And it is the same slope `growth_rate` computes standalone: the verdict must not carry a
        // second, differently-derived rate.
        let direct = super::growth_rate(&s).copied().expect("a slope");
        assert!((rate - direct).abs() < 1e-9, "{rate} vs {direct}");
    }

    use super::*;
    use proptest::prelude::*;

    // Builds a series the way lib/plateau_test.sh's mkseries does: value v0 + d*i at t = 2*i, with an
    // optional alternating +/-j jitter. Kept identical to the shell helper so every ported case below
    // reproduces the exact numbers the shell test asserted.
    fn mkseries_jitter(v0: f64, d: f64, n: usize, j: f64) -> Vec<Sample> {
        (0..n)
            .map(|i| {
                let w = if j > 0.0 {
                    if i % 2 == 1 {
                        j
                    } else {
                        -j
                    }
                } else {
                    0.0
                };
                Sample::new((i * 2) as f64, v0 + d * i as f64 + w)
            })
            .collect()
    }
    fn mkseries(v0: f64, d: f64, n: usize) -> Vec<Sample> {
        mkseries_jitter(v0, d, n, 0.0)
    }
    // A window big enough to keep an entire mkseries-built series, so `plateau_check` sees the whole
    // thing, matching the shell tests which pass plateau_check an already-whole file.
    const WHOLE: f64 = 9_999.0;

    // ---- plateau_check: ported from plateau_test.sh -----------------------------------------------

    #[test]
    fn a_genuinely_flat_series_is_a_plateau() {
        let s = mkseries(100.0, 0.0, 30);
        assert!(matches!(
            plateau_check(&s, WHOLE, 1.0, 2.0),
            Verdict::Steady { .. }
        ));
    }

    #[test]
    fn a_steadily_rising_series_is_not_a_plateau() {
        let s = mkseries(100.0, 1.0, 30);
        assert!(!matches!(
            plateau_check(&s, WHOLE, 1.0, 2.0),
            Verdict::Steady { .. }
        ));
    }

    // THE CASE THE TREND TEST EXISTS FOR: a leak levelling off. 30 samples, +0.05 MiB each, around 118
    // MiB. Spread is ~1.2%, under a 2% range gate, so a spread-only test calls it settled. It is not:
    // the second-half mean sits above the first-half mean by more than a 0.5% trend gate can allow.
    #[test]
    fn red_a_spread_only_test_wrongly_calls_the_asymptoting_leak_steady() {
        let s = mkseries(118.0, 0.05, 30);
        let values: Vec<f64> = s.iter().map(|p| p.mib).collect();
        let lo = min(&values).copied().unwrap_or(0.0);
        let hi = max(&values).copied().unwrap_or(0.0);
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let spread_pct = (hi - lo) / mean * 100.0;
        assert!(
            spread_pct < 2.0,
            "the RED case: spread alone looks settled ({spread_pct}%)"
        );
    }

    #[test]
    fn green_the_trend_test_rejects_the_asymptoting_leak() {
        let s = mkseries(118.0, 0.05, 30);
        assert!(!matches!(
            plateau_check(&s, WHOLE, 0.5, 2.0),
            Verdict::Steady { .. }
        ));
    }

    #[test]
    fn oscillation_around_a_flat_mean_is_not_a_plateau() {
        let s = mkseries_jitter(100.0, 0.0, 30, 5.0);
        assert!(!matches!(
            plateau_check(&s, WHOLE, 1.0, 2.0),
            Verdict::Steady { .. }
        ));
    }

    // The trend gate is one-sided: falling memory means the gateway is releasing, which is not the
    // failure this gate exists to catch, so a small downward drift inside the range gate still passes.
    #[test]
    fn a_slight_downward_drift_within_the_range_gate_is_a_plateau() {
        let s = mkseries(100.0, -0.02, 30);
        assert!(matches!(
            plateau_check(&s, WHOLE, 1.0, 2.0),
            Verdict::Steady { .. }
        ));
    }

    #[test]
    fn too_few_samples_is_undecidable_not_a_plateau() {
        assert!(matches!(
            plateau_check(&[], WHOLE, 1.0, 2.0),
            Verdict::Undecidable(Undecidable::TooFewReadings { .. })
        ));
    }

    #[test]
    fn three_samples_is_still_too_few_to_judge() {
        let s = mkseries(100.0, 0.0, 3);
        assert!(matches!(
            plateau_check(&s, WHOLE, 1.0, 2.0),
            Verdict::Undecidable(Undecidable::TooFewReadings { .. })
        ));
    }

    #[test]
    fn exactly_four_samples_is_enough_to_judge() {
        let s = mkseries(100.0, 0.0, 4);
        assert!(matches!(
            plateau_check(&s, WHOLE, 1.0, 2.0),
            Verdict::Steady { .. }
        ));
    }

    // Boundary: drift and spread comparisons are strict "<", so sitting EXACTLY on either threshold
    // must fail, not pass. Two samples per half, chosen so drift lands at precisely 1% of the mean.
    // A SAWTOOTH IS NOT A LEAK, AND THE VERDICT HAS TO SAY WHICH IT SAW.
    //
    // Both windows below fail the steadiness test, and before `Shape` existed both published as the
    // same word - which the board renders as "NEVER SETTLES" in red beside a leak rate. One of them
    // is a garbage collector doing its job and returning to the level it started at; the other never
    // has a level. Branding the first as a leak is the accusation this distinction prevents.
    //
    // The bifrost cells on the 2026-07-29 board are the climbing shape, measured: 449 -> 537 -> 631
    // -> 792 -> 867 MiB across the load window, still rising in the final fifth.
    #[test]
    fn a_sawtooth_and_a_climb_both_fail_to_settle_and_are_told_apart() {
        // A wave: swings 40 MiB peak to trough, ends where it began. Wide spread, no drift.
        let wave: Vec<Sample> = (0..40)
            .map(|i| Sample {
                t_s: i as f64,
                mib: 100.0 + if i % 2 == 0 { 20.0 } else { -20.0 },
            })
            .collect();
        match plateau_check(&wave, WHOLE, 1.0, 2.0) {
            Verdict::NotSteady { shape, .. } => assert_eq!(
                shape,
                Shape::Oscillating,
                "a window that returns to where it started is a wave, never a leak"
            ),
            other => panic!("a 40 MiB swing is not settled: {other:?}"),
        }

        // A climb: rises steadily and is still rising at the end.
        let climb: Vec<Sample> = (0..40)
            .map(|i| Sample {
                t_s: i as f64,
                mib: 100.0 + i as f64 * 5.0,
            })
            .collect();
        match plateau_check(&climb, WHOLE, 1.0, 2.0) {
            Verdict::NotSteady { shape, .. } => {
                assert_eq!(
                    shape,
                    Shape::Climbing,
                    "unbounded growth is the real defect"
                )
            }
            other => panic!("a 200 MiB rise is not settled: {other:?}"),
        }

        // And the mirror image: still RELEASING when the window closed. Not steady, but the opposite
        // of a leak, and it must never be labelled as one.
        let falling: Vec<Sample> = (0..40)
            .map(|i| Sample {
                t_s: i as f64,
                mib: 300.0 - i as f64 * 5.0,
            })
            .collect();
        match plateau_check(&falling, WHOLE, 1.0, 2.0) {
            Verdict::NotSteady { shape, .. } => assert_eq!(
                shape,
                Shape::Falling,
                "a window still giving memory back is not a leak"
            ),
            other => panic!("a 200 MiB decline is not settled: {other:?}"),
        }
    }

    #[test]
    fn drift_exactly_at_the_trend_threshold_is_not_steady() {
        // halves: {100, 100} then {101, 101}; mean1=100 mean2=101 mean=100.5, drift = 1/100.5*100 ~ 0.995%.
        // Pick values so drift is exactly 1.0% of the mean: mean=100, mean2-mean1=1.0 -> drift=1.0.
        let s = vec![
            Sample::new(0.0, 99.5),
            Sample::new(1.0, 99.5),
            Sample::new(2.0, 100.5),
            Sample::new(3.0, 100.5),
        ];
        // mean1=99.5, mean2=100.5, mean=100.0, drift=(100.5-99.5)/100.0*100=1.0 exactly.
        assert_eq!(
            plateau_check(&s, WHOLE, 1.0, 1_000.0),
            Verdict::NotSteady {
                growth_rate_mib_per_min: growth_rate(&s),
                // drift is +1.0, exactly the trend bar, so this is the boundary case for CLIMBING.
                shape: Shape::Climbing,
            }
        );
    }

    #[test]
    fn spread_exactly_at_the_range_threshold_is_not_steady() {
        // mean = 100, hi - lo = 2.0 -> spread = 2.0% exactly.
        let s = vec![
            Sample::new(0.0, 99.0),
            Sample::new(1.0, 100.0),
            Sample::new(2.0, 100.0),
            Sample::new(3.0, 101.0),
        ];
        assert!(!matches!(
            plateau_check(&s, WHOLE, 1_000.0, 2.0),
            Verdict::Steady { .. }
        ));
    }

    // ---- growth_rate: ported from plateau_test.sh --------------------------------------------------

    #[test]
    fn growth_rate_is_mib_per_minute_from_the_fitted_slope() {
        // 0.5 MiB per 2s sample = 15 MiB/min.
        let s = mkseries(100.0, 0.5, 30);
        let v = growth_rate(&s).copied();
        assert!(matches!(v, Some(x) if (x - 15.0).abs() < 1e-6), "got {v:?}");
    }

    #[test]
    fn a_flat_series_has_a_zero_growth_rate() {
        let s = mkseries(100.0, 0.0, 30);
        let v = growth_rate(&s).copied();
        assert!(matches!(v, Some(x) if x.abs() < 1e-9), "got {v:?}");
    }

    #[test]
    fn an_unmeasurable_rate_is_absent_not_zero() {
        assert!(!growth_rate(&[]).is_measured());
    }

    #[test]
    fn a_single_sample_yields_no_rate() {
        let s = mkseries(100.0, 0.0, 1);
        assert!(!growth_rate(&s).is_measured());
    }

    // A single wild endpoint must not set the reported rate; that is why this is a fit and not
    // last-minus-first. Flat series with one +50 MiB spike appended at the end: the fit gives 9.7
    // MiB/min, last-minus-first gives 51.7.
    #[test]
    fn one_wild_endpoint_does_not_dominate_the_fitted_rate() {
        let mut s = mkseries(100.0, 0.0, 29);
        s.push(Sample::new(58.0, 150.0));
        let v = growth_rate(&s).copied();
        assert!(
            matches!(v, Some(x) if x < 15.0),
            "endpoint dominated the fit: {v:?}"
        );
    }

    // ---- window: ported from plateau_test.sh ----------------------------------------------------

    #[test]
    fn the_window_keeps_only_the_trailing_seconds() {
        let s = mkseries(100.0, 0.0, 60); // 60 samples at 2s apart = 118s of history
        assert_eq!(window(&s, 60.0).len(), 31);
    }

    #[test]
    fn a_window_longer_than_the_series_keeps_everything() {
        let s = mkseries(100.0, 0.0, 60);
        assert_eq!(window(&s, 9_999.0).len(), 60);
    }

    #[test]
    fn an_empty_series_yields_an_empty_window() {
        assert_eq!(window(&[], 60.0).len(), 0);
    }

    // ---- the calibration relationship: the point of the port ---------------------------------------

    // A RIG NaN OR INFINITY IN A MEMORY WINDOW IS OURS. It must come back Undecidable (published as
    // a harness error), never as a NotSteady or Oscillating verdict about the gateway's memory.
    #[test]
    fn a_non_finite_sample_in_the_window_is_undecidable_not_a_verdict_about_the_gateway() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut s = linear_series(100.0, 0.0, 6.0, 12);
            s[7].mib = bad;
            let v = plateau_check(&s, 60.0, 1.0, 2.0);
            assert_eq!(
                v,
                Verdict::Undecidable(Undecidable::NonFiniteSample),
                "a {bad} sample must not be judged"
            );
        }
    }

    // ONLY THE TRAILING WINDOW IS JUDGED. A gateway that fills its pools for five minutes and then sits
    // flat for the whole settle window has settled; judging the ramp too would call it a leak.
    #[test]
    fn a_long_ramp_followed_by_a_flat_window_is_steady() {
        let mut s = linear_series(100.0, 60.0, 2.0, 150);
        let (end_t, top) = s.last().map(|x| (x.t_s, x.mib)).expect("a ramp");
        s.extend((1..=31).map(|i| Sample::new(end_t + 2.0 * f64::from(i), top)));
        assert!(
            plateau_check(&s, 60.0, 1.0, 2.0).is_steady(),
            "the last 60s are flat"
        );
        assert!(
            !plateau_check(&s, WHOLE, 1.0, 2.0).is_steady(),
            "and the same series judged whole is not, or this proves nothing"
        );
    }

    // The fitted rate refuses the same input rather than publishing a non-finite number.
    #[test]
    fn growth_rate_over_a_non_finite_sample_is_a_harness_error_not_nan() {
        let mut s = linear_series(100.0, 1.0, 6.0, 12);
        s[3].mib = f64::NAN;
        assert_eq!(growth_rate(&s).reason(), Some(&Absent::HarnessError));
    }

    fn linear_series(base: f64, rate_mib_per_min: f64, dt_s: f64, n: usize) -> Vec<Sample> {
        let per_sample = rate_mib_per_min / 60.0 * dt_s;
        (0..n)
            .map(|i| Sample::new(i as f64 * dt_s, base + per_sample * i as f64))
            .collect()
    }

    // A DECLINE MUST FAIL THE TREND TEST EXACTLY AS A CLIMB DOES. `drift` is signed; a window whose
    // second half runs measurably below its first half is not "steady", it is declining, and
    // Verdict::Steady's own doc says "not moving in any direction that matters". A comparison that
    // only bounds positive drift would call every decline steady regardless of how fast it fell.
    #[test]
    fn a_declining_window_fails_the_trend_test_at_the_same_magnitude_as_a_climbing_one() {
        // Gentle on purpose: the mean must stay well clear of zero, or the window trips the earlier
        // `mean <= 0.0` short-circuit and returns NotSteady for an unrelated reason, masking whether
        // the trend comparison itself is symmetric. A ~1.5% decline on a 100 MiB base, against a 1%
        // trend gate and a wide range gate (so only the trend test is in play).
        let declining = linear_series(100.0, -18.0, 6.0, 12); // ~100.0 -> ~98.1 MiB over the window
        let verdict = plateau_check(&declining, 60.0, 1.0, 1.0e9);
        assert!(
            matches!(verdict, Verdict::NotSteady { .. }),
            "a real decline bigger than the trend gate must not be published as settled, got {verdict:?}"
        );

        // The mirror image at the identical magnitude climbs instead, and must fail the same way -
        // proving the test is symmetric rather than just asserting decline is special-cased.
        let climbing = linear_series(100.0, 18.0, 6.0, 12);
        let climbing_verdict = plateau_check(&climbing, 60.0, 1.0, 1.0e9);
        assert!(matches!(climbing_verdict, Verdict::NotSteady { .. }));
    }

    // Largest rate (MiB/min) that still certifies Steady at this window, found by bisection with the
    // range gate disabled (huge range_pct) so only the trend test is in play.
    fn boundary_rate(window_s: f64, n: usize, trend_pct: f64, base: f64) -> f64 {
        let dt = window_s / (n as f64 - 1.0);
        let mut lo = 0.0_f64;
        let mut hi = 10_000.0_f64;
        for _ in 0..80 {
            let mid = (lo + hi) / 2.0;
            let series = linear_series(base, mid, dt, n);
            let steady = matches!(
                plateau_check(&series, window_s, trend_pct, 1.0e9),
                Verdict::Steady { .. }
            );
            if steady {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    }

    // THE CALIBRATION ARGUMENT, pinned exactly: for a linear ramp, halving the window halves how much
    // elapsed time the trend test can see, so it takes double the rate to produce the same measured
    // drift. This is not a rounding artifact of one example; it holds for any base and threshold.
    #[test]
    fn halving_the_window_doubles_the_admissible_slope() {
        let base = 120.0;
        let n = 400; // dense sampling so the discrete boundary tracks the continuous one closely
        let b60 = boundary_rate(60.0, n, 1.0, base);
        let b30 = boundary_rate(30.0, n, 1.0, base);
        assert!(
            (b30 - 2.0 * b60).abs() / b60 < 0.01,
            "b60={b60} b30={b30}, expected b30 ~= 2*b60"
        );
        // matches the worked example in the calibration note: ~2.4 MiB/min at 60s vs ~4.8 at 30s on a 120 MiB base.
        assert!((b60 - 2.4).abs() < 0.05, "b60={b60}");
        assert!((b30 - 4.8).abs() < 0.1, "b30={b30}");
    }

    // ---- median / min / max / percentile ----------------------------------------------------------

    #[test]
    fn median_of_an_odd_count_is_the_middle_value() {
        assert_eq!(median(&[3.0, 1.0, 2.0]).copied(), Some(2.0));
    }

    #[test]
    fn median_of_an_even_count_averages_the_two_middle_values() {
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]).copied(), Some(2.5));
    }

    #[test]
    fn median_min_max_percentile_are_absent_on_empty_input() {
        assert!(!median(&[]).is_measured());
        assert!(!min(&[]).is_measured());
        assert!(!max(&[]).is_measured());
        assert!(!percentile(&[], 0.5).is_measured());
    }

    #[test]
    fn min_and_max_of_a_series() {
        let v = [3.0, 1.0, 4.0, 1.0, 5.0];
        assert_eq!(min(&v).copied(), Some(1.0));
        assert_eq!(max(&v).copied(), Some(5.0));
    }

    #[test]
    fn percentile_by_nearest_rank() {
        let v: Vec<f64> = (1..=10).map(|i| i as f64).collect(); // 1..10
        assert_eq!(percentile(&v, 0.0).copied(), Some(1.0));
        assert_eq!(percentile(&v, 0.5).copied(), Some(5.0)); // ceil(10*0.5)=5 -> index 4 -> value 5
        assert_eq!(percentile(&v, 0.99).copied(), Some(10.0));
        assert_eq!(percentile(&v, 1.0).copied(), Some(10.0)); // clamped to the last index
    }

    // ONE CONVENTION, OR THE SAME WORD MEANS TWO THINGS ON ONE BOARD.
    //
    // Ledger SRCH-04: `metric.rs` resolved a rank with ceil while `gen.rs`, `stats.rs` and
    // `search.rs` used floor, and comments in three files claimed they agreed. Over the sample
    // counts this rig actually chooses - 100 TTFT samples a leg - floor puts p99 at index 99 of
    // 100, which is the MAXIMUM. This pins the ranks directly so a future edit cannot quietly
    // reintroduce the split.
    #[test]
    fn one_nearest_rank_convention_and_a_p99_that_is_not_the_maximum() {
        // The whole-number cases are exactly where floor and ceil disagreed.
        assert_eq!(nearest_rank_index(100, 0.99), 98);
        assert_eq!(nearest_rank_index(100, 0.50), 49);
        assert_eq!(nearest_rank_index(10, 0.50), 4);
        assert!(
            nearest_rank_index(100, 0.99) < 99,
            "a p99 that lands on the last index is the maximum, not a percentile"
        );
        // Fractional n*p: both conventions always agreed here, and the answer must not move.
        assert_eq!(nearest_rank_index(5, 0.5), 2);
        assert_eq!(nearest_rank_index(7, 0.9), 6);
        // The ends stay in range: p=0 is the smallest sample, p=1 the largest, never an out-of-bounds
        // rank or a rank of zero.
        for n in 1..200usize {
            assert_eq!(nearest_rank_index(n, 0.0), 0);
            assert_eq!(nearest_rank_index(n, 1.0), n - 1);
            for p in [0.5, 0.9, 0.95, 0.99] {
                assert!(nearest_rank_index(n, p) < n);
            }
        }
    }

    // ---- properties ---------------------------------------------------------------------------------

    proptest! {
        // A rise steep enough to matter is never certified steady, at any window size, sample count,
        // or threshold pair in a realistic range. "Steep enough to matter" is necessary and honest:
        // the gate is a threshold, not a leak detector, and plateau.sh documents the same limit (a
        // rate below the certifying boundary genuinely does pass, on purpose, at 1.5 MiB/min on a 120
        // MiB base with the real 1%/60s defaults). This proves the trend test actually fires for
        // anything past its own boundary, for any window/sample-count combination, not just the one
        // worked example above.
        #[test]
        fn rising_series_above_the_trend_boundary_is_never_steady(
            window_s in 10.0f64..300.0,
            n in 20usize..200,
            trend_pct in 0.1f64..5.0,
            range_pct in 0.1f64..5.0,
            margin in 3.0f64..20.0,
        ) {
            let base = 120.0;
            let dt = window_s / (n as f64 - 1.0);
            // Continuous-approximation boundary from the calibration note; go well past it (margin
            // 3x-20x) so discretization error at small n can never flip the assertion.
            let boundary = 1.2 * base * trend_pct / window_s;
            let rate = boundary * margin;
            let series = linear_series(base, rate, dt, n);
            let verdict = plateau_check(&series, window_s, trend_pct, range_pct);
            prop_assert!(!verdict.is_steady());
        }

        // Too few samples is always Undecidable, never a false NotSteady or Steady, regardless of what
        // the samples actually contain.
        #[test]
        fn fewer_than_four_samples_is_always_undecidable(
            n in 0usize..4,
            base in -100.0f64..1000.0,
            d in -50.0f64..50.0,
        ) {
            let s = mkseries(base, d, n);
            // Bound first: `prop_assert!` stringifies its expression as a FORMAT STRING, so a
            // `{ .. }` pattern inside the macro is parsed as a placeholder and fails to compile.
            let too_few = matches!(
                plateau_check(&s, 9_999.0, 1.0, 2.0),
                Verdict::Undecidable(Undecidable::TooFewReadings { .. })
            );
            prop_assert!(too_few);
        }

        // growth_rate on an exactly linear series recovers that slope: a least-squares fit of exactly
        // linear data is exact, not merely close, up to floating-point error.
        #[test]
        fn growth_rate_recovers_a_known_slope(
            rate in -500.0f64..500.0,
            dt in 0.1f64..10.0,
            n in 2usize..100,
        ) {
            let s = linear_series(120.0, rate, dt, n);
            match growth_rate(&s) {
                Measurement::Measured(v) => prop_assert!((v - rate).abs() < 1e-6 * rate.abs().max(1.0)),
                other => prop_assert!(false, "expected a measured rate, got {other:?}"),
            }
        }
    }
}
