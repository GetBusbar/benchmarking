// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// The load generator, in Rust. `otb loadgen` (this module) is run as a subprocess by `run.rs`'s
// `load_window`.
//
// It prints a stats line (`rps=<f64> fail=%d ... p50us=%d ...`) that `engine/src/loadgen.rs::
// parse_ugen_line` parses on the other end; the two must stay in the same shape. `rps` is a FLOAT,
// not a count: below 1/s the rate is fractional and printing it as an integer would send `rps=0`
// for a window that carried requests. See `UgenStats::rps` for the full reasoning.
//
// ONE ASYNC TASK PER UNIT OF CONCURRENCY, NOT ONE OS THREAD.
//
// This module used to say "std only, and threads rather than async on purpose ... an async runtime
// would add a scheduler between the measurement and the clock for no benefit AT THIS CONCURRENCY".
// That last clause was the load-bearing one, and the concurrency search outgrew it. A thread per
// connection means the instrument cannot honour the number it is asked for: a field run sweeping
// toward 32k held tens of thousands of native threads on the six cores `taskset` pins this process
// to, sat at a 1-minute load average over 24,000 for 45 minutes, and never converged. Every probe
// past that point measured the rig's own scheduler thrashing rather than the gateway, and the
// search had no way to tell the two apart - it just kept climbing. A task costs a few KB against a
// thread's full stack, so the ramp reaches a real ceiling instead of collapsing into one.
//
// The dependency bar the old comment set ("every dependency here has to be audited before anyone
// trusts the numbers") is MET, not waived: the mock - the reference instrument every published
// number is judged against, and the thing whose throughput decides whether a result is suppressed
// as mock-bound - has always run on tokio. This adds no crate the measurement path did not already
// rest on.
//
// What did NOT change: the wire handling. Connection reuse, the fresh-vs-reused failure
// attribution, HTTP framing, the response budget and the non-2xx rule are the same logic, because
// those are what the published numbers mean.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Hard ceiling on one request/response exchange, independent of the socket's per-read timeout.
const RESPONSE_BUDGET: Duration = Duration::from_secs(30);

/// Hard ceiling on ONE connect attempt. A bound of ours exactly as `RESPONSE_BUDGET` is, and named
/// so the code that charges a connect timeout can say which bound fired.
const CONNECT_BUDGET: Duration = Duration::from_secs(5);

/// How soon after the request a close on a REUSED connection can still be our reuse being stale. An
/// idle keep-alive close is already on its way when the request is written, so it shows within a
/// round trip; a later one is the peer dropping a request it had accepted.
const STALE_REUSE_BOUND: Duration = Duration::from_millis(100);

/// Whether a connection that ended with no response, `waited` after its request was started, was a
/// stale reuse (sent again, uncounted) rather than the target's failure.
fn is_stale_reuse(fresh: bool, waited: Duration) -> bool {
    !fresh && waited < STALE_REUSE_BOUND
}

/// How many failing exchanges a window keeps the bytes of. Diagnostics only: nothing measured
/// reads them, and they never cross into `GenStats`.
pub const FAILURE_SAMPLE_LIMIT: usize = 8;
/// How many response bytes each kept failure holds.
pub const FAILURE_RESPONSE_BYTES: usize = 1024;
/// Ceiling on the `failure_samples=` field the child appends to its stats line, in hex characters.
/// Enforced HERE, at the producer, by dropping whole samples from the end, so the parent never
/// receives (and the run log never carries) more than this per window.
pub const FAILURE_SAMPLES_HEX_CAP: usize = 32 * 1024;

/// The first bytes of one failing exchange, kept as evidence of WHAT the peer sent.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailureSample {
    pub kind: String,
    pub response_hex: String,
    pub response_excerpt: String,
    pub prefix_truncated: bool,
}

/// A bounded sink for failure evidence, shared by every lane of one window.
///
/// BOUNDED BY A CLAIM, not by the lock: a slot is claimed with one atomic update and only the
/// first `FAILURE_SAMPLE_LIMIT` claimants ever allocate or take the mutex, so a window where every
/// one of 10,000 lanes fails pays one relaxed atomic load per failure past the eighth and nothing
/// else. Successes never enter this path.
#[derive(Default)]
pub struct FailureCapture {
    claimed: AtomicUsize,
    samples: Mutex<Vec<FailureSample>>,
}

impl FailureCapture {
    pub fn record(&self, kind: &str, response: &[u8]) {
        self.record_parts(kind, response, &[]);
    }

    /// Record `first` followed by `second` (a head and whatever body bytes arrived with it).
    pub fn record_parts(&self, kind: &str, first: &[u8], second: &[u8]) {
        if self.claimed.load(Ordering::Relaxed) >= FAILURE_SAMPLE_LIMIT
            || self
                .claimed
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < FAILURE_SAMPLE_LIMIT).then_some(n + 1)
                })
                .is_err()
        {
            return;
        }
        let prefix: Vec<u8> = first
            .iter()
            .chain(second)
            .take(FAILURE_RESPONSE_BYTES)
            .copied()
            .collect();
        let sample = FailureSample {
            kind: kind.to_string(),
            response_hex: hex(&prefix),
            response_excerpt: String::from_utf8_lossy(&prefix).into_owned(),
            prefix_truncated: first.len().saturating_add(second.len()) > prefix.len(),
        };
        self.samples
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sample);
    }

    pub fn samples(&self) -> Vec<FailureSample> {
        self.samples
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The ` failure_samples=<hex of JSON>` suffix for the stats line, or an empty string when there is
/// nothing to say. Capped at `FAILURE_SAMPLES_HEX_CAP` by dropping whole samples from the end, so
/// the field is always one decodable value rather than a truncated one.
pub fn failure_samples_field(samples: &[FailureSample]) -> String {
    let mut keep = samples.len().min(FAILURE_SAMPLE_LIMIT);
    while keep > 0 {
        match serde_json::to_vec(&samples[..keep]) {
            Ok(json) if json.len() * 2 <= FAILURE_SAMPLES_HEX_CAP => {
                return format!(" failure_samples={}", hex(&json));
            }
            Ok(_) => keep -= 1,
            Err(e) => {
                eprintln!("loadgen: failure evidence could not be serialised ({e}); omitted");
                return String::new();
            }
        }
    }
    String::new()
}

pub struct GenConfig {
    pub addr: SocketAddr,
    pub path: String,
    pub body: String,
    pub headers: Vec<(String, String)>,
    pub concurrency: u32,
    pub duration: Duration,
    /// Time the upstream takes to first byte, mirrored into the request so the mock paces itself.
    pub ttft_ms: u32,
}

#[derive(Debug, Default, Clone)]
pub struct GenStats {
    /// Successes that COMPLETED inside the window: the rate's numerator.
    pub ok: u64,
    /// Successes still running when the window closed, answered after it. Not throughput the window
    /// sustained, but requests the gateway did serve: their latencies are in `latencies_us` and
    /// their CPU is in the window's cost.
    pub late_ok: u64,
    pub fail: u64,
    pub elapsed_s: f64,
    /// Set when the window never ran at the requested concurrency, so it is not a measurement of the
    /// gateway at any concurrency we could name. Under threads that meant the OS refusing a thread;
    /// under tasks it means the runtime itself could not be built, which is the same class of fact:
    /// the rig failed to pose the question, and that is never a gateway result.
    pub spawn_failed: bool,
    /// Connections the RIG could not make, as distinct from requests the gateway refused.
    ///
    /// A TCP connection needs a unique (src ip, src port, dst ip, dst port). Every window here talks
    /// to ONE destination, so simultaneous connections are bounded by this host's ephemeral source
    /// ports - `net.ipv4.ip_local_port_range`, which defaults to about 28,000 - and running out
    /// raises EADDRNOTAVAIL on connect. That is our limit, not the gateway's, and it used to land in
    /// `fail` beside a genuine refusal where nothing downstream could tell them apart: the search
    /// would read its own port exhaustion as the gateway's ceiling and publish it.
    ///
    /// Counted separately so a window that ran out of rig can be recognised as one. EMFILE/ENFILE
    /// (out of file descriptors) are the same class and counted here too.
    pub rig_refused: u64,
    /// Requests a bound of OURS cut short: `RESPONSE_BUDGET` on an exchange, or `CONNECT_BUDGET` on
    /// a connect that never completed. Also counted in `fail`, because a caller waiting thirty
    /// seconds got nothing - but separable, so a window failing for our reason cannot look identical
    /// to one failing for the gateway's.
    ///
    /// A CONNECT TIMEOUT IS NOT `rig_refused`. `rig_refused` is the claim "this host had no
    /// ephemeral port or descriptor left", and `run.rs` treats a window containing any of those as
    /// UNMEASURED, so filing a hung gateway there would erase the very failure it caused. A connect
    /// timeout carries no evidence about which side ran out; what is certainly true is that our
    /// five-second bound fired, which is exactly what this counter says.
    pub budget_exceeded: u64,
    /// Every successful request's latency, microseconds, `ok` and `late_ok` alike. Percentiles are
    /// computed from this rather than from a running estimate: an approximate p99 is the one number
    /// nobody can check later.
    pub latencies_us: Vec<u64>,
    /// The p50/p99, already computed. `run()` leaves these `None`: its caller has `latencies_us` and
    /// can call `pct_us` itself. `run.rs::load_window_at` sets them instead, because raw per-request
    /// latencies never cross the subprocess boundary - `otb loadgen`'s stdout is the one `k=v` stats
    /// line (`loadgen.rs::parse_ugen_line`), which already carries the percentiles the child computed
    /// over samples that do not exist in this process. `pct_us(0.99)` on an empty `latencies_us` would
    /// silently read as p99=0 instead of "not measured here", so the subprocess path fills these
    /// explicitly rather than leaving a caller to rediscover that distinction.
    pub p50_us: Option<u64>,
    pub p99_us: Option<u64>,
}

impl GenStats {
    /// Completed requests per second. A WHOLE NUMBER AT OR ABOVE 1/s, AND FRACTIONAL BELOW IT.
    ///
    /// This returned `u64` via `(ok as f64 / elapsed_s) as u64`, which truncates toward zero - so a
    /// rung that completed one request in four seconds published `0`. That is not a rounding
    /// difference, it is a false statement: `0` says the gateway carried nothing when it carried
    /// 0.25/s. plano hit it twice (c=256 on two cells, `rps: 0` sitting beside a `p99_us` of 3.4 s),
    /// and both external auditors had to carry a documented special case - "a percentile cannot exist
    /// without a completed request, so the rate merely rounded down" - to avoid calling a correct
    /// engine wrong.
    ///
    /// THE SPLIT IS DELIBERATE, rather than simply returning the exact float everywhere. Below 1/s,
    /// truncation destroys the entire magnitude of the answer, so precision there is the whole point.
    /// At or above 1/s, `trunc()` reproduces every number this engine has ever published EXACTLY -
    /// so the change cannot quietly move a single existing figure while fixing the one case that was
    /// wrong, and 44,363.7 req/s is not made truer by carrying a tenth.
    ///
    /// Sub-1/s rates are not a curiosity. They are what a gateway collapsing under concurrency looks
    /// like, which is precisely where the board must not round the evidence away to zero.
    pub fn rps(&self) -> f64 {
        if self.elapsed_s <= 0.0 {
            return 0.0;
        }
        let exact = self.ok as f64 / self.elapsed_s;
        // A non-finite rate is the rig malfunctioning, and `as i64` on an infinity SATURATES rather
        // than wrapping - publishing 9,223,372,036,854,775,807 req/s as though it were a measurement.
        // Guarded the same way `stats` now guards its order statistics.
        if !exact.is_finite() {
            return 0.0;
        }
        if exact >= 1.0 {
            exact.trunc()
        } else {
            exact
        }
    }

    /// Every request the gateway answered for this window, in it or in its drain. This is the
    /// population `latencies_us` holds, and what the gateway's CPU over the window was spent on.
    pub fn answered(&self) -> u64 {
        self.ok + self.late_ok
    }

    /// Nearest-rank percentile, through `stats::nearest_rank_index` so this cannot drift from the
    /// streaming percentiles it is published beside: a convention that differs by one index from
    /// what a reader of the published numbers assumes is a silent disagreement, not a rounding
    /// difference, and this engine shipped exactly that disagreement (ledger SRCH-04) until the
    /// rank moved into one function.
    pub fn pct_us(&self, q: f64) -> u64 {
        Self::pct_of(&self.sorted_latencies(), q)
    }

    /// Sort once. `stats_line` needs two percentiles, and cloning the whole vector per call held
    /// several copies of millions of samples for a run long enough to matter.
    fn sorted_latencies(&self) -> Vec<u64> {
        let mut v = self.latencies_us.clone();
        v.sort_unstable();
        v
    }

    fn pct_of(v: &[u64], q: f64) -> u64 {
        if v.is_empty() {
            return 0;
        }
        v[crate::stats::nearest_rank_index(v.len(), q)]
    }

    /// The exact line the Go generator prints, so every existing parser reads this unchanged.
    pub fn stats_line(&self) -> String {
        let sorted = self.sorted_latencies();
        let p50 = Self::pct_of(&sorted, 0.50);
        let p99 = Self::pct_of(&sorted, 0.99);
        format!(
            "rps={} fail={} p50={:.2} p99={:.2} p50us={} p99us={} ok={} lateok={} rigrefused={} budgetexceeded={} spawnfailed={}",
            self.rps(),
            self.fail,
            p50 as f64 / 1000.0,
            p99 as f64 / 1000.0,
            p50,
            p99,
            self.ok,
            self.late_ok,
            // ACROSS THE SUBPROCESS BOUNDARY TOO. The load generator is a child process and this
            // line is everything the parent learns from it, so a count that stops here would leave
            // the parent unable to tell its own port exhaustion from the gateway refusing - which is
            // the whole reason the count exists.
            self.rig_refused,
            self.budget_exceeded,
            // AND `spawn_failed`, for the same reason as the two above. The OS refusing a thread means
            // the window never ran at the concurrency it claims - a RIG limit the parent's search must
            // stop on rather than read as a turnover. The parent had a check for it
            // (`if stats.spawn_failed` in run.rs) that could NEVER fire on this path: the flag stopped
            // at this boundary and the parent hardcoded it to false, so a child that could not spawn
            // its threads reported a perfectly ordinary window.
            u8::from(self.spawn_failed)
        )
    }
}

/// What one connection-holder measured. Owned per task and merged once at the end, so the hot path
/// never touches a shared lock: under a thread per connection a single `Mutex<GenStats>` was only
/// contended at join time, but with tasks the same pattern would serialise thousands of wakeups.
#[derive(Default)]
struct WorkerStats {
    ok: u64,
    /// See `GenStats::late_ok`.
    late_ok: u64,
    fail: u64,
    /// Connections this HOST could not make (ephemeral ports or descriptors exhausted), as opposed
    /// to requests the gateway refused. See `GenStats::rig_refused`.
    rig_refused: u64,
    /// Requests a bound of ours cut short (`RESPONSE_BUDGET` or `CONNECT_BUDGET`). Counted as
    /// failures AND counted here, so a window whose failures are really our own timeout can be
    /// recognised as one.
    budget_exceeded: u64,
    lat: Vec<u64>,
}

impl WorkerStats {
    /// Charge a connect that produced no connection. Always a failure - nothing was answered - and
    /// always attributed, because "our port range ran out", "our connect bound fired" and "the peer
    /// refused" are three different claims that used to arrive as one number.
    fn charge_connect_fault(&mut self, fault: ConnectFault) {
        self.fail += 1;
        match fault {
            ConnectFault::RigExhausted => self.rig_refused += 1,
            ConnectFault::OurConnectBound => self.budget_exceeded += 1,
            ConnectFault::PeerRefused => {}
        }
    }

    /// Record a request that was answered. One sent inside the window and answered after it keeps
    /// its latency: a lane has one request in flight when the window closes, and it is more often
    /// than not a long one, so leaving it out took the slowest answers out of the tail.
    fn charge_answer(&mut self, window: &Window, sent: Instant, done: Instant) {
        if window.contains(done) {
            self.ok += 1;
        } else if window.overlaps(sent, done) {
            self.late_ok += 1;
        } else {
            return;
        }
        self.lat.push(done.duration_since(sent).as_micros() as u64);
    }
}

/// Which side a connect attempt that produced no connection belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectFault {
    /// EADDRNOTAVAIL/EADDRINUSE (no ephemeral source port) or EMFILE/ENFILE (no descriptor): THIS
    /// HOST ran out, and the gateway was never asked anything.
    RigExhausted,
    /// `CONNECT_BUDGET` elapsed with no answer. Ours in the same sense `RESPONSE_BUDGET` is: the
    /// peer may be wedged, may be blackholing SYNs, may be behind a full accept backlog, and this
    /// side cannot tell - but it CAN say that the thirty seconds a caller would have waited was cut
    /// at five by us. Filed as a failure with that attribution rather than as a bare `fail`, which
    /// used to read exactly like a refusal.
    OurConnectBound,
    /// Refused, unreachable, reset: the peer's answer, and the only one of the three that is the
    /// gateway's own failure.
    PeerRefused,
}

/// Classify a connect that produced no connection. `None` means our own `CONNECT_BUDGET` elapsed
/// rather than the OS answering at all.
fn connect_fault(err: Option<&std::io::Error>) -> ConnectFault {
    let Some(e) = err else {
        return ConnectFault::OurConnectBound;
    };
    let ours = matches!(
        e.kind(),
        std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::AddrInUse
    ) || matches!(e.raw_os_error(), Some(23) | Some(24));
    if ours {
        ConnectFault::RigExhausted
    } else {
        ConnectFault::PeerRefused
    }
}

/// THE MEASURED WINDOW, so the rate's numerator and its denominator describe the same interval.
///
/// `elapsed_s` is the sleep between these two instants. Everything a task did outside them used to
/// land in `ok` anyway: the spawn ramp before `start`, and - the one that matters - the drain after
/// `end`, where every lane's in-flight response completed and was counted against a denominator that
/// had already stopped. At high concurrency with slow responses that is one extra success per lane
/// for free, which biases the peak search toward exactly the high rungs it is climbing toward.
/// Those answers are counted apart (`late_ok`), and their latencies are kept.
///
/// Published as the two instants happen, never guessed: `start` once every task exists, `end` when
/// the sleep returns and BEFORE the stop flag is set, so no task can be past the end without being
/// able to see it.
#[derive(Default)]
struct Window {
    start: OnceLock<Instant>,
    end: OnceLock<Instant>,
}

impl Window {
    /// Whether a SUCCESS that completed at `at` belongs to the window's RATE. Completion, not
    /// start: a request is a success when its response arrived, and that is the instant the rate
    /// counts. Its latency is kept wherever it overlapped the window (`charge_answer`).
    fn contains(&self, at: Instant) -> bool {
        match (self.start.get(), self.end.get()) {
            // The clock has not started, so this is the spawn ramp: real work, but outside the
            // interval `elapsed_s` measures, and counting it inflates the same rate from the other
            // end.
            (None, _) => false,
            // The window is open. `end` is published before the stop flag, so a task that has not
            // seen an end has not passed one.
            (Some(s), None) => at >= *s,
            (Some(s), Some(e)) => at >= *s && at <= *e,
        }
    }

    /// Whether a FAILURE that ran over `[from, to]` belongs to the measured window: any part of it
    /// inside is enough.
    ///
    /// Not judged at completion like the rate, because a failure can take far longer than the
    /// window to show (a 504 after 15 s, our own 30 s bound). Judged there, a lane the gateway
    /// wedged for the whole window was counted nowhere and the rung read as clean. Nothing here ends
    /// a request early: every lane is awaited to its real outcome, and the engine does nothing to
    /// the gateway until this process has exited.
    fn overlaps(&self, from: Instant, to: Instant) -> bool {
        self.start.get().is_some_and(|s| to >= *s) && self.end.get().is_none_or(|e| from <= *e)
    }
}

/// One connection-holder's request loop. Opens a connection and reuses it, reconnecting on failure,
/// because a fresh TCP handshake per request would measure the kernel rather than the gateway.
///
/// `response_budget` is `RESPONSE_BUDGET` in every real window; a parameter so a test can let it
/// expire without waiting out the real one.
async fn worker(
    addr: SocketAddr,
    req: Arc<String>,
    stop: Arc<AtomicBool>,
    window: Arc<Window>,
    failures: Arc<FailureCapture>,
    response_budget: Duration,
) -> WorkerStats {
    let mut w = WorkerStats {
        ok: 0,
        late_ok: 0,
        fail: 0,
        rig_refused: 0,
        budget_exceeded: 0,
        lat: Vec::with_capacity(1024),
    };
    let mut conn: Option<TcpStream> = None;
    // ALLOCATED ONCE, reused across every request this task sends: a fresh Vec per response would
    // put an allocator call in the timed hot path of every exchange, for a task that runs for the
    // whole window at whatever RPS the sweep is driving. `read_response` clears it, never replaces it.
    let mut acc: Vec<u8> = Vec::with_capacity(8192);

    // Whether the connection about to be used was opened THIS iteration. A peer vanishing on a
    // brand-new connection is a real failure; the same thing on a connection we chose to reuse is
    // our reuse being stale, and counting it against the target would publish our bookkeeping as
    // its failure rate.
    let mut fresh;
    while !stop.load(Ordering::Relaxed) {
        fresh = false;
        if conn.is_none() {
            fresh = true;
            // Both a connect error and a connect timeout mean no connection, and neither is a
            // request the target answered. WHICH SIDE ran out matters, though, and all three
            // answers - the rig out of ports/descriptors, our own connect bound firing, the peer
            // refusing - used to arrive as one undifferentiated `fail`.
            let connect_started = Instant::now();
            let fault = match tokio::time::timeout(CONNECT_BUDGET, TcpStream::connect(addr)).await {
                Ok(Ok(s)) => {
                    let _ = s.set_nodelay(true);
                    conn = Some(s);
                    None
                }
                Ok(Err(e)) => Some(connect_fault(Some(&e))),
                Err(_) => Some(connect_fault(None)),
            };
            if let Some(fault) = fault {
                if window.overlaps(connect_started, Instant::now()) {
                    w.charge_connect_fault(fault);
                    failures.record(
                        match fault {
                            ConnectFault::RigExhausted => "host_connect_exhaustion",
                            ConnectFault::OurConnectBound => "connect_budget_exceeded",
                            ConnectFault::PeerRefused => "connect_error",
                        },
                        &[],
                    );
                }
                // BACK OFF. Without this the loop spins at connect-refusal speed (microseconds on
                // loopback) once a gateway stops accepting, burning a core and inflating `fail`
                // into a measure of how fast connect can fail rather than a request count.
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
        }
        let Some(s) = conn.as_mut() else { continue };
        let t0 = Instant::now();
        let response_deadline = t0 + response_budget;

        // The write is under the same deadline as the read: a peer that stops reading would
        // otherwise hold this task, and the whole run waiting on it, forever.
        let sent = tokio::time::timeout_at(response_deadline.into(), s.write_all(req.as_bytes()));
        let sent = sent.await;
        let outcome = if matches!(sent, Ok(Ok(()))) {
            read_response(s, response_deadline, &mut acc).await
        } else {
            // Nothing was read for THIS request; the buffer still holds the previous response.
            acc.clear();
            match sent {
                Err(_) => Exchange::BudgetExceeded,
                Ok(_) if fresh => Exchange::Failed,
                // A write that fails on a REUSED connection is the same case as a read that sees
                // nothing: the peer had closed it.
                Ok(_) => Exchange::ClosedBeforeAnyBytes,
            }
        };

        // The rate counts a success where it finished; a latency and a failure count wherever they
        // overlapped (see `Window`). The connection bookkeeping happens either way: a broken
        // connection is still broken after the window closes.
        let done = Instant::now();
        match outcome {
            Exchange::Reusable => w.charge_answer(&window, t0, done),
            // ANSWERED, and the peer said that was the last one on this connection. A success: the
            // target did exactly what it advertised. Only the connection is discarded.
            Exchange::LastOnConnection => {
                w.charge_answer(&window, t0, done);
                conn = None;
            }
            // A stale connection we chose to reuse. The request never reached a listening peer, so
            // it is neither a success nor the target's failure: reconnect and send it again. Not
            // counted, and no latency recorded, because nothing was measured.
            Exchange::ClosedBeforeAnyBytes if is_stale_reuse(fresh, done.duration_since(t0)) => {
                conn = None;
            }
            // Out of budget is a failure the caller would have felt, and also a bound of ours, so it
            // is counted in both places rather than hidden in one.
            Exchange::BudgetExceeded => {
                if window.overlaps(t0, done) {
                    w.fail += 1;
                    w.budget_exceeded += 1;
                    failures.record("response_budget_exceeded", &acc);
                }
                conn = None;
            }
            // The same thing on a connection opened moments ago, or long after the request was sent,
            // is the target refusing to answer.
            Exchange::ClosedBeforeAnyBytes | Exchange::Failed => {
                if window.overlaps(t0, done) {
                    w.fail += 1;
                    failures.record("http_framing_or_connection_failure", &acc);
                }
                conn = None; // a broken connection is not reused: the next request would inherit its state
            }
        }
    }

    w
}

/// Build the one request every task in this window sends, or refuse to build it.
///
/// A HEADER IS INTERPOLATED INTO THE WIRE FORMAT, so a value carrying CRLF is not a header value at
/// all: `x-route: a\r\nx-other: b` puts a second header on the wire, and `\r\n\r\n` ends the head
/// and makes the rest of the value a second request on the connection. The header list comes across
/// a process boundary from the manifest (`loadgen::decode_headers`), which is exactly the kind of
/// input that must not be able to choose what bytes this generator sends.
///
/// REFUSED, NOT SANITISED. Stripping the CRLF would send a header the manifest did not write -
/// silently a different credential or a different routing key - and publish the resulting numbers
/// under the pairing the manifest asked for. A window that cannot pose the question honestly does
/// not run: `run` turns this into `spawn_failed`, the same "the rig never asked" answer a runtime
/// that would not build gets.
fn build_request(cfg: &GenConfig) -> Result<String, String> {
    // ONE RULE, SHARED WITH THE PROBE AND STREAMING LANES. This check used to live here, spelled
    // out, and only here: `http::send` and `http::build_sse_request` interpolated the same
    // manifest-supplied path and headers raw, so the probe, streaming and re-verify lanes stayed
    // injectable while this one was not (ledger RIG-12). A rule enforced on one of three lanes is a
    // lane a reader thinks is covered, so it moved to `http::unsendable_request` and all three call
    // it.
    if let Some(why) = crate::http::unsendable_request(&cfg.path, &cfg.headers) {
        return Err(why);
    }
    let mut h = String::new();
    for (k, v) in &cfg.headers {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    Ok(format!(
        "POST {} HTTP/1.1\r\n{}{}content-length: {}\r\n{}\r\n{}",
        cfg.path,
        crate::http::host_line(cfg.addr, &cfg.headers),
        crate::http::content_type_line(&cfg.headers),
        cfg.body.len(),
        h,
        cfg.body
    ))
}

/// The most response body the generator will accumulate for one exchange.
///
/// A rig bound, and named so it can be reasoned about: it was a bare `1 << 20` buried in the read
/// loop. Generous by three orders of magnitude against what this rig actually asks for - every body
/// it sends caps the response at a handful of tokens, so the mock's replies are around a kilobyte -
/// which is what makes exceeding it a signal worth printing rather than a routine truncation.
const RESPONSE_ACC_CAP: usize = 1 << 20;

/// What one request/response exchange did to the connection.
///
/// The generator reuses connections, so a failure on a REUSED one must be told apart from a failure
/// on a fresh one: attributing a stale-connection close to the target would count a peer that
/// answered correctly and simply closed as advertised as a failed request, halving throughput and
/// failing the clean-window gate for a peer that did nothing wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exchange {
    /// A complete response, and the connection may carry another request.
    Reusable,
    /// A complete response, and the peer said this is the last one on this connection. A SUCCESS:
    /// the request was answered. The connection is simply not reused.
    LastOnConnection,
    /// The peer went away before a single byte of response arrived. On a REUSED connection that is a
    /// stale connection - the peer closed an idle one - not a failed request, because the request
    /// never reached a server that was listening. On a FRESH connection, or later than
    /// `STALE_REUSE_BOUND` after the request, it is a real failure.
    ClosedBeforeAnyBytes,
    /// A genuine failure: a non-2xx, a malformed head, a truncated body.
    Failed,
    /// The request did not complete inside `RESPONSE_BUDGET`.
    ///
    /// STILL A FAILURE - a gateway that cannot answer one request in thirty seconds has failed any
    /// caller that was waiting - but a failure whose bound is OURS, and the artifact has to be able
    /// to say so. Every other rig limit that ever bound was invisible for exactly this reason: it
    /// landed in the same counter as a genuine refusal and nothing downstream could separate them.
    /// The budget is roughly a thousand times the slowest gateway this field has measured, so this
    /// should never fire; "should never fire" is what was true of the ephemeral port range until it
    /// did.
    BudgetExceeded,
}

/// Whether the peer announced it will close after this response.
///
/// HTTP/1.0 defaults to close and must opt IN to keep-alive; HTTP/1.1 defaults to keep-alive and
/// opts out with `connection: close`. Getting that default backwards is what makes a well-behaved
/// HTTP/1.0 peer look like it is failing half its requests.
fn peer_will_close(head_lower: &str) -> bool {
    let says = |name: &str| {
        head_lower
            .lines()
            .any(|l| l.starts_with("connection:") && l.contains(name))
    };
    if says("close") {
        return true;
    }
    head_lower.starts_with("http/1.0") && !says("keep-alive")
}

/// Read one response and discard it. Only success or failure matters here; the body is the mock's
/// canned reply and parsing it would charge the gateway for our own JSON cost.
///
/// `acc` is the caller's scratch buffer, reused across every request on this task rather than
/// allocated fresh per call: cleared here, not replaced, so its capacity survives from one exchange
/// to the next instead of paying an allocator call inside the timed hot path of every request.
async fn read_response(s: &mut TcpStream, deadline: Instant, acc: &mut Vec<u8>) -> Exchange {
    // A PER-READ TIMEOUT IS NOT A BOUND. A peer that trickles one byte at a time keeps a task
    // inside this function effectively forever, and `run()` waits on every task before it can
    // report, so one wedged task delays the whole window. This deadline is the bound.
    let mut buf = [0u8; 8192];
    acc.clear();
    let mut hdr_end: Option<usize> = None;
    // Parsed ONCE when the headers complete, then reused. Re-decoding and re-lowercasing the head
    // on every read put an allocation per read inside the timed window, which is charged to the
    // gateway. `scanned` is where the chunked parse resumes (the next unparsed chunk-size line):
    // rescanning the whole body on each read is O(N^2) in the number of reads, and chunked is the
    // normal framing for a gateway that streams, so this was the worst case rather than the rare one.
    let mut framing_kind: Option<Framing> = None;
    let mut scanned: usize = 0;
    let mut closing = false;
    let mut interim: usize = 0;
    let complete = |closing: bool| {
        if closing {
            Exchange::LastOnConnection
        } else {
            Exchange::Reusable
        }
    };
    loop {
        if hdr_end.is_none() {
            if let Some(he) = crate::http::find_head_end(acc) {
                let head = String::from_utf8_lossy(&acc[..he]).to_lowercase();
                if !head.starts_with("http/1.1 2") && !head.starts_with("http/1.0 2") {
                    // An interim (1xx) head is not the answer: drop it and read on to the final one.
                    if interim < crate::http::MAX_INTERIM_HEADS
                        && crate::http::is_interim_head(&acc[..he])
                    {
                        interim += 1;
                        acc.drain(..he);
                        continue;
                    }
                    return Exchange::Failed;
                }
                closing = peer_will_close(&head);
                framing_kind = Some(framing(&head));
                hdr_end = Some(he);
                scanned = he;
            }
        }
        if let (Some(he), Some(kind)) = (hdr_end, framing_kind.as_ref()) {
            match kind {
                Framing::Length(n) => match he.checked_add(*n) {
                    Some(end) if acc.len() >= end => return complete(closing),
                    Some(_) => {}
                    None => return Exchange::Failed,
                },
                Framing::Chunked => {
                    // PARSED BY CHUNK SIZE, not by searching for `0\r\n\r\n`. A byte search ended
                    // the response early on a chunk whose DATA held that sequence (leaving the rest on
                    // a connection about to be reused, so the next exchange read body bytes as its
                    // head), and never ended one whose last chunk carried trailers or an extension
                    // (`0\r\nX: y\r\n\r\n`, `0;ext\r\n\r\n`), so a correct gateway waited out the
                    // whole budget. `scanned` is where the next unparsed chunk-size line starts, so
                    // each read resumes there instead of rescanning the body.
                    match scan_chunks(acc, scanned.max(he)) {
                        ChunkScan::Complete => return complete(closing),
                        ChunkScan::NeedMore(at) => scanned = at,
                        ChunkScan::Malformed => return Exchange::Failed,
                    }
                }
                // An until-close body is only complete once the peer actually closes, which the
                // n == 0 arm below handles. Returning here would call a body complete the moment the
                // headers landed and charge the gateway nothing for sending it.
                Framing::UntilClose => {}
                Framing::Malformed => return Exchange::Failed,
            }
        }
        // Bound the read by what is LEFT of the budget. A fixed per-read timeout on top of a
        // deadline check makes the real ceiling twice the advertised one: the check passes at
        // deadline-minus-a-moment, then the read blocks for its own full timeout.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Exchange::BudgetExceeded;
        }
        let n = match tokio::time::timeout(remaining, s.read(&mut buf)).await {
            // THE DEADLINE ELAPSED, and that is our bound firing, never a stale connection. This
            // read is bounded by what is left of `RESPONSE_BUDGET`, so `Err` here means the peer
            // held a live connection for the whole budget and said nothing - a gateway that hangs.
            // Folding it into `ClosedBeforeAnyBytes` made it invisible on a reused connection (the
            // caller retries that case silently: no ok, no fail, nothing but depressed rps) and a
            // bare `fail` on a fresh one, where "our thirty seconds fired" read exactly like a
            // refusal. A timeout is always accounted and always attributed to the bound that fired.
            Err(_) => return Exchange::BudgetExceeded,
            // A read ERROR with nothing received is the peer going away, which the caller reads by
            // freshness: on a reused connection it is a stale connection of ours, on a fresh one it
            // is a failure. An interim head was an answer of sorts, so a close after one is not stale.
            Ok(Err(_)) if acc.is_empty() && interim == 0 => return Exchange::ClosedBeforeAnyBytes,
            Ok(Err(_)) => return Exchange::Failed,
            Ok(Ok(n)) => n,
        };
        if n == 0 {
            if acc.is_empty() && interim == 0 {
                return Exchange::ClosedBeforeAnyBytes;
            }
            // A closed connection completes an until-close body and truncates any other framing.
            return match hdr_end.and_then(|he| {
                let head = String::from_utf8_lossy(&acc[..he]).to_lowercase();
                matches!(framing(&head), Framing::UntilClose).then_some(())
            }) {
                // The peer closed, so there is no connection left to reuse either way.
                Some(()) => Exchange::LastOnConnection,
                None => Exchange::Failed,
            };
        }
        acc.extend_from_slice(&buf[..n]);
        // OUR BUFFER BOUND IS OURS, NOT THE GATEWAY'S FAILURE.
        //
        // This was a bare `1 << 20` returning `Exchange::Failed`: an unnamed constant, no message,
        // and counted in `fail` alongside a genuine non-2xx or a malformed head. Every other bound in
        // this module is deliberately kept apart from a gateway failure - `rig_refused` and
        // `budget_exceeded` exist for exactly that, because folding "our own limit fired" into "the
        // gateway failed" is how a rig's ephemeral port range once got published as a gateway's
        // ceiling. A response over the cap would have been indistinguishable from a broken gateway,
        // and because `SweepProbe` requires `fail == 0` for a clean window it could discard an
        // otherwise-good rung and understate that gateway's throughput with no diagnostic anywhere.
        //
        // `BudgetExceeded` is the existing seam for "a bound WE set stopped this exchange", so this
        // needs no new variant. It still counts in `fail` (the caller got no answer) and, like a
        // timeout, in `budget_exceeded` and the `response_budget_exceeded` samples; only the line
        // below says it was the size.
        if acc.len() > RESPONSE_ACC_CAP {
            eprintln!(
                "loadgen: a response exceeded the rig's own {RESPONSE_ACC_CAP}-byte accumulator, so \
                 this exchange was stopped by OUR bound rather than by the gateway"
            );
            return Exchange::BudgetExceeded;
        }
    }
}

enum Framing {
    Length(usize),
    Chunked,
    UntilClose,
    /// A Content-Length that is present but is not one length: a broken response, exactly as the
    /// probe lane reads it, never an absent header.
    Malformed,
}

/// Where a chunked body stands after the bytes received so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkScan {
    /// The last chunk and its trailer section have arrived.
    Complete,
    /// More bytes are needed; the next chunk-size line starts at this offset.
    NeedMore(usize),
    /// Not chunked framing (a size that is not hex, a chunk not followed by CRLF): a broken response.
    Malformed,
}

/// Walk a chunked body (RFC 9112 section 7.1) from the chunk-size line starting at `at`.
///
/// Each chunk is `<hex size>[;extensions]\r\n<size bytes>\r\n`; the last chunk has size 0 and is
/// followed by optional trailer fields and an empty line. Only sizes are read - the data itself is
/// skipped, never searched - so no byte sequence inside a chunk can end the body.
fn scan_chunks(acc: &[u8], mut at: usize) -> ChunkScan {
    loop {
        let Some(line_len) = find_crlf(&acc[at..]) else {
            return ChunkScan::NeedMore(at);
        };
        let line = &acc[at..at + line_len];
        let size_field = line.split(|b| *b == b';').next().unwrap_or(line);
        let Some(size) = std::str::from_utf8(size_field)
            .ok()
            .map(|t| t.trim_matches([' ', '\t']))
            .filter(|t| !t.is_empty())
            .and_then(|t| usize::from_str_radix(t, 16).ok())
        else {
            return ChunkScan::Malformed;
        };
        let data = at + line_len + 2;
        if size == 0 {
            // The trailer section: zero or more field lines, then an empty line.
            let mut t = data;
            loop {
                let Some(n) = find_crlf(&acc[t..]) else {
                    return ChunkScan::NeedMore(at);
                };
                if n == 0 {
                    return ChunkScan::Complete;
                }
                t += n + 2;
            }
        }
        let Some(end) = data.checked_add(size).and_then(|e| e.checked_add(2)) else {
            return ChunkScan::Malformed;
        };
        if acc.len() < end {
            return ChunkScan::NeedMore(at);
        }
        if acc[end - 2..end] != *b"\r\n" {
            return ChunkScan::Malformed;
        }
        at = end;
    }
}

/// Offset of the first CRLF in `b`, if any.
fn find_crlf(b: &[u8]) -> Option<usize> {
    b.windows(2).position(|w| w == b"\r\n")
}

/// How the body's end is signalled. Absent framing is its own case, never a zero-length body.
fn framing(head_lower: &str) -> Framing {
    if head_lower
        .lines()
        .any(|l| l.starts_with("transfer-encoding:") && l.contains("chunked"))
    {
        return Framing::Chunked;
    }
    let mut lengths = head_lower
        .lines()
        .filter_map(|l| l.strip_prefix("content-length:"))
        .map(crate::http::content_length_value);
    match lengths.next() {
        None => Framing::UntilClose,
        Some(Some(n)) if lengths.all(|l| l == Some(n)) => Framing::Length(n),
        Some(_) => Framing::Malformed,
    }
}

/// Run the load and return the aggregate.
///
/// Stays a BLOCKING function: `otb loadgen`'s contract with `run.rs::load_window_at` is a
/// subprocess that prints one stats line, and nothing above this call is async. The runtime is
/// built here, used, and dropped, so async is an implementation detail of the generator rather than
/// something the engine has to adopt.
pub fn run(cfg: &GenConfig) -> GenStats {
    run_with_evidence(cfg).0
}

/// `run`, plus the bounded failure evidence the window captured (see `FailureCapture`).
///
/// SEPARATE FROM `GenStats` ON PURPOSE: the evidence is diagnostics, and keeping it out of the
/// struct every measurement reads means no count, rate or percentile can ever come to depend on it.
pub fn run_with_evidence(cfg: &GenConfig) -> (GenStats, Vec<FailureSample>) {
    // Worker threads default to `available_parallelism`, which honours the CPU affinity mask
    // `taskset -c $LOADCORES` sets, so the generator still runs on exactly the cores it is pinned
    // to. That pinning is the comparability basis of every published number.
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            // The rig could not pose the question at all. Reported the same way a refused thread
            // was: a window that never ran is not a measurement of the gateway at any concurrency.
            eprintln!("loadgen: could not build the async runtime: {e}");
            return (
                GenStats {
                    spawn_failed: true,
                    ..Default::default()
                },
                Vec::new(),
            );
        }
    };

    let req = match build_request(cfg) {
        Ok(r) => Arc::new(r),
        // The rig could not pose the question honestly, which is the same class of fact as a runtime
        // it could not build: reported as a window that never ran, never as a window of failures the
        // gateway would be charged with.
        Err(why) => {
            eprintln!("loadgen: refusing to send this window's request: {why}");
            return (
                GenStats {
                    spawn_failed: true,
                    ..Default::default()
                },
                Vec::new(),
            );
        }
    };
    let addr = cfg.addr;
    let duration = cfg.duration;
    let concurrency = cfg.concurrency.max(1);

    rt.block_on(async move {
        let stop = Arc::new(AtomicBool::new(false));
        let window = Arc::new(Window::default());
        let failures = Arc::new(FailureCapture::default());
        let mut handles = Vec::with_capacity(concurrency as usize);
        for _ in 0..concurrency {
            handles.push(tokio::spawn(worker(
                addr,
                Arc::clone(&req),
                Arc::clone(&stop),
                Arc::clone(&window),
                Arc::clone(&failures),
                RESPONSE_BUDGET,
            )));
        }

        // THE WINDOW IS THE SLEEP, and it starts once every task exists.
        //
        // The thread version started this clock BEFORE spawning and stopped it AFTER joining, so
        // the spawn ramp and the post-stop drain both landed in the denominator - which deflated
        // rps hardest at exactly the high rungs where spawning was slowest, biasing the search
        // against the concurrencies it was climbing toward. Spawning tasks is cheap enough that the
        // ramp is no longer a meaningful share of the window, and timing the sleep alone is what
        // the original comment always said this measured.
        // AND THE SAME WINDOW IS WHAT COUNTS. `start` opens the interval the tasks credit their
        // completions to; `end` closes it, published BEFORE the stop flag so no task can be past the
        // end without being able to see it. Everything that completes in the drain after `end` is
        // real work that finished outside the interval `elapsed_s` measures, and counting it into
        // `ok` raised rps by one free success per lane - worst at high concurrency with slow
        // responses, which is precisely where the peak search is looking. It goes to `late_ok`, with
        // its latency, and a request that FAILS in the drain is charged as a failure: both were sent
        // in the window (`Window::overlaps`).
        let started = Instant::now();
        let _ = window.start.set(started);
        tokio::time::sleep(duration).await;
        let ended = Instant::now();
        let _ = window.end.set(ended);
        stop.store(true, Ordering::Relaxed);
        let load_elapsed = ended.duration_since(started);

        let mut g = GenStats {
            elapsed_s: load_elapsed.as_secs_f64(),
            ..Default::default()
        };
        for h in handles {
            match h.await {
                Ok(w) => {
                    g.ok += w.ok;
                    g.late_ok += w.late_ok;
                    g.fail += w.fail;
                    g.rig_refused += w.rig_refused;
                    g.budget_exceeded += w.budget_exceeded;
                    g.latencies_us.extend_from_slice(&w.lat);
                }
                // A task that panicked is a HARNESS fault, and its requests are gone. Say so on
                // stderr rather than folding a silent hole into a published rate: the release
                // profile aborts on panic, so this is reachable only in a debug build, and a
                // quietly smaller `ok` would read as the gateway being slower.
                //
                // AND MARK THE WINDOW. A lost lane means the window did not run at the concurrency
                // it reports, which is exactly what `spawn_failed` tells the parent; a stderr line
                // alone left a normal-looking stats line to be scored as the gateway's result.
                Err(e) => {
                    eprintln!("loadgen: a connection task did not finish cleanly: {e}");
                    g.spawn_failed = true;
                }
            }
        }
        (g, failures.samples())
    })
}

/// Dispatch `otb loadgen` across protocol drivers.
/// `LoadDriver::HttpStateless` delegates directly to `run_with_evidence` with zero overhead.
/// MCP drivers enforce strict JSON-RPC 2.0 response validation so HTTP 200 error payloads always
/// count as `fail` rather than successful throughput.
pub fn run_driver_with_evidence(
    cfg: &GenConfig,
    driver: crate::protocols::LoadDriver,
    protocol_version: Option<&str>,
) -> (GenStats, Vec<FailureSample>) {
    use crate::protocols::LoadDriver;
    if driver == LoadDriver::HttpStateless {
        return run_with_evidence(cfg);
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("loadgen: could not build the async runtime: {e}");
            return (
                GenStats {
                    spawn_failed: true,
                    ..Default::default()
                },
                Vec::new(),
            );
        }
    };

    if let Some(why) = crate::http::unsendable_request(&cfg.path, &cfg.headers) {
        eprintln!("loadgen: refusing to send this window's request: {why}");
        return (
            GenStats {
                spawn_failed: true,
                ..Default::default()
            },
            Vec::new(),
        );
    }

    let addr = cfg.addr;
    let path = Arc::new(cfg.path.clone());
    let headers = Arc::new(cfg.headers.clone());
    let ver = Arc::new(protocol_version.unwrap_or("2025-11-25").to_string());
    let duration = cfg.duration;
    let concurrency = cfg.concurrency.max(1);

    rt.block_on(async move {
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let window = Arc::new(Window::default());
        let failures = Arc::new(FailureCapture::default());
        let mut handles = Vec::with_capacity(concurrency as usize);
        for lane in 0..concurrency {
            handles.push(tokio::spawn(mcp_worker(
                McpWorkerCtx {
                    addr,
                    path: Arc::clone(&path),
                    headers: Arc::clone(&headers),
                    protocol_version: Arc::clone(&ver),
                    driver,
                    lane_id: u64::from(lane),
                },
                Arc::clone(&ready),
                Arc::clone(&stop),
                Arc::clone(&window),
                Arc::clone(&failures),
            )));
        }

        // For warm/SSE drivers, wait briefly for per-lane handshakes to finish before opening the
        // timed window so session setup stays outside the measurement interval.
        if matches!(
            driver,
            LoadDriver::McpStreamableWarm | LoadDriver::McpLegacySse
        ) {
            let setup_deadline = Instant::now() + Duration::from_secs(5);
            while ready.load(Ordering::Acquire) < concurrency as usize
                && Instant::now() < setup_deadline
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }

        let started = Instant::now();
        let _ = window.start.set(started);
        tokio::time::sleep(duration).await;
        let ended = Instant::now();
        let _ = window.end.set(ended);
        stop.store(true, Ordering::Relaxed);
        let load_elapsed = ended.duration_since(started);

        let mut g = GenStats {
            elapsed_s: load_elapsed.as_secs_f64(),
            ..Default::default()
        };
        for h in handles {
            match h.await {
                Ok(w) => {
                    g.ok += w.ok;
                    g.late_ok += w.late_ok;
                    g.fail += w.fail;
                    g.rig_refused += w.rig_refused;
                    g.budget_exceeded += w.budget_exceeded;
                    g.latencies_us.extend_from_slice(&w.lat);
                }
                Err(e) => {
                    eprintln!("loadgen: an MCP connection task did not finish cleanly: {e}");
                    g.spawn_failed = true;
                }
            }
        }
        (g, failures.samples())
    })
}

struct McpWorkerCtx {
    addr: SocketAddr,
    path: Arc<String>,
    headers: Arc<Vec<(String, String)>>,
    protocol_version: Arc<String>,
    driver: crate::protocols::LoadDriver,
    lane_id: u64,
}

fn format_http_request(
    method: &str,
    addr: SocketAddr,
    path: &str,
    headers: &[(String, String)],
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut out = format!("{method} {path} HTTP/1.1\r\n");
    out.push_str(&crate::http::host_line(addr, headers));
    if !body.is_empty() {
        out.push_str(&format!("Content-Length: {}\r\n", body.len()));
        out.push_str(crate::http::content_type_line(headers));
    }
    out.push_str("Connection: keep-alive\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    for (k, v) in extra_headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn decode_http_body(acc: &[u8]) -> Option<(String, Vec<u8>)> {
    let he = crate::http::find_head_end(acc)?;
    let head_str = String::from_utf8_lossy(&acc[..he]).into_owned();
    let head_lower = head_str.to_lowercase();
    let raw_body = &acc[he..];
    match framing(&head_lower) {
        Framing::Length(n) => {
            let end = n.min(raw_body.len());
            Some((head_str, raw_body[..end].to_vec()))
        }
        Framing::Chunked => {
            let mut decoded = Vec::new();
            let mut at = 0usize;
            loop {
                let line_len = find_crlf(&raw_body[at..])?;
                let line = &raw_body[at..at + line_len];
                let size_field = line.split(|b| *b == b';').next().unwrap_or(line);
                let size = std::str::from_utf8(size_field)
                    .ok()
                    .map(|t| t.trim_matches([' ', '\t']))
                    .and_then(|t| usize::from_str_radix(t, 16).ok())?;
                at += line_len + 2;
                if size == 0 {
                    break;
                }
                let end = at.checked_add(size)?;
                if raw_body.len() < end + 2 {
                    return None;
                }
                decoded.extend_from_slice(&raw_body[at..end]);
                at = end + 2;
            }
            Some((head_str, decoded))
        }
        Framing::UntilClose => Some((head_str, raw_body.to_vec())),
        Framing::Malformed => None,
    }
}

fn extract_header_value(head: &str, name: &str) -> Option<String> {
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(name) {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

async fn connect_lane(addr: SocketAddr) -> Result<TcpStream, ConnectFault> {
    match tokio::time::timeout(CONNECT_BUDGET, TcpStream::connect(addr)).await {
        Ok(Ok(s)) => {
            let _ = s.set_nodelay(true);
            Ok(s)
        }
        Ok(Err(e)) => Err(connect_fault(Some(&e))),
        Err(_) => Err(connect_fault(None)),
    }
}

async fn mcp_roundtrip(
    stream_slot: &mut Option<TcpStream>,
    addr: SocketAddr,
    wire: &[u8],
    acc: &mut Vec<u8>,
) -> Result<(Exchange, Option<(String, Vec<u8>)>), ConnectFault> {
    let mut fresh = false;
    if stream_slot.is_none() {
        *stream_slot = Some(connect_lane(addr).await?);
        fresh = true;
    }
    let Some(stream) = stream_slot.as_mut() else {
        return Err(ConnectFault::PeerRefused);
    };
    let deadline = Instant::now() + RESPONSE_BUDGET;
    let sent = Instant::now();
    if stream.write_all(wire).await.is_err() {
        *stream_slot = None;
        if !fresh {
            *stream_slot = Some(connect_lane(addr).await?);
            let Some(retry) = stream_slot.as_mut() else {
                return Err(ConnectFault::PeerRefused);
            };
            if retry.write_all(wire).await.is_err() {
                *stream_slot = None;
                return Ok((Exchange::Failed, None));
            }
            let ex = read_response(retry, deadline, acc).await;
            if matches!(
                ex,
                Exchange::LastOnConnection
                    | Exchange::ClosedBeforeAnyBytes
                    | Exchange::Failed
                    | Exchange::BudgetExceeded
            ) {
                *stream_slot = None;
            }
            let decoded = if matches!(ex, Exchange::Reusable | Exchange::LastOnConnection) {
                decode_http_body(acc)
            } else {
                None
            };
            return Ok((ex, decoded));
        }
        return Ok((Exchange::Failed, None));
    }
    let ex = read_response(stream, deadline, acc).await;
    if matches!(ex, Exchange::ClosedBeforeAnyBytes) && is_stale_reuse(fresh, sent.elapsed()) {
        *stream_slot = Some(connect_lane(addr).await?);
        let Some(retry) = stream_slot.as_mut() else {
            return Err(ConnectFault::PeerRefused);
        };
        if retry.write_all(wire).await.is_err() {
            *stream_slot = None;
            return Ok((Exchange::Failed, None));
        }
        let ex2 = read_response(retry, deadline, acc).await;
        if !matches!(ex2, Exchange::Reusable) {
            *stream_slot = None;
        }
        let decoded = if matches!(ex2, Exchange::Reusable | Exchange::LastOnConnection) {
            decode_http_body(acc)
        } else {
            None
        };
        return Ok((ex2, decoded));
    }
    if !matches!(ex, Exchange::Reusable) {
        *stream_slot = None;
    }
    let decoded = if matches!(ex, Exchange::Reusable | Exchange::LastOnConnection) {
        decode_http_body(acc)
    } else {
        None
    };
    Ok((ex, decoded))
}

async fn mcp_worker(
    ctx: McpWorkerCtx,
    ready: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    window: Arc<Window>,
    failures: Arc<FailureCapture>,
) -> WorkerStats {
    use crate::protocols::mcp::{
        initialize_body, initialized_notification_body, tools_call_body, tools_call_stream_body,
        validate_jsonrpc_response, validate_progress_sse,
    };
    use crate::protocols::LoadDriver;

    let mut stats = WorkerStats::default();
    let mut stream: Option<TcpStream> = None;
    let mut acc: Vec<u8> = Vec::with_capacity(4096);
    let mut seq: u64 = ctx.lane_id.saturating_mul(1_000_000) + 1;
    let mut warm_session: Option<String> = None;
    let mut sse_endpoint: Option<String> = None;

    // Setup outside timed window for warm Streamable HTTP and Legacy SSE.
    if ctx.driver == LoadDriver::McpStreamableWarm {
        let init_id = seq;
        seq += 1;
        let init_body = initialize_body(init_id, &ctx.protocol_version);
        let wire = format_http_request(
            "POST",
            ctx.addr,
            &ctx.path,
            &ctx.headers,
            &[
                ("Accept", "application/json, text/event-stream"),
                ("MCP-Protocol-Version", &ctx.protocol_version),
            ],
            init_body.as_bytes(),
        );
        if let Ok((Exchange::Reusable | Exchange::LastOnConnection, Some((head, body)))) =
            mcp_roundtrip(&mut stream, ctx.addr, &wire, &mut acc).await
        {
            if validate_jsonrpc_response(&body, Some(init_id)).is_ok() {
                warm_session = extract_header_value(&head, "mcp-session-id");
                let mut notif_extra = vec![
                    ("Accept", "application/json, text/event-stream"),
                    ("MCP-Protocol-Version", ctx.protocol_version.as_str()),
                ];
                if let Some(sid) = warm_session.as_deref() {
                    notif_extra.push(("Mcp-Session-Id", sid));
                }
                let notif_wire = format_http_request(
                    "POST",
                    ctx.addr,
                    &ctx.path,
                    &ctx.headers,
                    &notif_extra,
                    initialized_notification_body().as_bytes(),
                );
                let _ = mcp_roundtrip(&mut stream, ctx.addr, &notif_wire, &mut acc).await;
            }
        }
        ready.fetch_add(1, Ordering::Release);
    } else if ctx.driver == LoadDriver::McpLegacySse {
        // Open GET /sse to read `event: endpoint` -> `data: /message?sessionId=...`
        if let Ok(mut sse_conn) = connect_lane(ctx.addr).await {
            let get_wire = format_http_request(
                "GET",
                ctx.addr,
                &ctx.path,
                &ctx.headers,
                &[("Accept", "text/event-stream")],
                &[],
            );
            if sse_conn.write_all(&get_wire).await.is_ok() {
                let mut buf = [0u8; 4096];
                if let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(2), sse_conn.read(&mut buf)).await
                {
                    let txt = String::from_utf8_lossy(&buf[..n]);
                    for line in txt.lines() {
                        if let Some(ep) = line.strip_prefix("data:") {
                            let ep = ep.trim();
                            if ep.starts_with('/') {
                                sse_endpoint = Some(ep.to_string());
                                break;
                            }
                        }
                    }
                }
            }
        }
        ready.fetch_add(1, Ordering::Release);
    }

    // Wait for window start when warm/SSE setup ran ahead of sibling lanes.
    if matches!(
        ctx.driver,
        LoadDriver::McpStreamableWarm | LoadDriver::McpLegacySse
    ) {
        while window.start.get().is_none() && !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    while !stop.load(Ordering::Relaxed) {
        let sent = Instant::now();
        let req_id = seq;
        seq += 1;

        match ctx.driver {
            LoadDriver::McpStreamableWarm | LoadDriver::McpStreamSse => {
                let is_stream = ctx.driver == LoadDriver::McpStreamSse;
                let body_str = if is_stream {
                    tools_call_stream_body(req_id, "otb-prog")
                } else {
                    tools_call_body(req_id, "bench_echo", "otb-load")
                };
                let mut extra = vec![
                    ("Accept", "application/json, text/event-stream"),
                    ("MCP-Protocol-Version", ctx.protocol_version.as_str()),
                ];
                if let Some(sid) = warm_session.as_deref() {
                    extra.push(("Mcp-Session-Id", sid));
                }
                let wire = format_http_request(
                    "POST",
                    ctx.addr,
                    &ctx.path,
                    &ctx.headers,
                    &extra,
                    body_str.as_bytes(),
                );
                match mcp_roundtrip(&mut stream, ctx.addr, &wire, &mut acc).await {
                    Ok((Exchange::Reusable | Exchange::LastOnConnection, Some((_, body)))) => {
                        let done = Instant::now();
                        let valid = if is_stream {
                            validate_progress_sse(&body, req_id, 1).map(|_| ())
                        } else {
                            validate_jsonrpc_response(&body, Some(req_id))
                        };
                        match valid {
                            Ok(()) => stats.charge_answer(&window, sent, done),
                            Err(_) => {
                                if window.overlaps(sent, done) {
                                    stats.fail += 1;
                                }
                                failures.record("jsonrpc_error", &body);
                            }
                        }
                    }
                    Ok((Exchange::BudgetExceeded, _)) => {
                        let done = Instant::now();
                        if window.overlaps(sent, done) {
                            stats.fail += 1;
                            stats.budget_exceeded += 1;
                        }
                        failures.record("response_budget_exceeded", &acc);
                    }
                    Ok((_, _)) => {
                        let done = Instant::now();
                        if window.overlaps(sent, done) {
                            stats.fail += 1;
                        }
                        failures.record("http_failed", &acc);
                    }
                    Err(fault) => {
                        let done = Instant::now();
                        if window.overlaps(sent, done) {
                            stats.charge_connect_fault(fault);
                        }
                    }
                }
            }
            LoadDriver::McpStreamableCold => {
                // Full cold session lifecycle per timed iteration:
                // initialize -> notifications/initialized -> tools/call -> DELETE
                let init_id = req_id;
                let call_id = seq;
                seq += 1;
                let init_wire = format_http_request(
                    "POST",
                    ctx.addr,
                    &ctx.path,
                    &ctx.headers,
                    &[
                        ("Accept", "application/json, text/event-stream"),
                        ("MCP-Protocol-Version", &ctx.protocol_version),
                    ],
                    initialize_body(init_id, &ctx.protocol_version).as_bytes(),
                );
                let init_res = mcp_roundtrip(&mut stream, ctx.addr, &init_wire, &mut acc).await;
                let sid = match init_res {
                    Ok((Exchange::Reusable | Exchange::LastOnConnection, Some((head, body))))
                        if validate_jsonrpc_response(&body, Some(init_id)).is_ok() =>
                    {
                        extract_header_value(&head, "mcp-session-id")
                    }
                    Ok(_) => {
                        let done = Instant::now();
                        if window.overlaps(sent, done) {
                            stats.fail += 1;
                        }
                        failures.record("cold_init_failed", &acc);
                        continue;
                    }
                    Err(fault) => {
                        let done = Instant::now();
                        if window.overlaps(sent, done) {
                            stats.charge_connect_fault(fault);
                        }
                        continue;
                    }
                };

                let mut extra = vec![
                    ("Accept", "application/json, text/event-stream"),
                    ("MCP-Protocol-Version", ctx.protocol_version.as_str()),
                ];
                if let Some(s) = sid.as_deref() {
                    extra.push(("Mcp-Session-Id", s));
                }
                let notif_wire = format_http_request(
                    "POST",
                    ctx.addr,
                    &ctx.path,
                    &ctx.headers,
                    &extra,
                    initialized_notification_body().as_bytes(),
                );
                let _ = mcp_roundtrip(&mut stream, ctx.addr, &notif_wire, &mut acc).await;

                let call_wire = format_http_request(
                    "POST",
                    ctx.addr,
                    &ctx.path,
                    &ctx.headers,
                    &extra,
                    tools_call_body(call_id, "bench_echo", "otb-cold").as_bytes(),
                );
                let call_ok = match mcp_roundtrip(&mut stream, ctx.addr, &call_wire, &mut acc).await
                {
                    Ok((Exchange::Reusable | Exchange::LastOnConnection, Some((_, body)))) => {
                        if validate_jsonrpc_response(&body, Some(call_id)).is_ok() {
                            true
                        } else {
                            failures.record("jsonrpc_error", &body);
                            false
                        }
                    }
                    _ => {
                        failures.record("cold_call_failed", &acc);
                        false
                    }
                };
                let del_wire =
                    format_http_request("DELETE", ctx.addr, &ctx.path, &ctx.headers, &extra, &[]);
                let _ = mcp_roundtrip(&mut stream, ctx.addr, &del_wire, &mut acc).await;
                let done = Instant::now();
                if call_ok {
                    stats.charge_answer(&window, sent, done);
                } else if window.overlaps(sent, done) {
                    stats.fail += 1;
                }
            }
            LoadDriver::McpLegacySse => {
                let target_path = sse_endpoint.as_deref().unwrap_or("/message");
                let wire = format_http_request(
                    "POST",
                    ctx.addr,
                    target_path,
                    &ctx.headers,
                    &[],
                    tools_call_body(req_id, "bench_echo", "otb-sse").as_bytes(),
                );
                match mcp_roundtrip(&mut stream, ctx.addr, &wire, &mut acc).await {
                    Ok((Exchange::Reusable | Exchange::LastOnConnection, _)) => {
                        stats.charge_answer(&window, sent, Instant::now());
                    }
                    Ok(_) => {
                        let done = Instant::now();
                        if window.overlaps(sent, done) {
                            stats.fail += 1;
                        }
                        failures.record("sse_post_failed", &acc);
                    }
                    Err(fault) => {
                        let done = Instant::now();
                        if window.overlaps(sent, done) {
                            stats.charge_connect_fault(fault);
                        }
                    }
                }
            }
            LoadDriver::HttpStateless => break,
        }
    }

    // Warm-session DELETE teardown outside the timed window so stateful gateways never accumulate
    // orphaned sessions across sweep rungs.
    if ctx.driver == LoadDriver::McpStreamableWarm {
        if let Some(sid) = warm_session.as_deref() {
            let del_wire = format_http_request(
                "DELETE",
                ctx.addr,
                &ctx.path,
                &ctx.headers,
                &[
                    ("MCP-Protocol-Version", &ctx.protocol_version),
                    ("Mcp-Session-Id", sid),
                ],
                &[],
            );
            let _ = mcp_roundtrip(&mut stream, ctx.addr, &del_wire, &mut acc).await;
        }
    }

    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    // The test peers below are plain blocking servers on their own threads: they stand in for a
    // gateway, and holding them to the generator's own async shape would test the harness twice
    // instead of testing it against something independent.
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn stats(lat: &[u64], ok: u64, fail: u64, elapsed: f64) -> GenStats {
        GenStats {
            ok,
            late_ok: 0,
            fail,
            elapsed_s: elapsed,
            latencies_us: lat.to_vec(),
            spawn_failed: false,
            rig_refused: 0,
            budget_exceeded: 0,
            p50_us: None,
            p99_us: None,
        }
    }

    // THE PERCENTILE CONVENTION IS THE ENGINE'S, NOT THIS FILE'S. A one-index difference is a silent
    // disagreement between two instruments that both look correct, and this engine shipped one
    // (ledger SRCH-04): the load generator resolved a rank with floor while the streaming
    // percentiles used ceil, with comments in both files claiming they agreed.
    //
    // The floor convention this test used to pin is exactly what makes the case below wrong: it put
    // p50 at index 5 of ten (the SIXTH value, above the middle) and p99 at index 9 (the MAXIMUM),
    // and the assertion literally read "the last value". A percentile that is the maximum is not a
    // percentile, which `metric.rs`'s own test asserted in the same crate.
    #[test]
    fn mcp_warm_driver_reuses_session_and_rejects_http_200_jsonrpc_errors() {
        use crate::protocols::LoadDriver;
        use std::sync::atomic::AtomicUsize;

        // Server 1: healthy MCP server verifying initialize, session reuse, and DELETE teardown.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_delete = Arc::new(AtomicUsize::new(0));
        let saw_delete_srv = Arc::clone(&saw_delete);
        let srv = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(false);
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_millis(400)));
                let mut buf = vec![0u8; 8192];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("DELETE ") {
                        saw_delete_srv.fetch_add(1, Ordering::SeqCst);
                        let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        break;
                    }
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                    let method = v["method"].as_str().unwrap_or("");
                    let id = v["id"].as_u64().unwrap_or(1);
                    let resp = if method == "initialize" {
                        let r = format!(
                            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"2025-11-25"}}}}"#
                        );
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: s-42\r\nContent-Length: {}\r\n\r\n{r}", r.len())
                    } else if method == "notifications/initialized" {
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_string()
                    } else {
                        let r = format!(
                            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"content":[{{"type":"text","text":"ok"}}],"isError":false}}}}"#
                        );
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{r}", r.len())
                    };
                    if s.write_all(resp.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });

        let cfg = GenConfig {
            addr,
            path: "/mcp".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 1,
            duration: Duration::from_millis(120),
            ttft_ms: 0,
        };
        let (ok_stats, ok_samples) =
            run_driver_with_evidence(&cfg, LoadDriver::McpStreamableWarm, Some("2025-11-25"));
        let _ = srv.join();
        assert!(ok_stats.ok > 0, "expected successful warm MCP calls");
        assert_eq!(ok_stats.fail, 0, "unexpected failures: {ok_samples:?}");
        assert!(
            saw_delete.load(Ordering::SeqCst) >= 1,
            "warm MCP driver must send DELETE /mcp teardown"
        );

        // Server 2: returns HTTP 200 OK with JSON-RPC error payload on tools/call -> must count as fail!
        let err_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let err_addr = err_listener.local_addr().unwrap();
        let err_srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = err_listener.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_millis(400)));
                let mut buf = vec![0u8; 8192];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("DELETE ") {
                        let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        break;
                    }
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                    let method = v["method"].as_str().unwrap_or("");
                    let id = v["id"].as_u64().unwrap_or(1);
                    let resp = if method == "initialize" {
                        let r = format!(
                            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"2025-11-25"}}}}"#
                        );
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: s-err\r\nContent-Length: {}\r\n\r\n{r}", r.len())
                    } else if method == "notifications/initialized" {
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_string()
                    } else {
                        let r = format!(
                            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32000,"message":"simulated HTTP 200 RPC failure"}}}}"#
                        );
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{r}", r.len())
                    };
                    if s.write_all(resp.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });

        let err_cfg = GenConfig {
            addr: err_addr,
            ..cfg
        };
        let (bad_stats, bad_samples) =
            run_driver_with_evidence(&err_cfg, LoadDriver::McpStreamableWarm, Some("2025-11-25"));
        let _ = err_srv.join();
        assert_eq!(
            bad_stats.ok, 0,
            "HTTP 200 JSON-RPC error must NEVER count as ok"
        );
        assert!(
            bad_stats.fail > 0,
            "HTTP 200 JSON-RPC error must increment fail"
        );
        assert!(
            bad_samples.iter().any(|s| s.kind == "jsonrpc_error"),
            "expected jsonrpc_error failure sample, got {bad_samples:?}"
        );
    }

    #[test]
    fn percentiles_are_nearest_rank_on_the_engines_one_convention() {
        let s = stats(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 100], 10, 0, 1.0);
        assert_eq!(
            s.pct_us(0.50),
            50,
            "ceil(10*0.5)=5 -> index 4 -> the 5th value"
        );
        assert_eq!(s.pct_us(0.0), 10);
        assert_eq!(
            s.pct_us(1.0),
            100,
            "q=1.0 clamps to the last index rather than overflowing"
        );
        // Every rank goes through the one function, so this cannot drift back apart.
        for q in [0.0, 0.5, 0.9, 0.95, 0.99, 1.0] {
            let sorted = s.sorted_latencies();
            assert_eq!(
                s.pct_us(q),
                sorted[crate::stats::nearest_rank_index(sorted.len(), q)]
            );
        }
        // Over a hundred samples - the count the streaming legs take - a p99 must not be the max.
        let big: Vec<u64> = (1..=100).collect();
        let s100 = stats(&big, 100, 0, 1.0);
        assert_eq!(s100.pct_us(0.99), 99);
        assert_eq!(s100.pct_us(0.50), 50);
        assert!(
            s100.pct_us(0.99) < s100.pct_us(1.0),
            "a p99 that equals the maximum is the worst sample wearing a percentile's name"
        );
    }

    #[test]
    fn an_empty_sample_has_no_percentile_rather_than_a_wrong_one() {
        assert_eq!(stats(&[], 0, 0, 1.0).pct_us(0.99), 0);
    }

    #[test]
    fn rps_is_successes_over_measured_elapsed_not_nominal_duration() {
        // Measured elapsed, because a run that took longer than asked must not report the rate it
        // would have had. The Go generator makes the same choice.
        assert_eq!(stats(&[1], 1000, 0, 10.0).rps(), 100.0);
        assert_eq!(
            stats(&[1], 1000, 0, 0.0).rps(),
            0.0,
            "no elapsed time is no rate, not a division"
        );
    }

    #[test]
    fn the_stats_line_is_byte_compatible_with_the_existing_parser() {
        let s = stats(&[1000, 2000, 3000, 4000], 4, 1, 2.0);
        let line = s.stats_line();
        for k in ["rps=", "fail=", "p50=", "p99=", "p50us=", "p99us=", "ok="] {
            assert!(line.contains(k), "missing {k} in {line}");
        }
        // The existing Rust parser must read our own output.
        let parsed = crate::loadgen::parse_ugen_line(&line);
        assert!(
            parsed.is_measured(),
            "our own stats line must parse: {line}"
        );
    }

    // EVERY FIELD COMES BACK AS ITSELF. A line that merely parses can still carry the p50 as the p99,
    // or a window that never ran at its concurrency as an ordinary one.
    #[test]
    fn every_field_of_the_stats_line_reads_back_as_the_value_it_was_written_from() {
        let lat: Vec<u64> = (1..=100).map(|ms| ms * 1_000).collect();
        let s = GenStats {
            spawn_failed: true,
            late_ok: 12,
            ..stats(&lat, 400, 7, 2.0)
        };
        let got = crate::loadgen::parse_ugen_line(&s.stats_line())
            .into_value()
            .expect("a line this generator wrote must parse");
        assert_eq!(got.rps, 200.0);
        assert_eq!((got.ok, got.late_ok, got.fail), (400, 12, 7));
        assert_eq!((got.p50_us, got.p99_us), (50_000, 99_000));
        assert!(got.spawn_failed);
    }

    #[test]
    fn a_failed_request_counts_as_a_failure_and_contributes_no_latency() {
        let s = stats(&[], 0, 5, 1.0);
        assert_eq!(s.fail, 5);
        assert!(
            s.latencies_us.is_empty(),
            "a failure has no latency to report"
        );
        assert_eq!(s.rps(), 0.0, "failures are not throughput");
    }

    #[test]
    fn the_request_carries_the_body_and_every_supplied_header() {
        let cfg = GenConfig {
            addr: "127.0.0.1:1".parse().expect("literal"),
            path: "/v1/chat/completions".into(),
            body: r#"{"a":1}"#.into(),
            headers: vec![("x-one".into(), "1".into()), ("x-two".into(), "2".into())],
            concurrency: 1,
            duration: Duration::from_millis(1),
            ttft_ms: 0,
        };
        let r = build_request(&cfg).expect("a well-formed header list must build");
        assert!(r.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert!(r.contains("x-one: 1\r\n") && r.contains("x-two: 2\r\n"));
        assert!(r.ends_with(r#"{"a":1}"#));
        assert!(
            r.contains("content-length: 7\r\n"),
            "length must match the body exactly"
        );
    }

    // ONE CONTENT-TYPE. The default stands in for a manifest that declares none; written beside a
    // declared one it made every load request carry two while the probe and the streams sent one.
    #[test]
    fn a_declared_content_type_replaces_the_default_as_it_does_on_the_other_lanes() {
        let built = |headers: Vec<(String, String)>| {
            build_request(&GenConfig {
                addr: "127.0.0.1:1".parse().expect("literal"),
                path: "/x".into(),
                body: "{}".into(),
                headers,
                concurrency: 1,
                duration: Duration::from_millis(1),
                ttft_ms: 0,
            })
            .expect("a well-formed header list must build")
        };
        assert!(built(vec![]).contains("\r\ncontent-type: application/json\r\n"));
        let declared = built(vec![(
            "Content-Type".into(),
            "application/json; charset=utf-8".into(),
        )]);
        assert_eq!(
            declared
                .to_ascii_lowercase()
                .matches("\r\ncontent-type:")
                .count(),
            1,
            "{declared}"
        );
        assert!(declared.contains("charset=utf-8"));
    }

    // End to end against a real socket: the generator must actually move requests and record them.
    #[test]
    fn drives_a_real_socket_and_records_what_it_measured() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = Arc::clone(&stop);
        std::thread::spawn(move || {
            for c in l.incoming() {
                if s2.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(mut c) = c else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        if c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });

        let cfg = GenConfig {
            addr,
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 2,
            duration: Duration::from_millis(250),
            ttft_ms: 0,
        };
        let g = run(&cfg);
        stop.store(true, Ordering::Relaxed);
        assert!(g.ok > 0, "the generator must actually complete requests");
        assert_eq!(
            g.latencies_us.len() as u64,
            g.answered(),
            "every success contributes exactly one latency"
        );
        assert!(g.elapsed_s > 0.0);
        assert!(g.rps() > 0.0, "a run that completed requests has a rate");
    }

    // A chunked response is what a real gateway sends whenever it does not buffer to compute a
    // length. A reader that stops at the header terminator instead of draining the body would leave
    // the body on the socket, so the NEXT request on the reused connection would read those bytes as
    // its status line and count a success as a failure.
    #[test]
    fn a_chunked_response_is_drained_so_the_next_request_is_not_corrupted() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming().take(8) {
                let Ok(mut c) = c else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    // Answer every request on this connection with a CHUNKED body, so a reader that
                    // does not drain will desync on the second one.
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        let r = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n\
                                 4\r\nabcd\r\n4\r\nefgh\r\n0\r\n\r\n";
                        if c.write_all(r.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let cfg = GenConfig {
            addr,
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 1,
            duration: Duration::from_millis(250),
            ttft_ms: 0,
        };
        let g = run(&cfg);
        assert!(
            g.ok > 1,
            "chunked responses must complete, got ok={} fail={}",
            g.ok,
            g.fail
        );
        // The real tell: with an undrained body the connection desyncs and every request after the
        // first is misread as a non-2xx, so failures would dominate.
        assert_eq!(
            g.fail, 0,
            "a drained connection must not manufacture failures, got {}",
            g.fail
        );
    }

    // A PEER THAT CLOSES IS NOT A PEER THAT FAILED.
    //
    // HTTP/1.0 defaults to closing after each response and must opt IN to keep-alive. The generator
    // reuses connections, so a failure on a reused connection must be attributed to OUR reuse of a
    // connection the peer told us it was closing, never to the target: counting it as a request
    // failure would read throughput as roughly half and fail the clean-window gate
    // (`Sample.passed` requires fail == 0) for a peer that answered every request correctly.
    #[test]
    fn a_peer_that_answers_and_closes_is_all_successes_and_no_failures() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { continue };
                std::thread::spawn(move || {
                    // Read one request, answer it in HTTP/1.0 with no keep-alive, then close. Legal,
                    // and exactly what a plain HTTP/1.0 server does.
                    let mut b = [0u8; 4096];
                    if conn.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    let _ = conn.write_all(
                        b"HTTP/1.0 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\n\r\n{\"ok\":true}",
                    );
                });
            }
        });

        let stats = run(&GenConfig {
            addr,
            path: "/v1/chat/completions".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 4,
            duration: Duration::from_millis(400),
            ttft_ms: 0,
        });

        assert!(
            stats.ok > 0,
            "the peer answers every request, so there must be successes"
        );
        assert_eq!(
            stats.fail, 0,
            "a peer closing a connection it said it would close is not a failed request: ok={} fail={}",
            stats.ok, stats.fail
        );
    }

    // The other half of the same rule: a peer that closes WITHOUT answering is a real failure, and
    // must still be counted. Otherwise the fix above would silently swallow a gateway that accepts
    // connections and refuses to serve, which is a live failure mode (a container that binds its
    // port and then dies at config load looks exactly like this).
    #[test]
    fn a_peer_that_accepts_and_closes_without_answering_is_a_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                drop(conn); // accept, then close immediately, saying nothing
            }
        });

        let stats = run(&GenConfig {
            addr,
            path: "/v1/chat/completions".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 2,
            duration: Duration::from_millis(300),
            ttft_ms: 0,
        });

        assert_eq!(stats.ok, 0, "nothing was ever answered");
        assert!(
            stats.fail > 0,
            "a peer that never answers must be recorded as failing"
        );
    }

    // A chunked body delivered across MANY small reads. The terminator search must look only at
    // newly-arrived bytes, so a terminator split across a read boundary is still found: rescanning
    // the whole body from the start on every read is O(N^2), and every microsecond of it lands
    // inside the timed window and is charged to the gateway.
    #[test]
    fn a_chunked_body_split_across_many_reads_still_terminates() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for conn in listener.incoming().take(4) {
                let Ok(mut conn) = conn else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while conn.read(&mut b).unwrap_or(0) > 0 {
                        if conn
                            .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
                            .is_err()
                        {
                            return;
                        }
                        // Many small chunks, then the terminator written one byte at a time so it
                        // straddles read boundaries.
                        for _ in 0..64 {
                            if conn.write_all(b"4\r\nabcd\r\n").is_err() {
                                return;
                            }
                        }
                        for byte in b"0\r\n\r\n" {
                            if conn.write_all(&[*byte]).is_err() {
                                return;
                            }
                            std::thread::sleep(Duration::from_micros(200));
                        }
                    }
                });
            }
        });
        let cfg = GenConfig {
            addr,
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 1,
            duration: Duration::from_millis(400),
            ttft_ms: 0,
        };
        let stats = run(&cfg);
        assert!(
            stats.ok > 0,
            "a fragmented chunked body must complete, ok={} fail={}",
            stats.ok,
            stats.fail
        );
        assert_eq!(
            stats.fail, 0,
            "a terminator split across reads must not read as a failure"
        );
    }

    // A body with no length header and no chunking runs to connection close. That is a legitimate
    // framing, NOT a zero-length body, and it must not be confused with one.
    #[test]
    fn a_response_with_no_framing_header_is_not_treated_as_an_empty_body() {
        assert!(matches!(
            framing("http/1.1 200 ok\r\n"),
            Framing::UntilClose
        ));
        assert!(matches!(
            framing("http/1.1 200 ok\r\ncontent-length: 12\r\n"),
            Framing::Length(12)
        ));
        assert!(matches!(
            framing("http/1.1 200 ok\r\ntransfer-encoding: chunked\r\n"),
            Framing::Chunked
        ));
    }

    // THE PROBE'S OWN RULE FOR A CONTENT-LENGTH. Read as absent, an identical list (RFC 9110 section
    // 8.6) or a garbled value turned a served cell into one whose every load request waited for a
    // close that never came.
    #[test]
    fn a_content_length_is_read_by_the_same_rule_as_the_probe_lane() {
        let of = |lines: &str| framing(&format!("http/1.1 200 ok\r\n{lines}\r\n"));
        assert!(matches!(of("content-length: 5, 5"), Framing::Length(5)));
        assert!(matches!(
            of("content-length: 5\r\ncontent-length: 5"),
            Framing::Length(5)
        ));
        for bad in [
            "content-length: abc",
            "content-length: -1",
            "content-length:",
            "content-length: 5, 6",
            "content-length: 5\r\ncontent-length: 6",
        ] {
            assert!(matches!(of(bad), Framing::Malformed), "{bad:?}");
        }
        // And over a socket the peer keeps open: neither may wait for a close.
        assert_eq!(
            read_reply(b"HTTP/1.1 200 OK\r\ncontent-length: 2, 2\r\n\r\nok", true),
            Exchange::Reusable
        );
        assert_eq!(
            read_reply(b"HTTP/1.1 200 OK\r\ncontent-length: abc\r\n\r\nok", true),
            Exchange::Failed
        );
        // A bare-LF head ends where the probe lane says it ends.
        assert_eq!(
            read_reply(b"HTTP/1.1 200 OK\ncontent-length: 2\n\nok", true),
            Exchange::Reusable
        );
    }

    /// What the reader makes of `reply`, from a peer that then holds the connection open (`hold`) or
    /// closes it.
    fn read_reply(reply: &[u8], hold: bool) -> Exchange {
        let reply = reply.to_vec();
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            if let Ok((mut c, _)) = l.accept() {
                let _ = c.write_all(&reply);
                if hold {
                    // Returns once the client has gone.
                    let _ = c.read(&mut [0u8; 64]);
                }
            }
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime to drive one read");
        rt.block_on(async move {
            let mut s = TcpStream::connect(addr).await.expect("connect");
            let deadline = Instant::now() + Duration::from_secs(5);
            read_response(&mut s, deadline, &mut Vec::new()).await
        })
    }

    // AN INTERIM RESPONSE IS NOT THE ANSWER (RFC 9110 section 15.2). A gateway relaying a 103 ahead
    // of its 200 answered every request, and every one was charged as a failure.
    #[test]
    fn interim_responses_are_read_past_to_the_final_one() {
        let ok = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
        let hints = "HTTP/1.1 103 Early Hints\r\nlink: </s.css>\r\n\r\n";
        let read = |reply: String, hold: bool| read_reply(reply.as_bytes(), hold);
        assert_eq!(
            read(format!("HTTP/1.1 100 Continue\r\n\r\n{hints}{ok}"), true),
            Exchange::Reusable
        );
        // 101 is final, an endless run of interim heads is not a response, and a close after one is
        // not a stale connection: the peer had begun to answer.
        assert_eq!(
            read(
                format!("HTTP/1.1 101 Switching Protocols\r\n\r\n{ok}"),
                true
            ),
            Exchange::Failed
        );
        let too_many = hints.repeat(crate::http::MAX_INTERIM_HEADS + 1);
        assert_eq!(read(format!("{too_many}{ok}"), true), Exchange::Failed);
        assert_eq!(read(hints.to_string(), false), Exchange::Failed);
    }

    // A non-2xx is a FAILURE, not a fast success. Counting an error page as throughput is how a
    // broken gateway posts its best number.
    #[test]
    fn a_non_2xx_response_is_a_failure_not_throughput() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming().take(64) {
                let Ok(mut c) = c else { continue };
                let mut b = [0u8; 4096];
                let _ = c.read(&mut b);
                let _ =
                    c.write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n");
            }
        });
        let cfg = GenConfig {
            addr,
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 1,
            duration: Duration::from_millis(150),
            ttft_ms: 0,
        };
        let g = run(&cfg);
        assert_eq!(g.ok, 0, "a 503 is never a success");
        assert!(g.fail > 0, "and it must be counted as a failure");
    }

    // THE POINT OF THE REWRITE, pinned as a test: a concurrency that a thread-per-connection
    // generator could not honour on a small box must now cost tasks, not OS threads. 2048 native
    // threads on a CI runner is where the old design started losing to its own scheduler; 2048
    // tasks is unremarkable. The assertion is deliberately about COMPLETION, not about a rate: this
    // proves the instrument can hold the connections it claims, which is exactly what the failed
    // field run disproved for threads.
    #[test]
    fn a_high_concurrency_window_is_held_by_tasks_rather_than_os_threads() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        if c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });

        let started = Instant::now();
        let g = run(&GenConfig {
            addr,
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 2048,
            duration: Duration::from_millis(500),
            ttft_ms: 0,
        });
        let wall = started.elapsed();

        assert!(
            g.ok > 0,
            "2048 concurrent holders must still complete requests, ok={} fail={}",
            g.ok,
            g.fail
        );
        // The old failure mode was wall clock exploding far past the requested window because
        // spawning and joining the holders dwarfed the window itself. A generous bound: this is a
        // regression guard against collapse, not a performance assertion.
        assert!(
            wall < Duration::from_secs(20),
            "a 500ms window at c=2048 took {wall:?}; the holders are not cheap"
        );
    }

    // THE CONCURRENCY A WINDOW REPORTS IS THE NUMBER OF CONNECTIONS IT OPENED. The peer keeps every
    // connection alive, so each lane opens exactly one.
    #[test]
    fn a_window_opens_one_connection_for_every_unit_of_concurrency() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        let opened = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&opened);
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                counter.fetch_add(1, Ordering::Relaxed);
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        if c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let g = run(&GenConfig {
            addr,
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 256,
            duration: Duration::from_millis(1_500),
            ttft_ms: 0,
        });
        assert!(g.ok > 0, "the lanes must have carried requests");
        // A connect completes before the accept loop has seen it, so let the loop drain.
        let deadline = Instant::now() + Duration::from_secs(5);
        while opened.load(Ordering::Relaxed) < 256 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(opened.load(Ordering::Relaxed), 256);
    }

    // A RIG LIMIT MUST NEVER BE INDISTINGUISHABLE FROM A GATEWAY FAILURE.
    //
    // Both of these used to land in `fail` beside a genuine refusal, where nothing downstream could
    // separate them - which is how the search came to publish this host's ephemeral port range as a
    // gateway's ceiling. They are counted apart now, and the stats line carries them across the
    // subprocess boundary because that line is everything the parent learns from the child.
    #[test]
    fn the_stats_line_carries_our_own_limits_apart_from_the_gateways_failures() {
        let g = GenStats {
            ok: 100,
            late_ok: 0,
            fail: 7,
            elapsed_s: 1.0,
            spawn_failed: false,
            rig_refused: 3,
            budget_exceeded: 2,
            latencies_us: vec![1000, 2000, 3000],
            p50_us: None,
            p99_us: None,
        };
        let line = g.stats_line();
        assert!(
            line.contains("rigrefused=3"),
            "our port/descriptor exhaustion must cross the wire: {line}"
        );
        assert!(
            line.contains("budgetexceeded=2"),
            "our response budget must cross the wire: {line}"
        );
        assert!(
            line.contains("fail=7"),
            "and the gateway's own failure count is unchanged: {line}"
        );

        // The parent reads them back.
        let parsed = crate::loadgen::parse_ugen_line(&line)
            .into_value()
            .expect("a line this generator wrote must parse");
        assert_eq!(parsed.rig_refused, 3);
        assert_eq!(parsed.budget_exceeded, 2);
        assert_eq!(parsed.fail, 7);

        // A line from an older generator has neither field and must still parse: absent means "not
        // reported", which is not the same as "did not happen", and refusing an otherwise complete
        // line would turn a cosmetic version skew into a lost measurement.
        let old = "rps=1000 fail=1 p50=1.00 p99=2.00 p50us=1000 p99us=2000 ok=999";
        let legacy = crate::loadgen::parse_ugen_line(old)
            .into_value()
            .expect("an older line must still parse");
        assert_eq!(legacy.rig_refused, 0);
        assert_eq!(legacy.budget_exceeded, 0);
        assert_eq!(legacy.ok, 999);
    }

    // A GATEWAY THAT ACCEPTS AND THEN HANGS MUST BE VISIBLE.
    //
    // A read timeout used to be reported as `ClosedBeforeAnyBytes`, which the worker retries in
    // silence on a reused connection - no ok, no fail, no budget count, so a hung gateway showed up
    // only as mysteriously low rps - and counted as a bare `fail` on a fresh one, where our own
    // thirty-second bound firing read exactly like the gateway refusing. The deadline passing is our
    // bound, on every connection, and it says so.
    #[test]
    fn a_read_timeout_on_a_live_connection_is_our_budget_firing_not_a_stale_connection() {
        let hangs = TcpListener::bind("127.0.0.1:0").expect("bind");
        let hang_addr = hangs.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in hangs.incoming() {
                let Ok(c) = c else { continue };
                // Accept, then say nothing and hold the connection open.
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(5));
                    drop(c);
                });
            }
        });

        let closes = TcpListener::bind("127.0.0.1:0").expect("bind");
        let close_addr = closes.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in closes.incoming() {
                drop(c); // accept and close at once: a peer going away, not a peer hanging
            }
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime to drive one exchange");
        rt.block_on(async move {
            let mut acc: Vec<u8> = Vec::new();
            let mut hung = TcpStream::connect(hang_addr).await.expect("connect");
            let out = read_response(
                &mut hung,
                Instant::now() + Duration::from_millis(150),
                &mut acc,
            )
            .await;
            assert_eq!(
                out,
                Exchange::BudgetExceeded,
                "a peer holding a live connection past the deadline is our bound firing, got {out:?}"
            );

            // The other half of the rule, unchanged: a peer that GOES AWAY with nothing sent is
            // still the stale-connection case the worker retries on a reused connection, so this fix
            // must not turn every idle keep-alive close into a failure.
            let mut gone = TcpStream::connect(close_addr).await.expect("connect");
            let out = read_response(
                &mut gone,
                Instant::now() + Duration::from_secs(30),
                &mut acc,
            )
            .await;
            assert_eq!(
                out,
                Exchange::ClosedBeforeAnyBytes,
                "a peer that closed without answering is not our budget, got {out:?}"
            );
        });
    }

    // OUR CONNECT BOUND IS NOT THE GATEWAY REFUSING, AND IT IS NOT THE RIG RUNNING OUT EITHER.
    //
    // The five-second connect timeout used to land in `fail` with no attribution at all, beside
    // EADDRNOTAVAIL/EMFILE which do get `rig_refused`. It is filed as our bound firing:
    // `rig_refused` is the claim "this host had no port or descriptor left", and run.rs turns a
    // window containing any of those into an UNMEASURED one - so filing a hung gateway there would
    // erase the failure it caused.
    #[test]
    fn a_connect_timeout_is_charged_to_our_own_bound_never_to_rig_exhaustion() {
        assert_eq!(connect_fault(None), ConnectFault::OurConnectBound);
        assert_eq!(
            connect_fault(Some(&std::io::Error::from_raw_os_error(24))),
            ConnectFault::RigExhausted,
            "EMFILE is this host out of descriptors"
        );
        assert_eq!(
            connect_fault(Some(&std::io::Error::from(
                std::io::ErrorKind::AddrNotAvailable
            ))),
            ConnectFault::RigExhausted,
            "EADDRNOTAVAIL is this host out of ephemeral ports"
        );
        assert_eq!(
            connect_fault(Some(&std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused
            ))),
            ConnectFault::PeerRefused
        );

        let charged = |f: ConnectFault| {
            let mut w = WorkerStats::default();
            w.charge_connect_fault(f);
            (w.fail, w.rig_refused, w.budget_exceeded)
        };
        assert_eq!(
            charged(ConnectFault::OurConnectBound),
            (1, 0, 1),
            "a connect timeout is a failure the caller felt AND our bound, never rig exhaustion"
        );
        assert_eq!(charged(ConnectFault::RigExhausted), (1, 1, 0));
        assert_eq!(
            charged(ConnectFault::PeerRefused),
            (1, 0, 0),
            "a refusal is the gateway's alone"
        );
    }

    // THE RATE'S NUMERATOR AND DENOMINATOR MUST DESCRIBE THE SAME WINDOW.
    //
    // Every lane's in-flight response used to complete during the post-stop drain and count into
    // `ok` while `elapsed_s` stayed frozen at the sleep - one free success per lane, largest exactly
    // where the peak search is climbing (high concurrency, slow responses). Here nothing can
    // possibly answer inside the window, so an honest window reports no rate rather than one built
    // entirely out of the drain, and says separately what the drain answered.
    #[test]
    fn responses_that_land_after_the_window_closes_are_not_counted_into_its_rate() {
        let served = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = Arc::clone(&served);
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let counter = Arc::clone(&counter);
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    counter.fetch_add(1, Ordering::Relaxed);
                    // Answer well after the load window has closed: a real response, delivered
                    // during the drain.
                    std::thread::sleep(Duration::from_millis(700));
                    let _ = c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
                });
            }
        });

        let g = run(&GenConfig {
            addr,
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 4,
            duration: Duration::from_millis(200),
            ttft_ms: 0,
        });

        assert!(
            served.load(Ordering::Relaxed) > 0,
            "the window must actually have driven requests, or this proves nothing"
        );
        assert_eq!(
            g.ok, 0,
            "no response arrived inside the window, so none of them is throughput it sustained"
        );
        assert!(g.late_ok > 0, "every lane was answered in the drain");
        assert_eq!(
            g.latencies_us.len() as u64,
            g.late_ok,
            "an answer that came late still says how long it took"
        );
        assert_eq!(g.rps(), 0.0);
    }

    /// Drives ONE lane sending `req` to `addr` over a window `open_for` long, with a response budget
    /// short enough to expire inside a test.
    fn one_lane(
        addr: SocketAddr,
        req: String,
        open_for: Duration,
        response_budget: Duration,
    ) -> WorkerStats {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime to drive one lane");
        rt.block_on(async move {
            let stop = Arc::new(AtomicBool::new(false));
            let window = Arc::new(Window::default());
            let _ = window.start.set(Instant::now());
            let lane = tokio::spawn(worker(
                addr,
                Arc::new(req),
                Arc::clone(&stop),
                Arc::clone(&window),
                Arc::new(FailureCapture::default()),
                response_budget,
            ));
            tokio::time::sleep(open_for).await;
            let _ = window.end.set(Instant::now());
            stop.store(true, Ordering::Relaxed);
            tokio::time::timeout(Duration::from_secs(20), lane)
                .await
                .expect("a lane must end once its budget has run out")
                .expect("the lane must not panic")
        })
    }

    const TINY_REQUEST: &str = "POST /x HTTP/1.1\r\nHost: x\r\ncontent-length: 2\r\n\r\n{}";

    // A REQUEST THE GATEWAY NEVER ANSWERS FAILS THE WINDOW IT WAS SENT IN. The response budget is
    // longer than the window in every field run, so it always expires in the drain; judged by that
    // instant a hung lane was neither ok nor fail and the rung read as clean.
    #[test]
    fn a_request_still_unanswered_when_the_window_closes_is_charged_to_it() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                // Read whatever is sent, answer nothing, until the client gives up.
                std::thread::spawn(move || while c.read(&mut [0u8; 4096]).unwrap_or(0) > 0 {});
            }
        });
        let w = one_lane(
            addr,
            TINY_REQUEST.into(),
            Duration::from_millis(100),
            Duration::from_secs(1),
        );
        assert_eq!((w.ok, w.fail, w.budget_exceeded), (0, 1, 1));
        assert!(
            w.lat.is_empty(),
            "nothing completed, so nothing has a latency"
        );
    }

    // A PEER THAT STOPS READING IS UNDER THE SAME BUDGET. The write had no bound, so once the socket
    // buffers filled the lane never ended and the window never reported.
    #[test]
    fn a_request_the_peer_will_not_read_is_cut_short_by_the_same_budget() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        // Accepts and holds every connection, reading none of them.
        std::thread::spawn(move || l.incoming().collect::<Vec<_>>());
        let body = "x".repeat(32 << 20);
        let w = one_lane(
            addr,
            format!(
                "POST /x HTTP/1.1\r\nHost: x\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            ),
            Duration::from_millis(100),
            Duration::from_secs(1),
        );
        assert_eq!((w.ok, w.fail, w.budget_exceeded), (0, 1, 1));
    }

    // STALE REUSE IS A CLOSE THAT WAS ALREADY COMING. A gateway that accepts a request on a kept-alive
    // connection, holds it and then drops it has failed the caller; retrying it unseen published a
    // clean rung and a tail without the wait.
    #[test]
    fn a_request_held_and_then_dropped_on_a_reused_connection_is_a_failure() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    let _ = c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
                    // The second request on this connection is accepted, held and dropped.
                    let _ = c.read(&mut b);
                    std::thread::sleep(3 * STALE_REUSE_BOUND);
                });
            }
        });
        let w = one_lane(
            addr,
            TINY_REQUEST.into(),
            Duration::from_millis(800),
            Duration::from_secs(10),
        );
        assert!(w.ok > 0, "the first request on each connection is answered");
        assert!(w.fail > 0, "the dropped one must be counted");
        assert_eq!(
            w.budget_exceeded, 0,
            "the peer dropped it; no bound of ours fired"
        );

        assert!(is_stale_reuse(false, Duration::from_millis(1)));
        assert!(!is_stale_reuse(false, STALE_REUSE_BOUND));
        assert!(
            !is_stale_reuse(true, Duration::from_millis(1)),
            "a connection opened for this request cannot be stale"
        );
    }

    // AND SO DOES ONE IT ENDS BADLY AFTER THE WINDOW HAS CLOSED. A gateway that answers 504 at 15 s
    // behind a 6 s window failed every lane it wedged, and none of them was counted. A success that
    // late is still nobody's throughput, and not a failure either, but the caller waited for it.
    #[test]
    fn a_request_the_gateway_fails_after_the_window_closes_is_charged_to_it() {
        // Answers each connection's request long after the window closed, then hangs up.
        let late = |reply: &'static [u8]| {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = l.local_addr().expect("addr");
            std::thread::spawn(move || {
                for c in l.incoming() {
                    let Ok(mut c) = c else { continue };
                    std::thread::spawn(move || {
                        if c.read(&mut [0u8; 4096]).unwrap_or(0) > 0 {
                            std::thread::sleep(Duration::from_millis(700));
                            let _ = c.write_all(reply);
                        }
                    });
                }
            });
            let open_for = Duration::from_millis(100);
            let w = one_lane(addr, TINY_REQUEST.into(), open_for, Duration::from_secs(10));
            (w.ok, w.late_ok, w.fail, w.budget_exceeded, w.lat)
        };
        let failures: [(&'static [u8], &str); 3] = [
            (
                b"HTTP/1.1 504 Gateway Timeout\r\ncontent-length: 0\r\n\r\n",
                "a 504",
            ),
            (b"", "a close without an answer"),
            (
                b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nok",
                "a truncated body",
            ),
        ];
        for (reply, what) in failures {
            assert_eq!(late(reply), (0, 0, 1, 0, Vec::new()), "{what}");
        }
        let (ok, late_ok, fail, budget_exceeded, lat) =
            late(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
        assert_eq!((ok, late_ok, fail, budget_exceeded), (0, 1, 0, 0));
        assert_eq!(lat.len(), 1);
        assert!(
            lat[0] >= 600_000,
            "the wait the caller had, not the part of it inside the window: {}us",
            lat[0]
        );
    }

    // THE SLOWEST ANSWERS ARE THE ONES IN FLIGHT AT THE CLOSE. One lane answered at once and then held:
    // the rate is the quick one's alone, and the tail has to show the hold.
    #[test]
    fn a_slow_answer_in_flight_at_the_close_is_in_the_tail_and_not_in_the_rate() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    let mut hold = Duration::ZERO;
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        std::thread::sleep(hold);
                        hold = Duration::from_millis(3_000);
                        let _ = c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
                    }
                });
            }
        });
        let w = one_lane(
            addr,
            TINY_REQUEST.into(),
            Duration::from_millis(1_200),
            Duration::from_secs(10),
        );
        assert_eq!((w.ok, w.late_ok, w.fail), (1, 1, 0));
        let slowest = w.lat.iter().max().copied().unwrap_or(0);
        assert_eq!(w.lat.len(), 2);
        assert!(slowest >= 2_900_000, "{slowest}us");
    }

    #[test]
    fn the_rate_counts_where_a_success_finished_and_the_rest_wherever_they_overlapped() {
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let w = Window::default();
        assert!(!w.overlaps(at(0), at(5)) && !w.contains(at(5)), "not open");
        let _ = w.start.set(at(10));
        assert!(
            w.overlaps(at(5), at(15)) && w.contains(at(15)),
            "still open"
        );
        let _ = w.end.set(at(20));
        for (from, to) in [(15, 50), (5, 12), (5, 50), (12, 18)] {
            assert!(w.overlaps(at(from), at(to)), "{from}..{to} overlaps");
        }
        for (from, to) in [(1, 9), (21, 50)] {
            assert!(!w.overlaps(at(from), at(to)), "{from}..{to} is outside");
        }
        assert!(w.contains(at(15)));
        assert!(!w.contains(at(5)) && !w.contains(at(50)));

        let answered = |from: u64, to: u64| {
            let mut s = WorkerStats::default();
            s.charge_answer(&w, at(from), at(to));
            (s.ok, s.late_ok, s.lat)
        };
        assert_eq!(answered(12, 18), (1, 0, vec![6_000]), "inside");
        assert_eq!(answered(5, 12), (1, 0, vec![7_000]), "sent in the ramp");
        assert_eq!(answered(12, 50), (0, 1, vec![38_000]), "answered late");
        assert_eq!(answered(1, 9), (0, 0, Vec::new()), "all in the ramp");
        assert_eq!(answered(21, 50), (0, 0, Vec::new()), "sent after the end");
    }

    // A HEADER VALUE IS NOT ALLOWED TO CHOOSE WHAT BYTES GO ON THE WIRE.
    //
    // Header values arrive from the manifest across a process boundary, and they are interpolated
    // straight into the request head: a CRLF in one appends a header the manifest never wrote, and a
    // double CRLF ends the head and makes the rest a second request on the connection.
    #[test]
    fn a_header_carrying_crlf_is_refused_rather_than_smuggled_onto_the_wire() {
        let with = |headers: Vec<(String, String)>, path: &str| GenConfig {
            addr: "127.0.0.1:1".parse().expect("literal"),
            path: path.into(),
            body: r#"{"a":1}"#.into(),
            headers,
            concurrency: 1,
            duration: Duration::from_millis(1),
            ttft_ms: 0,
        };

        for (name, value) in [
            ("authorization", "Bearer t\r\nx-injected: yes"),
            ("authorization", "Bearer t\r\n\r\nPOST /other HTTP/1.1"),
            ("authorization", "Bearer t\nx-injected: yes"),
            ("x-route\r\nx-injected", "yes"),
            ("x-route: x", "yes"),
        ] {
            let cfg = with(vec![(name.into(), value.into())], "/v1/chat/completions");
            let err = build_request(&cfg)
                .expect_err("a header that would inject must not build a request");
            assert!(
                err.contains("inject"),
                "the refusal must name the defect: {err}"
            );
        }

        // The request line is the same wire format and the same manifest source.
        assert!(build_request(&with(vec![], "/v1/chat HTTP/1.1\r\nx: y")).is_err());

        // And an ordinary header list still builds, so the rule is about line breaks rather than
        // about anything a real credential contains.
        let ok = build_request(&with(
            vec![("authorization".into(), "Bearer sk-abc.DEF_123-+/=".into())],
            "/v1/chat/completions",
        ))
        .expect("a real credential must still send");
        assert!(ok.contains("authorization: Bearer sk-abc.DEF_123-+/=\r\n"));

        // ONE Host header: a declared virtual host replaces the socket address, never follows it.
        let routed = build_request(&with(
            vec![("Host".into(), "cohere.bench".into())],
            "/v1/chat/completions",
        ))
        .expect("a routing host must send");
        assert_eq!(routed.to_ascii_lowercase().matches("\r\nhost:").count(), 1);
        assert!(routed.contains("Host: cohere.bench\r\n"));
        assert_eq!(ok.to_ascii_lowercase().matches("\r\nhost:").count(), 1);
    }

    // And the window built from such a manifest NEVER RUNS: a sanitised header would send a
    // credential or a routing key the manifest did not write and publish the result under the
    // pairing it asked for, while a window of failures would charge the gateway for our refusal.
    // `spawn_failed` is the existing "the rig never posed the question" answer.
    #[test]
    fn a_window_whose_request_would_inject_never_runs_and_charges_the_gateway_nothing() {
        let g = run(&GenConfig {
            addr: "127.0.0.1:1".parse().expect("literal"),
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![("x-route".into(), "a\r\nx-injected: b".into())],
            concurrency: 2,
            duration: Duration::from_millis(50),
            ttft_ms: 0,
        });
        assert!(g.spawn_failed, "the rig could not pose the question");
        assert_eq!((g.ok, g.fail), (0, 0), "and nothing is charged to anyone");
    }

    // ---- failure evidence is bounded diagnostics -------------------------------------------------

    // THE BOUND HOLDS UNDER CONTENTION. Ten thousand lanes failing at once must still leave exactly
    // FAILURE_SAMPLE_LIMIT samples of at most FAILURE_RESPONSE_BYTES each - the cost a failing
    // window pays is one atomic per failure, never an allocation per failure.
    #[test]
    fn the_failure_capture_bound_holds_under_ten_thousand_concurrent_failures() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .build()
            .expect("runtime");
        let capture = Arc::new(FailureCapture::default());
        rt.block_on(async {
            let tasks: Vec<_> = (0..10_000)
                .map(|i| {
                    let capture = Arc::clone(&capture);
                    tokio::spawn(async move {
                        capture.record_parts(
                            "http_failure",
                            b"HTTP/1.1 503 x\r\n\r\n",
                            &[b'x'; 4096],
                        );
                        i
                    })
                })
                .collect();
            for t in tasks {
                t.await.expect("task");
            }
        });
        let samples = capture.samples();
        assert_eq!(samples.len(), FAILURE_SAMPLE_LIMIT);
        assert!(samples.iter().all(|s| s.prefix_truncated
            && s.response_hex.len() == 2 * FAILURE_RESPONSE_BYTES
            && s.response_excerpt.starts_with("HTTP/1.1 503")));
        assert!(
            failure_samples_field(&samples).len() <= FAILURE_SAMPLES_HEX_CAP + 32,
            "the producer caps the stats-line field"
        );
    }

    // Real failing exchanges leave their first bytes behind, and the counts are unchanged by it.
    #[test]
    fn failed_http_requests_retain_response_evidence() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        if c.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 2\r\n\r\n{}",
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let (g, samples) = run_with_evidence(&GenConfig {
            addr,
            path: "/x".into(),
            body: "{}".into(),
            headers: vec![],
            concurrency: 2,
            duration: Duration::from_millis(100),
            ttft_ms: 0,
        });
        assert_eq!(g.ok, 0);
        assert!(g.fail > 0);
        assert!(!samples.is_empty() && samples.len() <= FAILURE_SAMPLE_LIMIT);
        assert!(samples
            .iter()
            .all(|s| s.response_excerpt.starts_with("HTTP/1.1 503")));
    }

    // ---- chunked framing is parsed by size, never searched for ----------------------------------

    // A CHUNK WHOSE DATA CONTAINS THE TERMINATOR'S BYTES. A raw search for `0\r\n\r\n` ended this
    // body at the first chunk, leaving the real last chunk on a connection about to be reused.
    #[test]
    fn a_terminator_shaped_sequence_inside_chunk_data_does_not_end_the_body() {
        // One 7-byte chunk whose data is "ab0\r\n\r\n", then the real last chunk.
        let body = b"7\r\nab0\r\n\r\n\r\n";
        assert_eq!(scan_chunks(body, 0), ChunkScan::NeedMore(12));
        let full = b"7\r\nab0\r\n\r\n\r\n0\r\n\r\n";
        assert_eq!(scan_chunks(full, 0), ChunkScan::Complete);
    }

    // TRAILERS AND EXTENSIONS ARE LEGAL HTTP/1.1. A byte search never recognised a last chunk that
    // carried either, so a correct gateway waited out the whole response budget on every request.
    #[test]
    fn a_last_chunk_with_trailers_or_an_extension_completes() {
        assert_eq!(
            scan_chunks(b"4\r\nabcd\r\n0\r\nx-trailer: y\r\n\r\n", 0),
            ChunkScan::Complete
        );
        assert_eq!(
            scan_chunks(b"4;name=v\r\nabcd\r\n0;ext\r\n\r\n", 0),
            ChunkScan::Complete
        );
        assert_eq!(
            scan_chunks(b"A\r\n0123456789\r\n0\r\n\r\n", 0),
            ChunkScan::Complete
        );
        // The trailer section is not finished until its empty line arrives.
        assert_eq!(
            scan_chunks(b"4\r\nabcd\r\n0\r\nx-trailer: y\r\n", 0),
            ChunkScan::NeedMore(9)
        );
    }

    #[test]
    fn a_body_that_is_not_chunked_framing_is_malformed() {
        assert_eq!(scan_chunks(b"zz\r\nabcd\r\n", 0), ChunkScan::Malformed);
        assert_eq!(scan_chunks(b"\r\nabcd\r\n", 0), ChunkScan::Malformed);
        // A chunk whose data is not followed by CRLF.
        assert_eq!(scan_chunks(b"2\r\nabcd\r\n", 0), ChunkScan::Malformed);
    }

    // The parse resumes where it stopped: a body arriving a byte at a time completes exactly when
    // its last byte lands, and never before.
    #[test]
    fn a_chunked_body_arriving_byte_by_byte_completes_only_on_its_last_byte() {
        let whole = b"4\r\nabcd\r\n3\r\nefg\r\n0\r\n\r\n";
        let mut at = 0;
        for end in 1..whole.len() {
            match scan_chunks(&whole[..end], at) {
                ChunkScan::NeedMore(next) => at = next,
                other => panic!("completed early at {end} of {}: {other:?}", whole.len()),
            }
        }
        assert_eq!(scan_chunks(whole, at), ChunkScan::Complete);
    }
}

#[cfg(test)]
mod rate_precision_tests {
    use super::*;

    fn s(ok: u64, elapsed_s: f64) -> GenStats {
        GenStats {
            ok,
            elapsed_s,
            ..Default::default()
        }
    }

    // THE CASE THAT WAS PUBLISHED AS ZERO. plano hit it twice: one request completed in four seconds
    // is 0.25 req/s, and `as u64` truncation published `0` - which does not say "slow", it says the
    // gateway carried NOTHING. Both external auditors had to carry a written special case to avoid
    // calling a correct engine wrong.
    #[test]
    fn a_sub_one_per_second_rate_is_not_published_as_zero() {
        let r = s(1, 4.0).rps();
        assert!(
            (r - 0.25).abs() < 1e-9,
            "one request in four seconds is 0.25/s, got {r}"
        );
        assert!(
            r > 0.0,
            "a completed request must never publish as a zero rate"
        );
        assert!((s(1, 2.0).rps() - 0.5).abs() < 1e-9);
        assert!((s(3, 4.0).rps() - 0.75).abs() < 1e-9);
    }

    // AND THE OTHER HALF: nothing at or above 1/s moves. The split exists precisely so this change
    // cannot quietly restate a single number the board has already published - if it rounded instead
    // of truncating, every rate on the board could shift by one.
    #[test]
    fn rates_at_or_above_one_per_second_are_unchanged_whole_numbers() {
        assert_eq!(s(100, 1.0).rps(), 100.0);
        assert_eq!(s(44_363, 1.0).rps(), 44_363.0);
        // 19.9/s must still publish 19, exactly as `as u64` did - not 20.
        assert_eq!(
            s(199, 10.0).rps(),
            19.0,
            "truncation, not rounding, above 1/s"
        );
        assert_eq!(
            s(1, 1.0).rps(),
            1.0,
            "exactly 1/s is the boundary and stays whole"
        );
    }

    // A rate is undefined without elapsed time, and an infinity cast to an integer SATURATES rather
    // than wrapping - which would publish 9,223,372,036,854,775,807 req/s as a measurement.
    #[test]
    fn a_rate_with_no_elapsed_time_is_zero_not_an_infinity() {
        assert_eq!(s(10, 0.0).rps(), 0.0);
        assert_eq!(s(0, 0.0).rps(), 0.0);
    }
}
