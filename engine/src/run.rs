// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// The suite driver: what matrix/run.sh did, in Rust.
//
// Walks the protocol grid, probes each cell for what the gateway ACTUALLY serves, sweeps the served
// ones, and writes one snapshot. Nothing here decides anything: every verdict comes from the modules
// that already own it, so this file is sequencing and nothing else.

use std::net::SocketAddr;
use std::time::Duration;

use crate::cell::{CellId, CellOutcome, Served};
use crate::gen::GenStats;
use crate::http::{self, Outcome};
use crate::ingress::Dialect;
use crate::measurement::{Absent, Measurement};
use crate::metric;
use crate::probe::{persistent_transient_verdict, Observation, Verdict};
use crate::search::{self, Probe, Sample};

pub struct RunConfig {
    pub gateway_addr: SocketAddr,
    pub mock_addr: SocketAddr,
    pub model: String,
    /// Per-egress model names. See `Manifest::egress_models`; read through `model_for`, never
    /// directly, so no call site can accidentally send the diagonal's model to a translation cell.
    pub egress_models: std::collections::BTreeMap<String, String>,
    pub auth: String,
    /// Dialects to walk. Ingress is what the client speaks and takes every one of them; egress is what
    /// the upstream speaks and takes the ones a provider serves (`egress_dialects`).
    pub dialects: Vec<Dialect>,
    pub sweep_duration_s: u64,
    pub probe_timeout: Duration,
    /// CPU list the load generator is pinned to, e.g. "4-9". None only in tests.
    pub load_cores: Option<String>,
    /// The CPU list the GATEWAY is pinned to, exactly as taskset was given it.
    ///
    /// Carried so the cost window can report utilisation of those cores and nothing else: the box
    /// also runs the mock and the load generator on their own cores, and a machine-wide figure would
    /// blend three processes and describe none of them. It reads the SAME declaration the pinning
    /// used rather than a second list that could drift from it.
    pub gw_cores: String,
    /// Headers this gateway needs on every request, whatever the cell.
    pub static_headers: Vec<(String, String)>,
    /// Headers that select an egress column, keyed by dialect. Empty for a gateway that routes by
    /// config rather than by header.
    pub egress_headers: std::collections::BTreeMap<String, Vec<(String, String)>>,
    /// The gateway's declared identity, so the memory readers can find its process tree. The SAME
    /// value the launcher's --name and the stop path take: there is no second name for a reader to
    /// disagree with.
    pub runtime: crate::manifest::Runtime,
    /// Run-scoped identities for any companion containers the gateway requires. Empty for
    /// single-container or native gateways. Memory and CPU cost sum across `[runtime]` plus every
    /// entry here so companion footprint is never hidden.
    pub companion_runtimes: Vec<crate::manifest::Runtime>,
    /// THE INGRESS PATH THIS GATEWAY DECLARES, when it is not the dialect's standard one.
    ///
    /// Most gateways serve the OpenAI API at `/v1/chat/completions`. Some mount their compatible
    /// API under a prefix, and one entrant declares `/openai/v1/chat/completions` in its manifest.
    /// The probe ignored that field and used the standard path, so every cell answered a truthful
    /// 404 and the artifact published the gateway as serving nothing at all. That is a false claim
    /// about somebody's product, produced entirely by us, and it is the worst class of error this
    /// board can make.
    ///
    /// Applies to the ONE dialect whose standard path it ends with; every other dialect keeps its
    /// own. A gateway that serves a dialect somewhere unusual says so, and one that does not serve
    /// it at all still answers 404, which is the honest verdict rather than an artefact of ours.
    pub declared_path: String,
    /// Per-cell overrides, keyed `"<ingress>>egress"`. See `Manifest::cell_paths`.
    pub cell_paths: std::collections::BTreeMap<String, String>,
    /// The gateway's declared capability grid and the cells the rig cannot pose. See
    /// `Manifest::matrix` / `Manifest::untestable`. Empty `matrix` means undeclared: every cell is
    /// probed, unchanged from before this field existed.
    pub matrix: Vec<String>,
    pub matrix_note: String,
    /// The reasoning behind the inbound-only rows of `matrix`. See `Manifest::inbound_note`.
    pub inbound_note: String,
    pub untestable_cells: Vec<String>,
    pub untestable_note: String,
    /// HOW TO PUT THE GATEWAY BACK AT REST. The memory group needs a process that has not served
    /// load to read an idle RSS from, and the only way to get one is to restart it, so the spec that
    /// launched it has to be reachable from a metric.
    ///
    /// `None` when the harness does not own the gateway's lifetime (no `launch` in the manifest, or
    /// a run against an already-up target). The memory group then publishes idle as ABSENT rather
    /// than as a reading it knows was taken under load - see `Memory::measure`.
    pub relaunch: Option<crate::launch::LaunchSpec>,
    /// Companion specs restarted alongside `relaunch` (stopped AFTER the gateway in reverse order,
    /// started BEFORE the gateway in declaration order) so every cold-start memory window measures
    /// a clean stack.
    pub relaunch_companions: Vec<crate::launch::CompanionSpec>,
    /// The manifest's post-boot `commands`, REPLAYED ON EVERY RESTART. A gateway with no config
    /// file is configured through its own admin API after it boots, and for docker a stop is
    /// `docker rm -f`: the container's writable layer - the database those commands wrote - is
    /// destroyed with it. Restarting without replaying them relaunches an UNCONFIGURED gateway:
    /// on the 2026-07-28 board one-api lost its three channels at the memory group's restart, and
    /// every metric measured after it (streaming, added latency) failed 100% while throughput,
    /// measured before it, published real numbers - a half-configured gateway answering probes is
    /// exactly the state the initial-launch path refuses to measure.
    pub relaunch_commands: Vec<String>,
    /// THE ONE LAUNCHER THAT OWNS THIS GATEWAY'S NATIVE CHILD, for every restart across every cell.
    ///
    /// `restart_to_rest` used to build a throwaway `RealLauncher` per call: the `Child` it held was
    /// dropped when the function returned, so the NEXT restart's `pkill` killed a process nothing
    /// could `wait()` on, leaking a zombie process-table entry once per served cell over an
    /// eight-hour run. Holding the same launcher here, across every cell, means the launcher that
    /// spawned a native child is still the one asked to stop it next time, so it can actually reap
    /// it (see `RealLauncher::reap_previous_native_child`). Present even when `relaunch` is `None`;
    /// it is simply never used in that case.
    pub relaunch_launcher: std::sync::Mutex<crate::launch::RealLauncher>,
}

impl RunConfig {
    /// The egress columns of this run: the walked dialects an upstream can speak. An inbound-only
    /// dialect is a row and never a column.
    pub fn egress_dialects(&self) -> Vec<Dialect> {
        self.dialects
            .iter()
            .copied()
            .filter(|d| !d.is_inbound_only())
            .collect()
    }
}

/// Every header one request carries: how this INGRESS dialect authenticates, then whatever the
/// gateway needs to select this EGRESS column.
///
/// Two axes, and they are genuinely different things. The auth header belongs to the protocol the
/// client is speaking and is identical across gateways, so it comes from `Dialect`. The routing
/// header belongs to the gateway and is how some of them decide which upstream to call, so it comes
/// from the manifest, keyed by column. Collapsing them into one hardcoded shape is what sent
/// `authorization: Bearer` to dialects that do not use one.
/// Where to send this dialect's probe: the gateway's declared path when it is a longer form of this
/// dialect's standard one, otherwise the standard.
/// The model name this cell must send to reach ITS egress column.
///
/// Every request the grid makes goes through here rather than reading `cfg.model`, because reading
/// the bare field is exactly the defect this exists to prevent: most gateways pick the upstream from
/// the model name, so a fixed model sends the same request for all six egress columns, reaches one
/// upstream, and publishes six cells for one measurement - a translation claim the gateway was never
/// asked to perform. Falls back to the declared `model` when the manifest names nothing for this
/// column, which is right for a single-upstream gateway and for the column whose canonical name is
/// already the declared one.
pub fn model_for(cfg: &RunConfig, egress: &str) -> String {
    cfg.egress_models
        .get(egress)
        .cloned()
        .unwrap_or_else(|| cfg.model.clone())
}

pub fn path_for(cfg: &RunConfig, ingress: Dialect, egress: &str) -> String {
    let standard = ingress.path(&model_for(cfg, egress));
    // Most specific first: a cell's own path, then the gateway's declared one, then the standard.
    if let Some(p) = cfg
        .cell_paths
        .get(&format!("{}>{}", ingress.as_str(), egress))
    {
        return p.clone();
    }
    if !cfg.declared_path.is_empty()
        && cfg.declared_path != standard
        && cfg.declared_path.ends_with(&standard)
    {
        return cfg.declared_path.clone();
    }
    standard
}

/// The exact header list one cell is driven with: the dialect's own credential headers, then the
/// manifest's always-on headers, then the ones that select this egress column.
///
/// ONE HEADER PER NAME ON THE WIRE, and the rig's own copy is the one that goes.
///
/// Ledger RIG-12's remainder. This used to concatenate all three sources unfiltered, and nothing
/// stopped a manifest declaring a name the dialect already sends - `gateways/litellm-rust` declares
/// `Authorization: Bearer {GW_AUTH}`, which collides with the bearer header the openai,
/// openai-responses, cohere and bedrock ingress dialects each send. Two `authorization` headers left
/// on one request, and HTTP does not define which a server honours: first, last, or comma-joined and
/// rejected, by implementation. Nothing errors, the gateway authenticates as SOMEBODY, and a clean
/// number is published for a request whose credential and therefore whose tenant and route we cannot
/// state. A wrong measurement that looks entirely right.
///
/// The dialect's wins because the credential is the HARNESS's to assert: `cfg.auth` is the token
/// this run holds (one gateway mints it at launch), and the shape is what a real client of that
/// dialect sends. A manifest able to override it could have a gateway measured under an identity the
/// harness cannot name. Disclosed rather than silent: `Manifest::rig_owned_headers_declared` reports
/// the collision through `otb validate`, naming the file and the header.
///
/// Dropping, not refusing at load, because the one manifest that trips this is a first-party file
/// and refusing would stop the whole benchmark rather than measure it unambiguously. The comparison
/// is exact today - that manifest's value is byte-identical to the header it duplicates - so this
/// changes what goes on the wire only in the case that was undefined anyway.
pub(crate) fn headers_for(
    cfg: &RunConfig,
    ingress: Dialect,
    egress: &str,
) -> Vec<(String, String)> {
    let mut out = ingress.auth_headers(&cfg.auth);
    // Case-insensitively, because HTTP header names are (`HttpResponse::header` already reasons this
    // way) and `Authorization` vs `authorization` is the same header to every server that reads it.
    let rig_owned: Vec<String> = out.iter().map(|(n, _)| n.to_ascii_lowercase()).collect();
    let push = |out: &mut Vec<(String, String)>, (n, v): (String, String)| {
        if rig_owned.contains(&n.to_ascii_lowercase()) {
            return;
        }
        out.push((n, v));
    };
    for h in cfg.static_headers.iter().cloned() {
        push(&mut out, h);
    }
    if let Some(extra) = cfg.egress_headers.get(egress) {
        for h in extra.iter().cloned() {
            push(&mut out, h);
        }
    }
    out
}

/// Ask the gateway whether it serves this pairing. The answer comes only from what was OBSERVED:
/// THE MOST SIMULTANEOUS CONNECTIONS THIS HOST CAN ACTUALLY MAKE TO ONE DESTINATION.
///
/// A TCP connection is identified by (src ip, src port, dst ip, dst port). Every load window drives
/// ONE destination, so simultaneous connections are bounded by this host's ephemeral source ports:
/// `net.ipv4.ip_local_port_range`. Asking past it does not measure a bigger gateway - `connect`
/// starts returning EADDRNOTAVAIL, and before `GenStats::rig_refused` existed those landed in the
/// failure count where nothing could tell them apart from the gateway refusing, so the search would
/// publish the rig's port range as the gateway's ceiling.
///
/// EVERY NUMBER HERE IS READ OR DERIVED, none chosen. The ceiling is the largest power of two that
/// fits the host's own range - powers of two because the ladder doubles, so a ceiling between rungs
/// would be reachable only by the clamp and would make the top rung a different shape from every
/// rung below it.
///
/// The fallback, when /proc cannot be read (macOS, a restricted container), is the same computation
/// over Linux's own documented default range rather than a constant somebody picked: if we cannot
/// ask the host, we assume the host is stock.
///
/// TIME_WAIT is not handled by shaving a fraction off - that would be an invented number doing a
/// real job badly. A closed connection holds its port until TIME_WAIT expires, so the orchestrator
/// enables `net.ipv4.tcp_tw_reuse` before a run and the kernel recycles them for new outbound
/// connections. Widening the range or changing that policy needs no change here: this reads whatever
/// the host is actually configured to do.
pub fn host_connection_ceiling() -> u32 {
    // Linux's compiled-in default, used only when the real one cannot be read.
    const STOCK_LINUX_RANGE: (u32, u32) = (32_768, 60_999);
    let (lo, hi) = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|t| {
            let mut p = t.split_whitespace().filter_map(|v| v.parse::<u32>().ok());
            match (p.next(), p.next()) {
                (Some(lo), Some(hi)) if hi > lo => Some((lo, hi)),
                _ => None,
            }
        })
        .unwrap_or(STOCK_LINUX_RANGE);
    let usable = hi - lo + 1;
    let mut ceiling = 1u32;
    while ceiling * 2 <= usable {
        ceiling *= 2;
    }
    ceiling
}

/// The concurrency ceiling for a HELD-OPEN STREAM, which is a different physical bound from a request.
///
/// `host_connection_ceiling` derives its answer from the ephemeral port range, and for short requests
/// that is exactly right: a request opens a socket, completes in milliseconds, and hands the port
/// back, so how many can be in flight at once is a question about ports.
///
/// A streaming lane does not do that. It holds its connection open for the whole window - the mock
/// paces 64 frames at 20ms, so about 1.28 seconds - and for that entire time it also holds a task, a
/// read buffer, and a file descriptor on the rig, one on the gateway, and one on the mock. The
/// binding resource is therefore DESCRIPTORS, not ports, and descriptors are the smaller number by a
/// wide margin on a STOCK box.
///
/// ON THE BENCH BOX IT IS NOT, AND THIS GUARD NEVER BINDS THERE. `run-on-ec2.sh` raises the fd limit
/// to 1,048,576, so the descriptor term is 1048576/3 rounded down to a power of two = 262,144, while
/// the port term is 32,768. `min()` therefore picks ports on every field run and the descriptor half
/// of this derivation has never once participated in a result. The 2026-07-29 run climbing apisix to
/// c=32,768 held-open streams is what that looks like: the guard written to stop it was inert.
///
/// NOT PAPERED OVER WITH A SMALLER NUMBER, deliberately. The note above on `STREAM_RUNAWAY_CAP`
/// explains why - litellm-rust reached c=6,144 and aisix c=4,096 with every window passing, so a cap
/// chosen anywhere near where measurements live would have clipped three gateways and published a
/// smaller rung as their peak, which is worse than an honest hole. A ceiling chosen near where
/// measurements live becomes part of the measurement.
///
/// What actually binds at 32,768 concurrent lanes is neither ports nor descriptors: it is MEMORY AND
/// CPU IN THE ENGINE PROCESS, which holds an `SseReader` with its buffers per lane on a box that is
/// also running the pinned gateway and the mock. That is the rig saturating, and the ladder cannot
/// tell it apart from a gateway that is still fast - so the honest fix is to DETECT and disclose rig
/// saturation, not to guess a number that stops the climb before it. Left as a known gap rather than
/// closed with an invented threshold.
///
/// The 2026-07-29 run inherited the port bound and climbed apisix's stream ladder to c=32768 on both
/// of its streamable cells. Forty-nine thousand usable ports made that the largest power of two the
/// port rule allowed, so the ladder ran to the top, never plateaued - because past a few thousand
/// held-open streams the RIG is what is saturating, and a saturating rig keeps yielding small
/// increments rather than the flat run the search stops on - and published nothing at all. Thirty-two
/// thousand concurrently-held SSE streams on one box is not a measurement of a gateway.
///
/// A THIRD OF THE DESCRIPTOR BUDGET, not all of it: the rig needs descriptors for everything else it
/// is doing, and a ladder that climbs until the process runs out of file handles measures the ladder.
/// Still capped by the port rule, which remains a real bound and is simply not the first one to bite.
///
/// AND A RUNAWAY BACKSTOP, WHICH IS NOT THE SAME AS A MEASUREMENT BOUND.
///
/// An earlier version of this put a constant ceiling at 4096, reasoning that no gateway had cleanly
/// exceeded c=2178. The field's own sweeps said otherwise: apisix sustained c=16384 with ZERO stalls
/// and every window passing, litellm-rust c=6144, aisix c=4096. That constant would have clipped
/// three gateways and published a smaller rung as their peak - a wrong number, which is worse than an
/// honest hole. A ceiling chosen near where measurements live becomes part of the measurement.
///
/// So the ladder's real stopping condition is MEASURED: it climbs until its rungs stop holding, and
/// `saturation_plateau` publishes the best rung that actually passed (see the bound-versus-ceiling
/// note there). `STREAM_RUNAWAY_CAP` exists only so a bug cannot climb forever - it sits far above
/// anything this field has produced or plausibly could, so it never participates in a result. If a
/// search ever reaches it, that is a runaway to investigate and not a gateway's ceiling to publish.
const STREAM_RUNAWAY_CAP: u32 = 65_536;

pub fn stream_connection_ceiling() -> u32 {
    // Read the process's own limit rather than assuming a distro default: run-on-ec2.sh raises it,
    // and a derived ceiling means raising it is the only thing anyone has to change.
    let soft_fds = std::fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|t| {
            t.lines()
                .find(|l| l.starts_with("Max open files"))
                .and_then(|l| {
                    l.split_whitespace()
                        .nth(3)
                        .and_then(|v| v.parse::<u32>().ok())
                })
        })
        // POSIX's own floor when the limit cannot be read. Deliberately small: guessing high here
        // would reintroduce exactly the ladder this function exists to bound.
        .unwrap_or(1024);
    stream_ceiling_from(soft_fds, host_connection_ceiling())
}

/// The derivation itself, PURE, so it can be tested against a box other than the one running the
/// test. The host-reading wrapper above cannot be: on a developer machine `/proc` is absent and both
/// ceilings collapse to their fallbacks, so a test driving it agrees with any implementation - the
/// exact shape of a guard that cannot fail. The numbers that mattered came from the bench box, and
/// this is what lets them be asserted from anywhere.
fn stream_ceiling_from(soft_fds: u32, port_ceiling: u32) -> u32 {
    let usable = (soft_fds / 3).max(1);
    let mut ceiling = 1u32;
    while ceiling * 2 <= usable {
        ceiling *= 2;
    }
    ceiling.min(port_ceiling).min(STREAM_RUNAWAY_CAP)
}

/// The probe's wording for a gateway that refused or dropped the connection. The grid restarts the
/// gateway when a probe ends with it (`run_grid_cells`), so a rig-side failure must never use it:
/// restarting the gateway cannot give this host a free port.
const NO_CONNECTION_PREFIX: &str = "no connection to the gateway";

/// a real status with a healthy rig is the gateway's own answer, no HTTP answer at all is not.
pub fn probe_cell(cfg: &RunConfig, id: &CellId, mock_healthy: bool) -> Served {
    let (attempts, pause_s) = crate::probe::transient_budget();
    probe_cell_within(
        cfg,
        id,
        mock_healthy,
        attempts,
        Duration::from_secs(u64::from(pause_s)),
    )
}

/// The same probe over an EXPLICIT budget, so a test can exercise the retry loop without sleeping
/// through the field's real pause.
///
/// The pause is a minute of wall clock across the budget. Tests that sat through it did not just run
/// slowly, they held sockets while they waited and starved the rest of the suite, which is how a
/// neighbouring stream test started failing under parallel load - a test made flaky by another test
/// is worse than a slow one, because the red it produces points at innocent code. `supervise.rs`
/// already injects its own sleep for exactly this reason; this follows it.
pub fn probe_cell_within(
    cfg: &RunConfig,
    id: &CellId,
    mock_healthy: bool,
    attempts: u32,
    pause: Duration,
) -> Served {
    let (mut last, mut retryable) = probe_cell_once(cfg, id, mock_healthy);
    // SPEND THE BUDGET THE VERDICT CLAIMS TO HAVE SPENT.
    //
    // `Verdict::Failed` is documented as "the failure persisted across the whole budget", and
    // `transient_budget()` exists to fund that, but nothing outside its own tests ever called it: a
    // single 503 was recorded as "this gateway does not serve this pairing", permanently, on the
    // board. A status that says TEMPORARILY unavailable in words is not a capability.
    //
    // The harness makes this condition itself. Cells run back to back with no settle and the metric
    // before each probe is a heavy load, so a gateway with admission control can still be shedding
    // when the next cell asks whether it exists. busbar answered 503 on 26 of 36 cells in the
    // 2026-07-28 field run and every one was published as a red; the day before, on a lighter
    // engine, it served all 36. Its egress lanes all still answered under openai ingress in the
    // same run, which is what shows the lanes were healthy and the moment was not.
    //
    // Every cell gets the same attempts and the same pause - the budget takes no arguments for that
    // reason - so no cell can be tried harder than another.
    for attempt in 1..attempts {
        let Some(why) = retryable.clone() else { break };
        eprintln!(
            "[probe] {id}: {why} - retry {attempt}/{} after {}s rather than recording a moment as \
             a capability",
            attempts - 1,
            pause.as_secs()
        );
        std::thread::sleep(pause);
        let (next, next_retryable) = probe_cell_once(cfg, id, mock_healthy);
        last = next;
        retryable = next_retryable;
    }
    last
}

/// One probe attempt: the verdict, and WHY it is worth asking again, if it is.
///
/// The second half is what `probe_cell` spends the budget on. Two kinds of answer deserve another
/// ask, and they arrive through different doors:
///
///   - a transient STATUS (503 and friends), which is the gateway saying "not right now"
///   - a transient TRANSPORT failure (no answer at all, or a refused connection), which is the
///     gateway not saying anything right now
///
/// Both are moments. The harness manufactures both: cells run back to back with no settle and the
/// metric before each probe is a heavy load, so the next cell asks its question of a gateway still
/// shedding. busbar lost 26 cells to the first door in the 2026-07-28 field run and litellm-python
/// lost three to the second, its served count sliding 8 -> 7 -> 5 across the day's runs while the
/// cells it lost were recorded "the gateway accepted the connection and never answered".
///
/// A malformed response and an unknown dialect are NOT retryable: the first is a real answer the
/// gateway keeps giving, the second is our own manifest and no amount of asking changes it.
fn probe_cell_once(cfg: &RunConfig, id: &CellId, mock_healthy: bool) -> (Served, Option<String>) {
    let Ok(ing) = id.ingress.parse::<Dialect>() else {
        return (
            Served::Untestable(format!("unknown ingress dialect {}", id.ingress)),
            None,
        );
    };
    let path = path_for(cfg, ing, &id.egress);
    let body = ing.body(&model_for(cfg, &id.egress));
    match http::post_json(
        cfg.gateway_addr,
        &path,
        body.as_bytes(),
        &headers_for(cfg, ing, &id.egress),
        cfg.probe_timeout,
    ) {
        // A 2xx IS NOT AN ANSWER UNTIL IT IS ONE. The body must be a well-formed response of the
        // INGRESS dialect carrying assistant text; an empty message, an error object or another
        // dialect's body is a failed probe with the body kept as evidence. Not retryable: it is a
        // real answer the gateway keeps giving.
        Outcome::Response(r) if (200..300).contains(&r.status) => {
            match ing.nonstream_response_problem(r.body()) {
                None => (Served::Yes, None),
                Some(why) => (
                    Served::No(
                        Verdict::Failed,
                        crate::cell::Evidence {
                            status: r.status,
                            body_snippet: crate::cell::Evidence::snippet_within(
                                &format!("{why}: {}", String::from_utf8_lossy(r.body())),
                                600,
                            ),
                        },
                    ),
                    None,
                ),
            }
        }
        Outcome::Response(r) => {
            // WHAT IT ACTUALLY SAID. Without this a declined cell is a bare verdict, and a whole
            // field answering 4xx for one rig-side reason reads as every gateway supporting nothing.
            let evidence = crate::cell::Evidence {
                status: r.status,
                body_snippet: crate::cell::Evidence::snippet(&String::from_utf8_lossy(r.body())),
            };
            // A REFUSAL WE PROVOKED IS NOT A CAPABILITY VERDICT. A real client of some dialects signs
            // its requests and the harness cannot: it sends a bearer token and will not forge a
            // signature. A gateway that checks credentials properly answers 401/403 to that, which is
            // CORRECT behaviour, so grading it as a refusal would publish a red the gateway did not
            // earn. Decided here rather than in `persistent_transient_verdict` because that function
            // is a pure function of the observed status and must stay one - this needs the dialect,
            // which is a property of our own instrument, not of the gateway.
            if ing.auth_is_unforgeable_by_the_rig() && matches!(r.status, 401 | 403) {
                return (Served::UnprobedAuth(evidence), None);
            }
            // The verdict decides which of the three this is, and they are NOT interchangeable.
            // A cell the manifest DECLARES supported stays a failure when it rejects the common
            // request, even with 404/501: those statuses cannot erase researched support and turn
            // a broken cell grey. Only an undeclared pairing can receive the NotConfigured routing
            // observation. NotVerified means the rig could not get a fair reading, regardless of
            // support, and recording it as "does not serve" would convict on the rig's failure.
            let retry = crate::probe::status_is_transient(r.status)
                .then(|| format!("HTTP {} is transient", r.status));
            match persistent_transient_verdict(Observation {
                status: Some(r.status),
                mock_healthy,
                pairing_supported: crate::manifest::matrix_declared_capable(
                    &cfg.matrix,
                    &id.ingress,
                    &id.egress,
                ) == Some(true),
            }) {
                v @ (Verdict::NotConfigured | Verdict::Failed) => {
                    // Retry only transient statuses: a supported 404/501 is Failed but
                    // deterministic, and NotConfigured cannot change by asking again.
                    let retry = if v == Verdict::Failed { retry } else { None };
                    (Served::No(v, evidence), retry)
                }
                Verdict::NotVerified => (
                    Served::Untestable(format!(
                        "status {} observed, but the rig could not confirm itself, so this says nothing about the gateway",
                        r.status
                    )),
                    retry,
                ),
            }
        }
        // No HTTP answer at all: the gateway may never have been reached, so this says nothing
        // about it. Never a gateway fault.
        Outcome::ConnectionFailed(e) => (
            Served::Untestable(format!("{NO_CONNECTION_PREFIX}: {e}")),
            Some("the connection was refused".to_string()),
        ),
        // THIS HOST ran out of ports or descriptors, so the gateway was never asked. Untestable like
        // a refused connection, but NOT worded with `NO_CONNECTION_PREFIX`: that text is what makes
        // the grid restart the gateway, and restarting it cannot give this host a free port. Worth
        // another ask, because ports drain out of TIME_WAIT while the probe pauses.
        Outcome::RigExhausted(e) => (
            Served::Untestable(format!(
                "this host could not open a connection (ephemeral ports or descriptors exhausted), \
                 so the gateway was never asked: {e}"
            )),
            Some("this host had no free connection to make".to_string()),
        ),
        Outcome::TimedOut => (
            Served::Untestable("the gateway accepted the connection and never answered".into()),
            Some("the gateway did not answer in time".to_string()),
        ),
        // A response we cannot parse is a real answer the gateway keeps giving; asking again spends
        // the budget to be handed the same bytes.
        Outcome::Malformed { message, .. } => (
            Served::Untestable(format!("unparseable response: {message}")),
            None,
        ),
        // WE NEVER ASKED, so there is nothing here to grade. `Untestable` and never `Served::No`:
        // every other arm above describes something the GATEWAY did, and this one describes a
        // manifest of ours that declared a header we will not put on the wire. Recording it as a
        // capability verdict would convict a gateway of our defect, and `probe::Verdict` has the
        // right word for it already - NotVerified is "a statement about the RIG, not the gateway",
        // which `Untestable` is how this function spells.
        //
        // No retry: the manifest will say the same thing on the next attempt, so the budget would be
        // spent to be refused identically. It is loud on stderr so the run points at the file to fix.
        Outcome::RigRefused(why) => {
            eprintln!(
                "probe: refused to send to {}>{} - {why}. The gateway was never asked; fix the \
                 manifest that declared it",
                id.ingress, id.egress
            );
            (
                Served::Untestable(format!(
                    "the rig refused to send this request, so the gateway was never asked: {why}"
                )),
                None,
            )
        }
    }
}

/// Drives the load generator at one concurrency, for the searches.
struct SweepProbe<'a> {
    cfg: &'a RunConfig,
    path: String,
    body: String,
    /// The SAME composed header list the probe authenticated this cell with. Carried per probe rather
    /// than rebuilt inside `spawn_pinned`, so the window and the probe cannot end up speaking to the
    /// gateway as two different clients.
    headers: Vec<(String, String)>,
    /// Why the most recent window could not be run, when it could not. Read by `sweep_cell` after
    /// the climb so an interrupted sweep names its cause and rung instead of only stopping.
    stop: Option<SweepInterruption>,
}

/// A throughput sweep the RIG stopped: the rung whose window could not run, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct SweepInterruption {
    pub conc: u32,
    /// `RigLimited` when the rig itself refused (a thread, or its own connections);
    /// `NotMeasured` when the loadgen child gave back no readable stats line, which does not say
    /// whether the rig or the harness was at fault.
    pub reason: Absent,
    pub cause: String,
}

/// Classify one sweep window. `Err` is a window the RIG could not run (the climb stops and keeps
/// what it has); `Ok` is a real observation of the gateway, failed or not.
///
/// A free function so the classification is testable without spawning a loadgen child.
fn sweep_sample(
    concurrency: u32,
    stats: Option<GenStats>,
    elapsed: Duration,
) -> Result<Sample, SweepInterruption> {
    let stop = |reason: Absent, cause: String| SweepInterruption {
        conc: concurrency,
        reason,
        cause,
    };
    let Some(stats) = stats else {
        return Err(stop(
            Absent::NotMeasured,
            "the load generator child returned no readable stats line (it could not be run, or its \
             output could not be parsed)"
                .to_string(),
        ));
    };
    // The OS refusing a thread means the window never ran at the requested concurrency: a RIG
    // limit, not a gateway result, so the search must stop rather than read a turnover.
    if stats.spawn_failed {
        eprintln!("loadgen: could not reach c={concurrency}; the rig refused a thread");
        return Err(stop(
            Absent::RigLimited,
            "the rig refused a load-generator thread, so the window never ran at this concurrency"
                .to_string(),
        ));
    }
    // THE RIG RUNNING OUT IS NOT A GATEWAY RESULT, and it is the same class of fact
    // `spawn_failed` already models: the window never ran at the concurrency it claims, so
    // nothing about the gateway was learned at any concurrency we could name.
    //
    // These are connections THIS HOST could not make - ephemeral ports or descriptors exhausted
    // (EADDRNOTAVAIL/EMFILE). They used to land in `fail` beside a genuine refusal, so the gate
    // failed and the search recorded our own port range as the gateway's ceiling. Counting them
    // separately was only half the fix: a window containing any of them still failed, and still
    // failed for our reason. It is unmeasured instead.
    if stats.rig_refused > 0 {
        eprintln!(
            "loadgen: could not reach c={concurrency}; this host refused {} of its own connections \
             (ephemeral ports or descriptors exhausted) - the window never ran at that concurrency",
            stats.rig_refused
        );
        return Err(stop(
            Absent::RigLimited,
            format!(
                "this host refused {} of its own connections (ephemeral ports or descriptors \
                 exhausted)",
                stats.rig_refused
            ),
        ));
    }
    // A WINDOW THE RIG RAN AND THE GATEWAY ANSWERED NOTHING IN IS A FAILED RUNG, not an interruption.
    //
    // The generator only counts exchanges that finish inside the window, so a gateway whose requests
    // all take longer than the window (plano near c=512: p99 5.9 s at c=256 against a 6 s window)
    // reports ok=0 fail=0. Nothing on the rig went wrong - the child ran, nothing refused - so this
    // is the turnover the climb is looking for. It ends the climb normally, the frontier keeps every
    // rung below it, and this rung becomes the boundary evidence. No percentile: nothing completed,
    // and a 0 us tail would be the best on the board.
    if stats.ok == 0 && stats.fail == 0 {
        eprintln!(
            "loadgen: the window at c={concurrency} completed no request in {:.3}s; recorded as a \
             failed rung (the gateway finished nothing inside the window), not a rig interruption",
            elapsed.as_secs_f64()
        );
        return Ok(
            Sample::new(0.0, false).with_reading(crate::search::Reading {
                p99_us: None,
                ok: 0,
                fail: 0,
            }),
        );
    }
    // THE LATENCY RIDES ALONG WITH THE RATE, because the generator already measured it.
    //
    // This used to return the rate and the verdict alone, and the p99 this window ran at died
    // here. That single narrowing is why the engine ran a SECOND search to answer "and how much
    // at 20ms?": the answer was not readable off the sweep it had just taken. The second search
    // ran after the memory group had restarted the gateway, so the two published throughput
    // numbers described two different states of it. Carrying the reading is what lets one sweep
    // answer both, from one set of windows, on one state of the gateway.
    Ok(
        Sample::new(stats.rps(), stats.fail == 0 && stats.ok > 0).with_reading(
            crate::search::Reading {
                p99_us: stats.p99_us,
                ok: stats.ok,
                fail: stats.fail,
            },
        ),
    )
}

impl Probe for SweepProbe<'_> {
    fn probe(&mut self, concurrency: u32) -> Option<Sample> {
        // THE GENERATOR RUNS AS ITS OWN PINNED PROCESS, exactly as the Go one did.
        //
        // Running it in-process would put load generation on the orchestrator's cores, competing
        // with the gateway under test and with our own bookkeeping. The core split (gateway 0-3,
        // load 4-9, mock 10-15) IS the comparability basis of every published number: an unpinned
        // generator measures a different machine than a pinned one, and the difference is invisible
        // in the artifact. Same binary, separate process, same pinning the load generator has always
        // had.
        let started = std::time::Instant::now();
        let stats = self.spawn_pinned(concurrency);
        match sweep_sample(concurrency, stats, started.elapsed()) {
            Ok(sample) => {
                self.stop = None;
                Some(sample)
            }
            Err(why) => {
                self.stop = Some(why);
                None
            }
        }
    }
}

impl SweepProbe<'_> {
    /// Run one window in a pinned child and read its stats line back.
    fn spawn_pinned(&self, concurrency: u32) -> Option<GenStats> {
        load_window(self.cfg, &self.path, &self.body, &self.headers, concurrency)
    }
}

#[cfg(test)]
mod sweep_interruption_tests {
    use super::*;
    use crate::search::{climb_rungs_report, ProbedPoint};

    /// Drives `sweep_sample` - the same classification `SweepProbe::probe` applies - over windows a
    /// closure fabricates, so the climb and the frontier see exactly what a real sweep would.
    struct StubSweep<F: FnMut(u32) -> Option<GenStats>> {
        window: F,
        stop: Option<SweepInterruption>,
    }

    impl<F: FnMut(u32) -> Option<GenStats>> Probe for StubSweep<F> {
        fn probe(&mut self, concurrency: u32) -> Option<Sample> {
            let stats = (self.window)(concurrency);
            match sweep_sample(concurrency, stats, Duration::from_secs(6)) {
                Ok(s) => Some(s),
                Err(why) => {
                    self.stop = Some(why);
                    None
                }
            }
        }
    }

    /// A clean window whose tail grows with concurrency and whose rate turns over past c=128.
    fn clean(c: u32) -> GenStats {
        let ok = u64::from(c.min(128)) * 600;
        GenStats {
            ok,
            fail: 0,
            elapsed_s: 6.0,
            p50_us: Some(u64::from(c) * 100),
            p99_us: Some(u64::from(c) * 400),
            ..GenStats::default()
        }
    }

    fn perf_of(points: Vec<ProbedPoint>, interrupted: Option<SweepInterruption>) -> CellPerf {
        CellPerf {
            points,
            interrupted,
        }
    }

    #[test]
    fn an_empty_window_is_a_failed_rung_without_a_tail_not_an_interruption() {
        // The child reports p99=0 on an empty window; that zero must not become a tail.
        let empty = GenStats {
            elapsed_s: 0.0,
            p50_us: Some(0),
            p99_us: Some(0),
            ..GenStats::default()
        };
        let s = sweep_sample(512, Some(empty), Duration::from_secs(6))
            .expect("an empty window the rig ran is an observation, not a rig stop");
        assert!(!s.passed);
        assert_eq!(s.value, 0.0);
        assert_eq!(
            s.reading,
            Some(crate::search::Reading {
                p99_us: None,
                ok: 0,
                fail: 0
            })
        );
    }

    // C2(a): plano near c=512 finishes nothing inside the window. The climb must end there as a
    // turnover, and every published rate must be the one August published from the rungs below.
    #[test]
    fn a_gateway_answering_nothing_at_c512_ends_the_climb_with_a_disqualified_rung() {
        let mut p = StubSweep {
            window: |c: u32| {
                Some(if c >= 512 {
                    GenStats {
                        elapsed_s: 0.0,
                        p99_us: Some(0),
                        ..GenStats::default()
                    }
                } else {
                    clean(c)
                })
            },
            stop: None,
        };
        let climb = climb_rungs_report(&mut p, 1, 65_536);
        assert_eq!(climb.interrupted_at, None, "not a rig interruption");
        assert!(p.stop.is_none());
        let top: Vec<&ProbedPoint> = climb
            .points
            .iter()
            .filter(|pt| pt.concurrency == 512)
            .collect();
        assert_eq!(top.len(), crate::search::WINDOWS_PER_RUNG);
        assert!(top.iter().all(|pt| !pt.passed));
        assert_eq!(
            climb.points.iter().map(|pt| pt.concurrency).max(),
            Some(512),
            "the climb stops at the failed rung"
        );

        let frontier = metric::frontier_for_perf(&perf_of(climb.points.clone(), None));
        // What August published: the same rungs without the c=512 windows, which it dropped.
        let august_points: Vec<ProbedPoint> = climb
            .points
            .iter()
            .filter(|pt| pt.concurrency < 512)
            .cloned()
            .collect();
        let august = metric::frontier_for_perf(&perf_of(august_points, None));
        assert_eq!(frontier.len(), august.len());
        for (now, then) in frontier.iter().zip(&august) {
            assert_eq!(now.p99_bound_us, then.p99_bound_us);
            assert_eq!(now.rps.copied(), then.rps.copied());
            assert_eq!(now.concurrency.copied(), then.concurrency.copied());
            assert_eq!(now.p99_us.copied(), then.p99_us.copied());
            assert!(!now.lower_bound, "a turnover is a ceiling, not a floor");
        }
        let unbounded = frontier
            .iter()
            .find(|r| r.p99_bound_us.is_none())
            .expect("the unbounded reading is always published");
        assert_eq!(unbounded.rps.copied(), Some(12_800.0));
        assert_eq!(unbounded.concurrency.copied(), Some(128));
        assert_eq!(
            unbounded.first_disqualified_conc.copied(),
            Some(512),
            "the rung that answered nothing is the boundary evidence"
        );
    }

    // C2(b)/(c): a REAL rig stop at rung k keeps rungs below k, marks every reading a lower bound and
    // names the cause and the rung.
    #[test]
    fn a_spawn_failure_at_rung_k_keeps_the_rungs_below_it_as_a_named_lower_bound() {
        let mut p = StubSweep {
            window: |c: u32| {
                Some(if c >= 64 {
                    GenStats {
                        spawn_failed: true,
                        ..GenStats::default()
                    }
                } else {
                    // A 2ms+ tail everywhere, so the 1ms bound is met by no rung.
                    GenStats {
                        p99_us: Some(2_000 + u64::from(c) * 400),
                        ..clean(c)
                    }
                })
            },
            stop: None,
        };
        let climb = climb_rungs_report(&mut p, 1, 65_536);
        assert_eq!(climb.interrupted_at, Some(64));
        assert!(climb.points.iter().all(|pt| pt.concurrency < 64));
        assert_eq!(
            climb.points.len(),
            6 * crate::search::WINDOWS_PER_RUNG,
            "rungs 1..32 are kept"
        );
        let stop = p.stop.take().expect("the probe records why it stopped");
        assert_eq!(stop.conc, 64);
        assert_eq!(stop.reason, Absent::RigLimited);

        let perf = perf_of(climb.points, Some(stop));
        let frontier = metric::frontier_for_perf(&perf);
        assert_eq!(frontier.len(), crate::frontier::P99_BOUNDS_US.len() + 1);
        let unbounded = frontier
            .iter()
            .find(|r| r.p99_bound_us.is_none())
            .expect("unbounded");
        assert_eq!(
            unbounded.rps.copied(),
            Some(3_200.0),
            "the frontier is kept"
        );
        assert_eq!(unbounded.concurrency.copied(), Some(32));
        assert!(unbounded.lower_bound);
        assert_eq!(unbounded.first_disqualified_conc.copied(), None);
        assert_eq!(
            unbounded.first_disqualified_conc.reason(),
            Some(&Absent::RigLimited)
        );
        let d = unbounded
            .first_disqualified_conc
            .detail()
            .unwrap_or_default();
        assert!(d.contains("sweep interrupted by the rig at c=64"), "{d}");
        assert!(d.contains("thread"), "the cause is named: {d}");
        for r in frontier.iter().filter(|r| r.rps.is_measured()) {
            assert!(
                r.lower_bound,
                "every reading of an interrupted sweep is a floor"
            );
        }
        let tight = frontier
            .iter()
            .find(|r| r.p99_bound_us == Some(1_000))
            .expect("1ms");
        assert!(!tight.rps.is_measured());
        let d = tight.rps.detail().unwrap_or_default();
        assert!(d.contains("interrupted by the rig at c=64"), "{d}");

        // And the cause reaches the published absences map, where nothing else carries it.
        let rec = crate::record::CellPerf {
            frontier,
            ..Default::default()
        };
        let abs = rec.absences();
        let e = abs
            .get("frontier.unbounded.first_disqualified_conc")
            .expect("an interrupted boundary is published with its reason");
        assert_eq!(e.reason, Absent::RigLimited);
    }

    #[test]
    fn an_uninterrupted_boundary_that_ran_out_of_range_stays_out_of_the_absences_map() {
        let mut p = StubSweep {
            window: |c: u32| Some(clean(c)),
            stop: None,
        };
        let climb = climb_rungs_report(&mut p, 1, 256);
        assert_eq!(climb.interrupted_at, None);
        let rec = crate::record::CellPerf {
            frontier: metric::frontier_for_perf(&perf_of(climb.points, None)),
            ..Default::default()
        };
        assert!(!rec
            .absences()
            .keys()
            .any(|k| k.ends_with("first_disqualified_conc")));
    }
}

/// Drive one pinned load window against the gateway and read the generator's stats line back.
///
/// Shared by the throughput search and the memory window so both put load on the box the same way:
/// same binary, same pinning, its own process. A memory number taken under a differently-generated
/// load is not comparable with a throughput number taken under this one.
/// Stop the gateway and start it again, returning only once it is ready to serve.
///
/// This exists for ONE reason: an idle memory reading has to come from a process that has not served
/// load, and after the throughput sweep no such process exists. Restarting is the only way to get one
/// back. The alternative that was in place - reading RSS where the process happened to be - published
/// post-load memory as idle and made every cell depend on the load the cell before it had run.
///
/// Errors carry the stage that failed, because "could not restart" and "restarted but never came
/// back" are different findings: the first leaves the gateway up, the second leaves it down and every
/// later cell in the grid will fail too.
pub fn restart_to_rest(
    spec: &crate::launch::LaunchSpec,
    launcher: &std::sync::Mutex<crate::launch::RealLauncher>,
    commands: &[String],
) -> Result<(), String> {
    restart_to_rest_with_companions(spec, &[], launcher, commands)
}

/// Cold-restart the gateway AND any companion containers it depends on.
/// Ordering invariant: stop gateway FIRST, stop companions in reverse order, start companions in
/// declaration order (waiting on healthchecks), start gateway, then replay `commands`.
pub fn restart_to_rest_with_companions(
    spec: &crate::launch::LaunchSpec,
    companions: &[crate::launch::CompanionSpec],
    launcher: &std::sync::Mutex<crate::launch::RealLauncher>,
    commands: &[String],
) -> Result<(), String> {
    let mut launcher = launcher
        .lock()
        .map_err(|_| "the launcher lock was poisoned".to_string())?;
    crate::supervise::stop_and_wait(&spec.runtime, spec.port, Duration::from_secs(30))
        .map_err(|e| format!("stopping it failed: {e:?}"))?;
    // The stop above already confirmed the previous native child (if any) is dead, so reaping it
    // here through the SAME launcher that spawned it is a wait, never a hang - and it is the only
    // safe way this process can collect a pid the next `pkill` is about to kill.
    launcher.reap_previous_native_child();
    if !companions.is_empty() {
        let stop_errs = crate::launch::stop_companions(companions);
        if !stop_errs.is_empty() {
            let detail = stop_errs
                .into_iter()
                .map(|(n, e)| format!("{n}: {e}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!("stopping companions failed: {detail}"));
        }
        crate::launch::start_companions(companions)
            .map_err(|e| format!("companions did not come back up: {e}"))?;
    }
    if let Err(e) = crate::launch::launch_default(&mut *launcher, spec) {
        if !companions.is_empty() {
            let _ = crate::launch::stop_companions(companions);
        }
        return Err(format!("it did not come back up: {e:?}"));
    }
    // REPLAY THE POST-BOOT COMMANDS, exactly as the initial launch ran them. For docker the stop
    // above was `docker rm -f`: any configuration those commands wrote into the container (an
    // admin-API-configured gateway's database - its channels, its quota) died with the writable
    // layer, and a gateway that comes back up unconfigured answers probes while serving nothing.
    // A failure here is the restart failing, not a softer state: a half-configured gateway is
    // worse than a down one, because every later metric would measure the missing configuration
    // and publish it as the gateway's own failure.
    for line in commands {
        if let Err(why) = crate::launch::run_line(line, Duration::from_secs(120)) {
            let _ =
                crate::supervise::stop_and_wait(&spec.runtime, spec.port, Duration::from_secs(15));
            if !companions.is_empty() {
                let _ = crate::launch::stop_companions(companions);
            }
            return Err(format!(
                "its post-boot configuration failed: {line}: {why}"
            ));
        }
    }
    Ok(())
}

pub fn load_window(
    cfg: &RunConfig,
    path: &str,
    body: &str,
    headers: &[(String, String)],
    concurrency: u32,
) -> Option<GenStats> {
    load_window_at(cfg, cfg.gateway_addr, path, body, headers, concurrency)
}

/// The same window, plus WHAT THE GATEWAY SPENT SERVING IT.
///
/// The counters are read from the gateway's process tree immediately before and after the window, so
/// the difference covers this window and nothing else. That ordering is the whole design: an absolute
/// `utime` carries the process's startup, its config parse and every earlier window, and charging
/// those to this window's requests would make CELL ORDER look like a gateway property - the first
/// cell measured would always look the most expensive.
///
/// The cost is `Absent`, never zero, whenever it cannot be taken: the pid may not resolve (the
/// gateway is not up, or the runtime hides it), `/proc` may not exist (a non-Linux host), or a
/// counter may go backwards (pid reuse - see `procsample::cost`). A gateway that we failed to
/// measure must never read as a gateway that used no CPU.
///
/// SAMPLING IS NOT FREE AND IS DELIBERATELY OUTSIDE THE WINDOW. Both reads walk `/proc` once, which
/// is the same scan the RSS sampler already performs on a timer; doing them before and after rather
/// than during means the observation cost cannot land inside the interval being measured.
pub fn load_window_costed(
    cfg: &RunConfig,
    path: &str,
    body: &str,
    headers: &[(String, String)],
    concurrency: u32,
) -> (
    Option<GenStats>,
    crate::procsample::WindowCost,
    crate::measurement::Measurement<f64>,
) {
    // The pinned-core utilisation is read from the SAME declaration taskset was given. An empty
    // spec (the `smoke` path, which drives a gateway this process never pinned) yields no cores and
    // therefore an absent utilisation - measuring some other process's cores and labelling the
    // result this gateway's would be worse than reporting nothing.
    let cores = crate::procsample::parse_cores(&cfg.gw_cores);
    let cpu_before = if cores.is_empty() {
        None
    } else {
        crate::procsample::cpu_busy_total(&crate::rss::RealProc, &cores)
    };
    let pids = crate::rss::root_pids(&cfg.runtime, &cfg.companion_runtimes);
    let before = match pids.value() {
        Some(ps) => crate::procsample::sample_live_many(ps),
        None => crate::measurement::Measurement::absent_because(
            crate::measurement::Absent::NotMeasured,
            "the gateway's root pid did not resolve, so its cost cannot be attributed to this window",
        ),
    };
    // THE CLOCK SPANS EXACTLY WHAT THE CPU DIFFERENCE SPANS: from the `before` read to the `after`
    // read. It used to start ahead of the core parse, the /proc/stat scan and the first process-tree
    // walk, and stop after `cost()` and a second /proc/stat scan - wall time with no gateway CPU
    // counted against it, which biased utilisation low by an amount that grew with the size of the
    // gateway's process tree and so differed by gateway.
    let started = std::time::Instant::now();
    let stats = load_window_at(cfg, cfg.gateway_addr, path, body, headers, concurrency);
    // Re-resolve rather than reuse `pids`: a gateway or companion is free to restart between the
    // two reads, and a second sample taken from a DIFFERENT process would be subtracted from the
    // first as though it were the same one. Re-resolving means a restart shows up as a backwards
    // counter, which `procsample::cost` already refuses as a harness error rather than publishing
    // a negative.
    let after = match crate::rss::root_pids(&cfg.runtime, &cfg.companion_runtimes).value() {
        Some(ps) => crate::procsample::sample_live_many(ps),
        None => crate::measurement::Measurement::absent_because(
            crate::measurement::Absent::NotMeasured,
            "the gateway's root pid did not resolve after the window",
        ),
    };
    let elapsed_s = started.elapsed().as_secs_f64();
    // Requests come from the window's OWN completed count, never from its published rate: the rate is
    // already a derived figure, and deriving cost from a derivation makes one number's error the
    // other's too.
    let requests = stats.as_ref().map(|s| s.ok).unwrap_or(0);
    let cost = crate::procsample::cost(&before, &after, requests, cfg.sweep_duration_s as f64);
    let cpu_after = if cores.is_empty() {
        None
    } else {
        crate::procsample::cpu_busy_total(&crate::rss::RealProc, &cores)
    };
    // UTILISATION IS DERIVED FROM THE GATEWAY OWN CPU, NOT FROM /proc/stat. It was the other way
    // round for exactly one field run, and tensorzero proved it wrong.
    //
    // /proc/stat per-CPU counters are TICK-SAMPLED; per-process utime/stime is accounted by the
    // scheduler at every context switch. Those disagree badly for a bursty workload. Measured on a
    // live box: tensorzero accumulated 66-255 jiffies in five seconds while its four pinned cores
    // reported 3-18 busy - a 14x to 41x undercount - because it serves ~380us requests that begin and
    // end between ticks. The tell was the denominator: total jiffies for those cores read 1741-1933
    // per five seconds instead of ~2000, and FELL as load rose.
    //
    // A continuously-busy gateway does not show this, which is why eleven of twelve passed the
    // cross-check and only the bursty one failed. The error is therefore not uniform and cannot be
    // corrected for - it is worst exactly where "is this gateway CPU-bound?" is most interesting.
    //
    // Wall time is MEASURED (above, around the two samples) rather than taken from
    // `sweep_duration_s`, which is the CONFIGURED length and not what elapsed.
    let util = match (cores.is_empty(), cost.cpu_us.copied()) {
        (true, _) => crate::measurement::Measurement::absent_because(
            crate::measurement::Absent::NotMeasured,
            "this run declares no gateway core pinning, so there is no core set whose utilisation could be attributed to the gateway",
        ),
        (false, None) => crate::measurement::Measurement::absent_because(
            crate::measurement::Absent::NotMeasured,
            "the gateway CPU for this window is absent, so its share of the pinned cores cannot be derived",
        ),
        (false, Some(cpu_us)) if elapsed_s > 0.0 => crate::measurement::Measurement::Measured(
            (cpu_us / 1_000_000.0) / (elapsed_s * cores.len() as f64),
        ),
        (false, Some(_)) => crate::measurement::Measurement::absent_because(
            crate::measurement::Absent::NotMeasured,
            "the window reported no elapsed time, so utilisation cannot be divided out",
        ),
    };
    // The tick-sampled reading is computed but NOT published as utilisation. Kept so the two can be
    // compared deliberately: where a gateway is continuously busy they agree, and a large gap is
    // itself the signal that the workload is bursty.
    let _tick_sampled = crate::procsample::utilisation(cpu_before, cpu_after);
    (stats, cost, util)
}

/// The same load window, driven at an EXPLICIT address rather than the gateway's.
///
/// The added-latency group's baseline leg has to put load on the mock directly, using the exact same
/// generator, pinning and windowing as every gateway-facing window - otherwise the two legs of a
/// difference would be two different measuring instruments and the gap between them would be partly
/// rig noise rather than purely what the gateway adds. `load_window` stays the common case (there is
/// no second address to thread through every existing call site), and is now a one-line call into
/// this.
///
/// `headers` IS NOT OPTIONAL AND IS NOT DERIVED HERE. The child used to hardcode
/// `authorization: Bearer dummy`, so every load window authenticated as a placeholder while the probe
/// beside it used the manifest's real credential in the right per-dialect shape. A gateway whose
/// declared auth was anything else passed its probe and then failed 100% of every window, and the
/// absence that reached the artifact blamed the search rather than naming a credential fault. Taking
/// the composed header list as an argument, from the same `headers_for` the probe uses, is what makes
/// that impossible to reintroduce by forgetting a field.
pub fn load_window_at(
    cfg: &RunConfig,
    addr: SocketAddr,
    path: &str,
    body: &str,
    headers: &[(String, String)],
    concurrency: u32,
) -> Option<GenStats> {
    {
        // Same reasoning as the spawn failure below: a rig that cannot find its own binary empties
        // every window of the run, so it must not do so in silence.
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                eprintln!(
                    "loadgen: could not resolve this binary's own path ({e}), so no load window can \
                     run at all - a rig fault, not the gateway's"
                );
                return None;
            }
        };
        let dur = cfg.sweep_duration_s.to_string();
        let conc = concurrency.to_string();
        let addr = addr.to_string();
        let mut cmd = match &cfg.load_cores {
            // taskset is how the rest of the harness pins, so the generator is pinned the same way.
            Some(cores) => {
                let mut c = std::process::Command::new("taskset");
                c.args(["-c", cores, exe.to_string_lossy().as_ref()]);
                c
            }
            None => std::process::Command::new(exe),
        };
        let out = cmd
            .args(["loadgen", &addr, path, &conc, &dur, body])
            // The credential rides in the ENVIRONMENT, not the argument list: a token on a command
            // line is visible in `ps` to every user on the box for the life of the window.
            .env(
                crate::loadgen::HEADERS_ENV,
                crate::loadgen::encode_headers(headers),
            )
            // PIPED, then forwarded below, so the last line can name why a child exited non-zero.
            .stderr(std::process::Stdio::piped())
            .output();
        // THE ONE FAILURE THAT KILLS EVERY WINDOW IN THE RUN WAS THE SILENT ONE.
        //
        // This was `.output().ok()?`, which discards the spawn/IO error entirely. If `taskset` is not
        // on PATH - a minimal container, any non-util-linux box - or this binary cannot be re-executed,
        // the child never runs and `None` travels up through every rung of every throughput and
        // sustained search for every cell. The artifact then reads
        // "no load window completed at c=X" and blames the search or the gateway for a missing binary
        // on the rig. Every neighbouring path already reports its cause (spawn_failed, rig_refused, the
        // HarnessError below, gen.rs's runtime-build failure); this one, uniquely, did not - and it is
        // the only one whose blast radius is the whole run rather than one window.
        let out = match out {
            Ok(out) => out,
            Err(e) => {
                eprintln!(
                    "loadgen: could not run the load generator ({e}) - this is a rig fault, not the \
                     gateway's, and it will empty every window of this run until it is fixed"
                );
                return None;
            }
        };
        // Forwarded whole: the child's own diagnostics belong in the run log exactly as before.
        {
            use std::io::Write as _;
            let _ = std::io::stderr().write_all(&out.stderr);
        }
        // A CHILD THAT EXITED NON-ZERO DID NOT FINISH ITS WINDOW (the generator exits 0 whenever it
        // prints a stats line; anything else is a usage error, a kill or an abort), so whatever it
        // left on stdout is not a window to score.
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let last = stderr
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("<no stderr>");
            eprintln!(
                "[load-window-evidence] load generator exited unsuccessfully ({}) at c={concurrency} \
                 on {path}; its last stderr line: {last}",
                out.status
            );
            return None;
        }
        let line = String::from_utf8_lossy(&out.stdout);
        let parsed = crate::loadgen::parse_ugen_line(line.trim());
        if let Some(u) = parsed.value() {
            log_load_window_evidence(&addr, path, body, concurrency, u);
        }
        // OUR OWN WIRE CONTRACT BREAKING IS NOT AN EMPTY WINDOW.
        //
        // `parse_ugen_line` classifies a stats line missing a required field, or carrying a
        // non-numeric one, as `HarnessError` with a detail naming the field and quoting the line -
        // and `.into_value()` erased both one call later. `None` then travels up through
        // `load_window`, `SweepProbe::probe` and the search until the cell publishes
        // `NotMeasured("no load window completed at c=X")`, the same message an idle or killed window
        // gets. The one piece of evidence that would tell an operator "this is the engine
        // disagreeing with its own loadgen child, not the gateway and not the rig" was generated and
        // then thrown away.
        //
        // Reported rather than threaded: the value still has to become `None` here, because there is
        // no window to report on, but the reason it is `None` now reaches stderr and the run log
        // instead of dying at this line.
        if let (Some(reason), detail) = (parsed.reason(), parsed.detail()) {
            eprintln!(
                "loadgen: the stats line from our own child could not be read ({reason}){} - this \
                 window is unmeasured because of a harness fault, not because the gateway or the rig \
                 did anything",
                detail.map(|d| format!(": {d}")).unwrap_or_default()
            );
        }
        parsed.into_value().map(gen_stats_from_child)
    }
}

/// The child's stats line, as the `GenStats` every caller reads.
///
/// Separate from `load_window_at` so the conversion - the only place the subprocess path decides
/// what a percentile is - can be tested without spawning a child.
fn gen_stats_from_child(u: crate::loadgen::UgenStats) -> GenStats {
    // A WINDOW THAT COMPLETED NOTHING HAS NO PERCENTILE. The child computes p50/p99 over its
    // successes only and prints 0 for an empty set, so passing that through published a collapsed
    // rung (every request failed) as `p99_us: 0` - an absence dressed as the best tail on the board.
    let percentile = |v: i64| (u.ok > 0).then_some(v.max(0) as u64);
    GenStats {
        ok: u.ok.max(0) as u64,
        fail: u.fail.max(0) as u64,
        // `u.rps` is f64 now (fractional below 1/s), so the comparison and the division are
        // both float. A sub-1/s window previously could not even reach here: it failed the i64
        // parse and the whole window was classified as a HarnessError.
        elapsed_s: if u.rps > 0.0 {
            u.ok as f64 / u.rps
        } else {
            0.0
        },
        latencies_us: Vec::new(),
        // FROM THE CHILD, not assumed. This was hardcoded `false`, so `if stats.spawn_failed` in
        // `SweepProbe::probe` - the check that stops the search when the OS refused a thread -
        // could never fire on the subprocess path, and a window that never ran at its stated
        // concurrency was read as an ordinary result of the gateway.
        spawn_failed: u.spawn_failed,
        rig_refused: u.rig_refused.max(0) as u64,
        budget_exceeded: u.budget_exceeded.max(0) as u64,
        // The subprocess never sends its raw samples back, only the percentiles it already
        // computed over them, so these are filled straight from the stats line rather than left
        // for a caller to (wrongly) derive from the now-empty `latencies_us` above.
        p50_us: percentile(u.p50_us),
        p99_us: percentile(u.p99_us),
    }
}

/// Log a request body ONCE per (lane, address, path, body): it is constant across every window of
/// a cell, so repeating it on each failing window only buried the evidence that does change.
fn log_request_once(lane: &str, addr: &str, path: &str, body: &str) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let key = format!("{lane}\0{addr}\0{path}\0{body}");
    let first = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key);
    if first {
        eprintln!(
            "[{lane}-request] {}",
            serde_json::json!({"address": addr, "path": path, "request_body": body})
        );
    }
}

/// DIAGNOSTICS ONLY: a window that failed, lost a lane, or completed nothing logs its counts and
/// the child's bounded failure samples. Reads the parsed line; never changes it.
fn log_load_window_evidence(
    addr: &str,
    path: &str,
    body: &str,
    concurrency: u32,
    u: &crate::loadgen::UgenStats,
) {
    if !(u.fail > 0 || u.spawn_failed || (u.ok == 0 && u.fail == 0)) {
        return;
    }
    log_request_once("load-window", addr, path, body);
    eprintln!(
        "[load-window-evidence] {}",
        serde_json::json!({
            "address": addr, "path": path, "concurrency": concurrency,
            "ok": u.ok, "fail": u.fail, "rig_refused": u.rig_refused,
            "budget_exceeded": u.budget_exceeded, "spawn_failed": u.spawn_failed,
            "failure_samples": u.failure_samples,
            "response_capture_scope": "first bytes available at failure (bounded); a body may not have arrived"
        })
    );
}

pub struct CellPerf {
    /// EVERY WINDOW THE CLIMB PROBED, in probe order. The whole of what this sweep produces.
    ///
    /// It used to carry four scalars beside these - `max_proxy` / `max_proxy_concurrency` and
    /// `sustained` / `sustained_concurrency` - which were this same set of windows summarised twice, once
    /// by a plateau search and once by a gate bisection. Both summaries are gone: `frontier.rs` reads the
    /// throughput answer at six declared tail-latency bounds off these rungs, so the sweep no longer
    /// decides anything and there is nothing left for a chosen ceiling to decide it with.
    ///
    /// `sustained_points` went with them. It existed to carry the bisection's extra windows as evidence
    /// for a number the bisection produced; there is no bisection and no such number, and these rungs are
    /// the evidence for every reading taken from them.
    pub points: Vec<crate::search::ProbedPoint>,
    /// Set when the RIG stopped the climb (a thread or connection it could not make, or a loadgen
    /// child with no readable stats line). `points` then holds every rung below that one, and the
    /// frontier read from them is a lower bound that names this cause and rung.
    pub interrupted: Option<SweepInterruption>,
}

/// One load window at ONE concurrency. A point measurement, not a search.
///
/// This exists because asking a PEAK SEARCH for a maximum over a range of one is a category error:
/// the rig-ceiling reference and the box-qualification observation both want "what does this do at
/// exactly c", not a search with room to find a turnover on either side.
///
/// A point measurement makes no turnover claim, so there is nothing for a flanking check to refuse.
pub fn measure_at(cfg: &RunConfig, id: &CellId, concurrency: u32) -> Measurement<f64> {
    let Ok(ing) = id.ingress.parse::<Dialect>() else {
        return Measurement::absent_because(
            Absent::Untestable,
            format!("unknown ingress dialect {}", id.ingress),
        );
    };
    let mut p = SweepProbe {
        cfg,
        path: path_for(cfg, ing, &id.egress),
        body: ing.body(&model_for(cfg, &id.egress)),
        headers: headers_for(cfg, ing, &id.egress),
        stop: None,
    };
    match p.probe(concurrency) {
        // The gate still applies: a window with failures is not a throughput reading, it is a window
        // the target could not serve cleanly.
        Some(s) if s.passed => Measurement::Measured(s.value),
        Some(_) => Measurement::absent_because(
            Absent::NotMeasured,
            format!("the window at c={concurrency} did not complete cleanly, so its rate is not a throughput reading"),
        ),
        None => Measurement::absent_because(
            Absent::NotMeasured,
            format!("no load window completed at c={concurrency}"),
        ),
    }
}

/// Find the gateway's throughput peak on one served cell, AND how much of it survives the 20ms gate.
///
/// ONE SWEEP, TWO ANSWERS. Users ask two questions about a gateway - "how much can it do?" and "how
/// much can it really do, at a latency I would accept?" - and those only mean anything side by side
/// if they describe the same gateway at the same moment. They used to be two searches: this one, and
/// a `bisect_ceiling` that ran three groups later, after `Memory` had cold-restarted the gateway and
/// driven minutes of load through it. Each number was a real measurement; the PAIR was a comparison
/// between two different states of the process, and on three cells of the 2026-07-28 run the
/// "sustained" figure landed above the "maximum" one by up to 7%.
pub fn sweep_cell(cfg: &RunConfig, id: &CellId, lo: u32, hi: u32) -> CellPerf {
    let Ok(ing) = id.ingress.parse::<Dialect>() else {
        // Nothing was probed, so there is no evidence to carry. The CELL's own `served` verdict says
        // why; a sweep with no rungs needs no separate reason of its own, and inventing one here would
        // be a second vocabulary for one fact.
        return CellPerf {
            points: Vec::new(),
            interrupted: None,
        };
    };
    let mut p = SweepProbe {
        cfg,
        path: path_for(cfg, ing, &id.egress),
        body: ing.body(&model_for(cfg, &id.egress)),
        headers: headers_for(cfg, ing, &id.egress),
        stop: None,
    };
    // No start argument: the climb always begins at the floor. A start derived from the range made the
    // ladder arbitrary and made a WIDER range open with a HIGHER first probe, which is how a 1..65536
    // run once began by asking for 32768 concurrent connections.
    //
    // NO GATE ARGUMENT EITHER, and that is the change. The climb used to be handed the 20ms predicate so
    // it would keep going past the throughput plateau until the gate broke - a union of two stopping
    // rules for two summaries. There is one rule now (stop when requests start failing) and no summary:
    // every rung comes back and `frontier.rs` reads whichever bound a caller asks for.
    let climb = search::climb_rungs_report(&mut p, lo, hi);
    // ONLY A REAL RIG STOP IS AN INTERRUPTION. The probe records why the window it could not run
    // failed; a gateway that answered nothing came back as a failed rung and never reaches here.
    let interrupted = climb.interrupted_at.map(|conc| {
        p.stop.take().unwrap_or_else(|| SweepInterruption {
            conc,
            reason: Absent::NotMeasured,
            cause: "the window could not be run (no cause recorded)".to_string(),
        })
    });
    if let Some(i) = &interrupted {
        eprintln!(
            "sweep: {id} interrupted by the rig at c={}: {}; keeping the {} window(s) below it as a \
             lower-bound frontier",
            i.conc,
            i.cause,
            climb.points.len()
        );
    }
    CellPerf {
        points: climb.points,
        interrupted,
    }
}

/// Ceiling for the sustained-throughput gate. README's own definition: "highest sustained
/// requests/sec with p99 under [a latency ceiling]". Named for the artifact field it feeds
/// (`rps_sustained_20ms`) so the constant and the number it produces cannot drift apart in a later
/// edit that changes one without the other.
pub const SUSTAINED_P99_CEILING_US: u64 = 20_000;

/// The error-rate half of the same gate. README: "...and a <0.1% error rate". Not the throughput
/// sweep's own all-or-nothing clean-window bar (`fail == 0`, see `SweepProbe`): the sustained search
/// exists specifically to find where a gateway starts to strain, and demanding zero failures would
/// make a single dropped connection at an otherwise-healthy concurrency fail the WHOLE rung the same
/// way it fails a peak rung, collapsing "occasionally drops one connection in ten thousand" and
/// "cannot serve this concurrency at all" into the same verdict. The README's own number is the bar.
pub const SUSTAINED_MAX_FAIL_RATIO: f64 = 0.001;

/// How many times the sustained ceiling may step down when it fails confirmation.
///
/// Each step halves the concurrency, so this bounds the walk at a few doublings below the
/// bisection's answer - far enough to find a rung that genuinely holds, short enough that a cell
/// cannot spend its whole budget here.
/// Rungs at or below this drive too few sockets for draining to matter, and pausing after them is
/// pure schedule cost across a field sweep.
const STREAM_SETTLE_FREE_BELOW: u32 = 512;
/// One second of drain per 1,000 concurrent streams the last window drove.
const STREAM_SETTLE_MS_PER_1K: u64 = 1_000;
/// The backstop, and it is ONE TIME_WAIT GENERATION rather than a round number.
///
/// This was 10s, "deliberately shorter than TIME_WAIT" on the theory that the queues and descriptor
/// table drain in far less. The board disagreed: cells that had carried c=4,096 still failed at
/// c=4,107..4,193 after their 4-5s, and TIME_WAIT is exactly the residue `HostState` names as "the
/// one that takes tens of seconds to clear". Since the wait now ends on the OBSERVED counter, this
/// bounds only the pathological case - and 60s is the longest a closed socket can physically need.
/// Past it the host is not draining, it is broken, which is a finding rather than a longer wait.
const STREAM_SETTLE_MAX_MS: u64 = 60_000;
/// How often the drain condition is re-read. A /proc/net/sockstat read is one small file; 50ms keeps
/// the wait tight on the small rungs (where it now costs milliseconds instead of seconds) without
/// making the poll itself measurable.
const STREAM_SETTLE_POLL_MS: u64 = 50;
/// How far above this cell's own starting TIME_WAIT count still counts as drained.
///
/// A bench box is never perfectly idle: the mock and the load generator hold their own sockets, and
/// the gateway keeps a pool. Demanding an exact return to baseline would time out on every window
/// and turn the backstop into the schedule. The tolerance is a multiple of the count the cell STARTED
/// at, so it scales with whatever that particular box considers quiet rather than being a number
/// chosen here.
const STREAM_SETTLE_TW_TOLERANCE: u64 = 2;

thread_local! {
    /// The TIME_WAIT count this cell began with, times the tolerance: the level `settle_after_streams`
    /// waits to come back down to.
    ///
    /// PER CELL, NOT PER PROCESS. A run measures 36 cells back to back and the box's quiet level
    /// drifts across them (a gateway restarts, a previous cell's pool ages out). Sampling once at
    /// startup would have every later cell waiting on a number taken before any of them ran.
    /// `None` on a host with no /proc/net/sockstat, which is what makes the caller fall back to the
    /// clock instead of waiting on a signal that will never arrive.
    static STREAM_SETTLE_TW_BASELINE: std::cell::RefCell<Option<u64>> =
        const { std::cell::RefCell::new(None) };
}

/// Record what "quiet" means for the cell about to be measured. Called once, before its ladder.
pub fn arm_stream_settle_baseline() {
    let tw = HostState::sample()
        .tw
        .map(|t| t * STREAM_SETTLE_TW_TOLERANCE + 64);
    STREAM_SETTLE_TW_BASELINE.with(|b| *b.borrow_mut() = tw);
}
const MAX_CEILING_STEPDOWNS: usize = 4;

/// WHY the sustained-stream search ended without a ceiling.
///
/// It exists because the absence used to be described by one hardcoded sentence no matter how the
/// search ended, and the five endings are not the same fact - one of them is OURS. Publishing "the
/// gateway did not hold the gate" for a window the RIG failed to take is the attribution error this
/// whole board is built to avoid, and it is invisible: the sentence reads like a measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamStop {
    /// The rig could not complete its windows at this concurrency. Never the gateway's result.
    RigRanShort { measured: usize, wanted: usize },
    /// Halving reached the floor of the searched range without finding a rung that holds.
    FloorReached { last: u32 },
    /// A stepped-down rung failed the gate on its very first window.
    SteppedRungFailed { at: u32 },
    /// The window could not be taken at all at this concurrency.
    WindowUnavailable { at: u32 },
    /// The step-down budget was genuinely spent without finding a rung that holds.
    BudgetExhausted,
    /// A previously clean rung still failed after settling and (where the harness owns the
    /// process) restarting the gateway. This does not identify the cause: gateway state, upstream
    /// behaviour and host residue all remain possible, so it is not filed as either side's fault.
    ReconfirmationUnresolved { at: u32, proven: u32 },
    /// The gateway stopped serving after an overload and did not come back on its own. THIS ONE IS
    /// ABOUT THE GATEWAY, and it is a finding rather than a gap: aisix passed every rung to c=8,192,
    /// was pushed to c=16,384, and then failed seventeen consecutive windows including c=4,096 which
    /// it had just carried cleanly. A ceiling cannot be measured on a process that never recovers,
    /// but "it does not recover" is exactly what a reader wants to know, so it is published as the
    /// reason instead of an unexplained absence.
    ///
    /// `restart_cleared` records whether a restart brought it back - which is the difference between
    /// "wedged until restarted" and "wedged and stayed wedged", and the two are not the same claim.
    GatewayDidNotRecover {
        at: u32,
        proven: u32,
        restart_cleared: bool,
    },
    /// The restart that would have separated "the rig is dirty" from "the gateway is wedged" itself
    /// FAILED. Ours: the harness could not put the process back, so nothing about the gateway was
    /// learned here. A failed reconfirmation alone does not establish which component caused it.
    RestartFailed { at: u32, proven: u32 },
}

impl StreamStop {
    /// May the search fall back to confirming the cell's own proven-clean floor?
    ///
    /// ONLY WHERE THE HOST IS NOT THE SUSPECT. The floor fallback re-measures a rung on the same box
    /// that just failed several, so it is only meaningful when the failures were the gateway's or the
    /// budget's. `RigRanShort` and `WindowUnavailable` say the instrument is the variable, and
    /// `ReconfirmationUnresolved` leaves the host a live suspect, and a number taken on a host we have just accused would be exactly the
    /// attribution error the rest of this enum exists to prevent - with the flattering sign, because
    /// it would publish a figure where honesty published none. `RestartFailed` is excluded for the
    /// same reason: the harness could not even put the process back.
    ///
    /// `GatewayDidNotRecover` is excluded for the opposite reason: the process serving the fallback
    /// window is not the process the sweep measured, so whatever it carries is not this cell's
    /// ceiling. "It does not recover" is the finding, and it must not be overwritten by a number.
    fn floor_fallback_ok(self) -> bool {
        matches!(
            self,
            StreamStop::BudgetExhausted
                | StreamStop::FloorReached { .. }
                | StreamStop::SteppedRungFailed { .. }
        )
    }

    /// A rig failure is a `HarnessError`; everything else is a measurement that did not resolve.
    /// Filing our own shortfall under `NotMeasured` would put it among the gateway's results.
    fn absent_kind(self) -> Absent {
        match self {
            StreamStop::RigRanShort { .. }
            | StreamStop::WindowUnavailable { .. }
            | StreamStop::RestartFailed { .. } => Absent::HarnessError,
            // A gateway that does not recover from overload is the GATEWAY's result, so it must not
            // be filed under our own faults - that would be the attribution error in reverse.
            //
            // Listed rather than caught by a wildcard: a new ending must be classified on purpose,
            // or a rig fault added later compiles silently into the gateway's results.
            StreamStop::GatewayDidNotRecover { .. }
            // Cause unresolved: neither proven ours nor proven the gateway's, so it is a measurement
            // that did not resolve rather than a harness fault.
            | StreamStop::ReconfirmationUnresolved { .. }
            | StreamStop::FloorReached { .. }
            | StreamStop::SteppedRungFailed { .. }
            | StreamStop::BudgetExhausted => Absent::NotMeasured,
        }
    }

    fn describe(self, proved: u32, budget: usize) -> String {
        match self {
            StreamStop::RigRanShort { measured, wanted } => format!(
                "the bisection proved c={proved}, but re-measurement completed only {measured} of \
                 {wanted} windows - the RIG ran short, not the gateway, so no ceiling is published \
                 rather than one walked down on our own missing windows"
            ),
            StreamStop::FloorReached { last } => format!(
                "the bisection proved c={proved}, but it did not hold on re-measurement and halving \
                 reached the bottom of the searched range at c={last} without finding a concurrency \
                 that did"
            ),
            StreamStop::SteppedRungFailed { at } => format!(
                "the bisection proved c={proved}, but it did not hold on re-measurement and the \
                 stepped-down rung at c={at} failed the stream gate on its first window"
            ),
            StreamStop::WindowUnavailable { at } => format!(
                "the bisection proved c={proved}, but re-measurement could not take a window at all \
                 at c={at} - a rig failure, so nothing is published about the gateway here"
            ),
            StreamStop::ReconfirmationUnresolved { at, proven } => format!(
                "the bisection proved c={proved}, but re-measurement failed at c={at} - a concurrency \
                 this cell had already carried cleanly up to c={proven}. Settling (and a gateway \
                 restart, where the harness owns the process) did not restore the earlier result. \
                 The gateway-versus-rig cause is unresolved; no sustained ceiling is established by \
                 these inconsistent windows"
            ),
            StreamStop::GatewayDidNotRecover { at, proven, restart_cleared } => format!(
                "the gateway stopped serving after being pushed past c={proven} and did not recover: \
                 c={at} failed repeatedly although this cell had already carried it cleanly{}. No \
                 sustained ceiling is published because a ceiling cannot be measured on a process \
                 that is no longer serving - but that it does not recover is itself the finding",
                if restart_cleared {
                    ", and it served again only after the harness restarted it"
                } else {
                    ", and a restart did not bring it back either"
                }
            ),
            StreamStop::RestartFailed { at, proven } => format!(
                "the bisection proved c={proved}, but re-measurement failed at c={at} although this \
                 cell had already carried c={proven}, and the restart that would have told the rig \
                 apart from the gateway failed - a harness fault, so nothing is published about the \
                 gateway here"
            ),
            StreamStop::BudgetExhausted => format!(
                "the bisection proved c={proved}, but that concurrency did not hold the stream gate \
                 on re-measurement and stepping down found none that did within {budget} attempts"
            ),
        }
    }
}

/// One rung as the sustained-throughput GATE saw it, carrying the p99 and fail count behind its
/// pass/fail verdict.
///
/// Distinct from `search::ProbedPoint` because the two answer different questions about the same
/// window: the point says what the SEARCH made of it, this says what the GATE made of it. They now
/// describe the same windows - which is the whole change - but a reader comparing
/// `sweep_max_proxy` to `sweep_sustained_20ms` is comparing two readings of one sweep, and
/// collapsing them into one type would hide that there were ever two verdicts to reconcile.
#[derive(Debug, Clone, PartialEq)]
pub struct SustainedPoint {
    pub concurrency: u32,
    pub passed: bool,
    pub rps: f64,
    pub p99_us: Option<u64>,
    /// Failed requests in the window behind this rung, or `None` when no window carried a reading.
    ///
    /// `Option`, not `i64`, and that is the whole point: this was a bare `i64` whose only value for
    /// "no window reported" was 0, and `metric.rs` mapped it to `Measurement::Measured(0)`
    /// unconditionally - so a rung nothing was ever read from published `fail: 0` in
    /// `sweep_sustained_20ms`, a fabricated zero that reads as "it served this rate losing nothing".
    /// The board's central rule is that an absent measurement publishes null with a reason and is
    /// never substituted by a number; the type had no way to obey it.
    pub fail: Option<i64>,
}

/// Whether one window satisfies the sustained-throughput gate: p99 under the latency ceiling AND
/// the error rate under the README's bar.
///
/// A free function rather than logic inlined into a probe, so the gate's pass/fail boundary - the one
/// piece of judgement this whole metric turns on - can be unit-tested directly against fixed numbers.
/// A probe's own `probe()` drives a real subprocess load window and cannot be exercised that way in
/// this crate's unit tests (see `tests/end_to_end.rs`'s own note on why: under `cargo test` the
/// current exe is the test binary, not `otb`).
///
/// NOTHING IN THE MEASUREMENT PATH CALLS THIS ANY MORE. The sustained-throughput scalar it gated was
/// retired when the frontier replaced it (`record.rs`, `metric.rs`), and the only callers left are
/// this file's own unit tests. It is kept because the tests pin the README's stated bar - p99 under
/// the ceiling AND under 0.1% errors - and that bar is still the definition the frontier's
/// `served_cleanly` descends from; deleting it would delete the only executable statement of it.
///
/// Two claims were removed from this comment rather than left to mislead: it said the gate "is now
/// applied to the SAME windows the throughput sweep took, via `sustained_gate`" - there is no
/// `sustained_gate` function anywhere in the crate, and this one has no production caller - and it
/// cited `rigbound::is_rig_bound` as a live example, which was itself deleted (see `rigbound.rs`'s
/// own header). A doc comment describing an integration that does not exist sends the next reader
/// looking for code that was removed.
pub fn sustained_gate_passes(p99_us: Option<u64>, ok: u64, fail: u64) -> bool {
    let total = ok + fail;
    let fail_ratio = if total == 0 {
        1.0
    } else {
        fail as f64 / total as f64
    };
    // No p99 reading counts as failing the latency half of the gate: the ceiling is a claim about
    // latency, and a rung with no latency reading has not earned it.
    let p99_ok = p99_us.is_some_and(|p| p < SUSTAINED_P99_CEILING_US);
    p99_ok && fail_ratio < SUSTAINED_MAX_FAIL_RATIO
}

/// How many content frames the MOCK sends per stream, read from the variable the mock reads.
///
/// NOT `STREAM_FRAME_BUDGET`, and the difference is the point. That constant is how many frames the RIG
/// ASKS FOR - our own choice, legitimately a constant. This is how many the mock actually SENDS, which
/// is the mock's configuration and must be read from it. They coincide at 64 today, which is exactly why
/// nothing noticed the engine mirroring the mock's default instead of reading it: set
/// MOCK_STREAM_CHUNKS=128 and the mock sends 128 while the engine still believes 64, silently.
///
/// It matters now because the ceiling below is DERIVED from it. A frame count mirrored rather than read
/// would make that ceiling wrong by exactly the ratio of the two, and a derived bound built on a magic
/// number is still a magic number.
pub fn mock_stream_chunks() -> u32 {
    std::env::var("MOCK_STREAM_CHUNKS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        // Same reason `stream_pacing_interval_ms` rejects 0: the mock floors this at 1 (`chunks.max(1)`),
        // so a 0 here would describe a stream neither side produces.
        .filter(|v| *v > 0)
        .unwrap_or(64)
}

/// THE MOST FRAMES A SECOND THE MOCK CAN PHYSICALLY EMIT at this concurrency. Arithmetic, not a
/// measurement - we own the mock, so its ceiling is known rather than probed.
///
/// This replaces a MEASURED direct-to-mock reference, and the bench box's own core partitioning is why.
/// The two legs do not get the same machine:
///
///   through the gateway   the loadgen reads c streams from the gateway, and the GATEWAY drives c
///                         streams to the mock on its own cores - three core sets engaged.
///   direct to the mock    the loadgen BOTH drives and reads c streams on its cores; the gateway's sit
///                         idle - two core sets.
///
/// Removing the hop does not make the path leaner, it moves the driving half onto the already-busiest
/// component. So the direct leg is systematically SLOWER than the path it was meant to bound, and that
/// is structural rather than a fault - the partitioning is exactly right for comparing gateways.
///
/// Measured on the 2026-07-29 box at c=1024: the direct leg took 2.53-3.37s per window where this
/// arithmetic says 1.26s, delivering every frame with zero stalls - 38-50% of what the mock can emit.
/// The gateway leg reached 83%. NEITHER exceeded the real ceiling; the gateway only exceeded the weak
/// measurement of it, by 1.67x, and a chosen 1.5x factor discarded it for that. Seven gateway/metric
/// pairs on that board published nothing for the same reason.
///
/// The mock cannot emit frames faster than it sleeps, and both terms are declared: `mock_stream_chunks`
/// frames per stream, `stream_pacing_interval_ms` between them. It sleeps before every delta except the
/// first, so a stream lasts `(chunks - 1) * interval` and carries `chunks` frames. Nothing is chosen.
pub fn mock_frame_ceiling_fps(concurrency: u32) -> f64 {
    let chunks = f64::from(mock_stream_chunks());
    let interval_s = stream_pacing_interval_ms() as f64 / 1000.0;
    let per_stream_s = (chunks - 1.0).max(1.0) * interval_s;
    if per_stream_s <= 0.0 || concurrency == 0 {
        return 0.0;
    }
    f64::from(concurrency) * chunks / per_stream_s
}

/// The mock's own delta interval, READ FROM THE VARIABLE THE MOCK READS.
///
/// Named here rather than inlined at the one comparison because this and `STREAM_STALL_MULTIPLIER`
/// together ARE the gate's definition - the README states it as "no stream stalls past 10x the mock's
/// pacing interval", and a reader who wants to know what "stalled" means on this board should find
/// one place that says so.
///
/// An older paragraph here claimed the interval was "a boot-time environment knob the engine cannot
/// observe over the wire, so this is a documented coupling rather than a derived value". The function
/// below reads that exact variable, so the claim was the direct opposite of the code beneath it, and
/// it also cited the README's threshold as 2x when both the README and `STREAM_STALL_MULTIPLIER` say
/// 10x. A reader cross-checking either statement would have concluded the wrong thing about which
/// side was stale.
///
/// This was a `20` hardcoded here to match `MOCK_STREAM_INTERVAL_MS`'s default over in the mock, with
/// a comment calling it a documented coupling. It is the same two-places-one-truth shape as the two
/// hand-rolled ladders: set the mock to a different pace and the engine keeps measuring stalls
/// against a cadence nothing is producing, silently, with every streaming rung judged by the wrong
/// bound. A "documented" coupling is one that is right until someone uses the knob.
///
/// So both sides now read the same variable and the default matches the mock's own. Nothing in the
/// field sets it today, which is exactly why the divergence would not have been noticed.
pub fn stream_pacing_interval_ms() -> u64 {
    std::env::var("MOCK_STREAM_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        // A PACE OF ZERO IS NOT A PACE. A parsed 0 drove `stall_bound_us()` to 0, which makes EVERY
        // inter-frame gap - including a gap of nothing - count as a stall, so both stream metrics fail
        // on every rung of every cell and the board reads it as the gateway going quiet. The mock
        // refuses 0 too (`chunks.max(1)` and a sleep it never takes), so the two sides would not even
        // agree about what zero meant. Rejected in favour of the default, which is what an unset
        // variable already gets.
        .filter(|v| *v > 0)
        .unwrap_or(20)
}
/// The stall bound as a multiple of the mock's pacing interval: a gap past this is a stream that
/// WENT QUIET, not one that wobbled off the mock's clock.
///
/// It was 2, and 2x a 20ms pace is a 40ms budget - a bar that mostly measured whether the gateway
/// could keep to the mock's own clock under concurrency, which is the added_gap percentiles' job
/// (they quantify pacing fidelity to the microsecond, per leg, and publish it). On the 2026-07-28
/// board that budget failed nearly every gateway at every rung (streams_sustained on 6 of 16 served
/// cells, cpu_fps on 1), so the search returned absence across the board and the metric measured
/// nothing at all. This metric's question is DELIVERY: every expected frame arrives
/// (`STREAM_MIN_DELIVERY_RATIO = 1.0`, deliberate, unchanged) and no lane goes quiet mid-stream.
/// 10x the pace (200ms at the default 20ms) is a bound a reader would recognise as "the stream
/// stalled", while scheduler jitter and GC pauses well past the mock's clock stay the gap metric's
/// finding rather than this gate's.
pub const STREAM_STALL_MULTIPLIER: u64 = 10;

/// Fraction of expected frames that must arrive, and the share of streams that may fail, for a
/// concurrency to hold the streams-sustained gate.
///
/// EVERY FRAME. A proxy that drops a frame has dropped a user's token, and there is no concurrency
/// at which that is the gateway succeeding - so the sustained ceiling is the last rung before
/// anything is lost, which is exactly the number this metric is for. It was 0.999, which sounds
/// tight and is not: at c=256 and a 64-frame budget it waves through 16 lost frames per window, and
/// the loss it admits is invisible in the published rate.
///
/// The bound stays reachable because the rungs below the gateway's limit really are perfect: 1169 of
/// the 1314 passing rungs in the 2026-07-28 field run delivered every expected frame. The 145 that
/// did not are the point - they are where a gateway started losing tokens, and the gate now stops
/// there instead of climbing past it.
pub const STREAM_MIN_DELIVERY_RATIO: f64 = 1.0;
pub const STREAM_MAX_ERROR_RATIO: f64 = 0.001;

/// What one window of `concurrency` concurrent streams did.
///
/// Counts rather than rates, plus the wall clock, so every published number below is derived here
/// once from the same window. Splitting "how many frames" from "how long" across two windows is the
/// two-populations defect `metric.rs`'s module doc names.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamWindow {
    /// How many lanes ended with each HTTP status (lanes that never got a status are not counted).
    /// Diagnostics: no verdict reads it.
    pub http_status_counts: std::collections::BTreeMap<u16, u64>,
    pub concurrency: u32,
    /// Streams opened, and of those, the ones that never became a readable event stream at all
    /// (no connection, a non-2xx, a malformed head, or a peer that answered with something that is
    /// not an event stream). A stream that opened and then delivered short is NOT an error: it is a
    /// delivery shortfall, and the two are separate halves of the README's gate.
    pub streams: u64,
    pub errored: u64,
    /// `errored`, split by ATTRIBUTION. Always sums to `errored`.
    pub error_kinds: StreamErrorKinds,
    /// The host's socket/descriptor state sampled just BEFORE this window opened its connections.
    pub host_before: HostState,
    /// EVERY SSE event dispatched, across every lane. What `fps` is computed from, and what anything
    /// asking "did this stream at all" wants.
    ///
    /// MAY EXCEED `expected_frames`, and that is not a surplus of tokens. Each lane reads until its
    /// CONTENT budget is delivered (`http::SseBudget::Content`), so a gateway that inserts pings or
    /// re-frames a translated stream spends more events than the mock's own layout would - which is
    /// precisely the case the event-budgeted read used to publish as a delivery shortfall.
    /// `expected_frames` stays the mock-shaped budget, because what it answers ("did it stream at
    /// all", and the scale fps is read against) is unchanged by the gateway's framing style.
    pub frames: u64,
    pub expected_frames: u64,
    /// Of `frames`, the ones that carried MODEL OUTPUT, as the request's own dialect classifies them
    /// (`ingress::Dialect::sse_event_is_content`), and the most a full budget could have carried.
    ///
    /// Ledger RIG-11, and the reason there are two pairs of counts here rather than one. The delivery
    /// gate is the one number that must not count scaffolding: openai spends 3 events on framing and
    /// anthropic 5, so a lane could satisfy 1 (openai) or 2 (anthropic) frames of its budget before
    /// a single token arrived, and the two dialects differed from each other by exactly two on a
    /// ratio that is compared against a fixed bound of 1.0. `frames`/`expected_frames` are kept
    /// beside them unchanged, because fps and "did it stream" legitimately want every event.
    pub content_frames: u64,
    pub expected_content_frames: u64,
    /// Inter-frame gaps that exceeded the stall bound, summed across every lane.
    pub stalls: u64,
    pub elapsed_s: f64,
}

impl StreamWindow {
    /// Frames per second carried by the whole window. Zero elapsed is 0.0 rather than an infinity: a
    /// window with no measurable duration measured nothing, and an infinity would win every peak
    /// search it appeared in.
    pub fn fps(&self) -> f64 {
        if self.elapsed_s <= 0.0 {
            return 0.0;
        }
        self.frames as f64 / self.elapsed_s
    }

    /// The share of expected MODEL OUTPUT that arrived - the numerator counts content frames, not
    /// every SSE event.
    ///
    /// This used to be `frames / expected_frames`, which credited a lane for `message_start` and
    /// `content_block_start` exactly as it credited it for a token. Against a bound of 1.0 that is
    /// not a rounding difference: it is 1 (openai) or 2 (anthropic) frames of every lane's budget
    /// satisfied by scaffolding, and a two-frame constant offset BETWEEN the two dialects on a
    /// number the board compares across them.
    pub fn delivery_ratio(&self) -> f64 {
        if self.expected_content_frames == 0 {
            return 0.0;
        }
        self.content_frames as f64 / self.expected_content_frames as f64
    }

    pub fn error_ratio(&self) -> f64 {
        if self.streams == 0 {
            return 1.0;
        }
        self.errored as f64 / self.streams as f64
    }

    /// Why THIS ENGINE is at fault for the numbers in this window, if it is. `None` when the counts are
    /// arithmetically possible - which is not the same as the gateway having done well.
    ///
    /// A NUMBER THAT CANNOT HAPPEN IS OUR BUG, NEVER THE GATEWAY'S. That is the whole reason this
    /// exists, and it is the half of the old rig-ceiling comparison that was worth keeping. The other
    /// half - deciding that a legitimately fast gateway was "rig-bound" and withholding its number -
    /// is gone; see `rigbound.rs`. What survives is the case where the observation is not a
    /// measurement of anything: there is no gateway behaviour that produces it, so attributing it to
    /// the gateway (or to our rig's capacity) would publish a defect of ours as a finding about theirs.
    /// `Absent::HarnessError` is the only honest label, and `measurement.rs` already states that it and
    /// `RigLimited` must never be swapped.
    ///
    /// EXACT, WITH NO FACTOR AND NO TOLERANCE. Every clause below is arithmetic over counts this rig
    /// took itself, so there is nothing to tune and nothing to get wrong by a few percent:
    ///
    /// - Content frames above the expected content budget. The mock emits a DECLARED number of content
    ///   deltas per stream and `expected_content_frames` accumulates exactly that budget per surviving
    ///   lane, so counting more model output than the mock could have produced means we counted wrong.
    ///   Confirmed against the field data before relying on it: every instrumented window on the
    ///   2026-07-29 box delivered content exactly at budget (`content=64512/64512`, 24 of 24), never
    ///   above, and 1169 of the 1314 passing rungs on the 2026-07-28 board sat at exactly 1.0.
    /// - A non-finite or negative rate. `fps` divides counts by a wall clock; either is a broken clock
    ///   or a broken counter, and an infinity would win every peak search it appeared in.
    ///
    /// DELIBERATELY NOT CHECKED: `frames` above `expected_frames`. That one is legal and happens - a
    /// gateway that inserts pings or re-frames a translated stream spends more SSE events than the
    /// mock's own layout would, which is why the delivery gate counts content frames rather than
    /// events (Ledger RIG-11). Bounding the event count would fail honest gateways for their framing
    /// style, so the exact bound is available on content and only on content.
    pub fn engine_fault(&self) -> Option<String> {
        if self.content_frames > self.expected_content_frames {
            return Some(format!(
                "counted {} content frames where the mock's own budget for {} stream(s) is {} - a \
                 gateway cannot invent model output, so this rig counted wrong",
                self.content_frames, self.streams, self.expected_content_frames
            ));
        }
        let fps = self.fps();
        if !fps.is_finite() || fps < 0.0 {
            return Some(format!(
                "{} frames over {:.6}s yields {fps} frames/sec, which is not a rate - the window's \
                 clock or its counter is wrong",
                self.frames, self.elapsed_s
            ));
        }
        None
    }
}

/// Whether one window holds the README's streams-sustained gate: EVERY expected content frame
/// arrived, no lane stalled past `STREAM_STALL_MULTIPLIER` times the mock's pace, and almost no
/// stream failed outright.
///
/// A free function over plain counts, like `sustained_gate_passes`, so the one piece of judgement the
/// whole search turns on can be pinned directly against fixed numbers rather than only through a
/// window that needs a live mock behind it.
pub fn streams_gate_passes(w: &StreamWindow) -> bool {
    streams_gate_verdict(w).is_none()
}

/// WHY one window failed the gate, or `None` when it held. The clause that tripped is named with the
/// counts that tripped it, so a rung that fails publishes evidence a reader can weigh instead of a
/// bare `passed: false` - "a gateway failing at every rung must publish a reason, never a bare
/// absence" is the defect class this exists for.
pub fn streams_gate_verdict(w: &StreamWindow) -> Option<String> {
    // A window that opened no stream, or expected no frame, has not PASSED anything - it measured
    // nothing, and a ratio computed from zero must never read as a clean window by accident of
    // floating-point division.
    if w.streams == 0 {
        return Some("the window opened no stream, so it measured nothing".to_string());
    }
    // Expected CONTENT frames, because that is the denominator the delivery clause below divides by.
    // A dialect whose whole budget is prelude expects no tokens at all, and a ratio computed from
    // zero must never read as a clean window by accident of floating-point division.
    if w.expected_content_frames == 0 {
        return Some(format!(
            "the window opened {} stream(s) but expected no content frames, so it measured nothing",
            w.streams
        ));
    }
    let mut why = Vec::new();
    if w.delivery_ratio() < STREAM_MIN_DELIVERY_RATIO {
        // Content frames on BOTH sides of the "of", and said in words, because the raw event count
        // beside it is larger and a reader comparing the two would otherwise think frames went
        // missing that never carried a token in the first place.
        why.push(format!(
            "delivered {} of {} expected content frames ({} SSE events in total)",
            w.content_frames, w.expected_content_frames, w.frames
        ));
    }
    if w.stalls > 0 {
        why.push(format!(
            "{} inter-frame gap(s) past the {}ms stall bound",
            w.stalls,
            stall_bound_us() / 1000
        ));
    }
    if w.error_ratio() >= STREAM_MAX_ERROR_RATIO {
        why.push(format!("{} of {} streams errored", w.errored, w.streams));
    }
    if why.is_empty() {
        None
    } else {
        Some(why.join("; "))
    }
}

/// The stall bound in microseconds: `STREAM_STALL_MULTIPLIER` times the mock's own delta pacing.
fn stall_bound_us() -> u64 {
    stream_pacing_interval_ms() * STREAM_STALL_MULTIPLIER * 1_000
}

/// How many gaps in one lane's frame arrivals exceeded the stall bound.
///
/// GAPS, not the first frame's offset: time to first token is a latency the `Streaming` group already
/// publishes as a difference, and charging it here would make every stream stall on a gateway that is
/// merely slow to start rather than one that goes quiet mid-stream, which is what the README's rule
/// is about.
fn stalls_in(offsets: &[u64]) -> u64 {
    offsets
        .windows(2)
        .filter(|w| w[1].saturating_sub(w[0]) > stall_bound_us())
        .count() as u64
}

/// Whether one lane's outcome is a stream that never existed, as opposed to one that ran short.
///
/// ZERO FRAMES IS AN ERROR, NOT A SHORTFALL, and that is the case worth stating: the README's own
/// rule is that "a gateway that answers 200 but buffers the stream (never frames)" is recorded as not
/// having streamed. Such a peer answers a perfectly valid 200 and simply never sends an event, so
/// every other signal here reads clean; folding it into the delivery ratio instead would let a
/// gateway that streams NOTHING be averaged away against lanes that did, and at high concurrency a
/// handful of buffering lanes would vanish entirely.
/// WHAT THE HOST LOOKED LIKE WHEN A WINDOW RAN.
///
/// A rung that fails at a concurrency the same cell already carried cleanly is either the gateway
/// changing its mind or the host not having recovered, and no amount of staring at pass/fail can
/// tell those apart. These are the counters that separate them, sampled immediately before the
/// window opens its connections:
///
///   * `tw` - sockets in TIME_WAIT across the box (`/proc/net/sockstat`). The residue a previous
///     window leaves behind, and the one that takes tens of seconds to clear.
///   * `tcp_inuse` / `tcp_alloc` - live and allocated TCP sockets, so a leak shows as a floor that
///     never returns rather than a spike that does.
///   * `fds` - open descriptors in THIS process (`/proc/self/fd`), which is where a loadgen holding
///     a reader per stream would show up.
///
/// All absent on a non-Linux host, which is honest rather than zero: a zero here would read as
/// "the box was clean" on a machine that simply cannot answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostState {
    pub tw: Option<u64>,
    pub tcp_inuse: Option<u64>,
    pub tcp_alloc: Option<u64>,
    pub fds: Option<u64>,
}

impl HostState {
    pub fn sample() -> Self {
        let sockstat = std::fs::read_to_string("/proc/net/sockstat").unwrap_or_default();
        // "TCP: inuse 5 orphan 0 tw 12 alloc 20 mem 2" - read by NAME, never by position: the field
        // set differs across kernels and a positional read would silently return someone else's
        // number rather than nothing.
        let field = |name: &str| -> Option<u64> {
            let line = sockstat.lines().find(|l| l.starts_with("TCP:"))?;
            let mut it = line.split_whitespace();
            while let Some(tok) = it.next() {
                if tok == name {
                    return it.next().and_then(|v| v.parse().ok());
                }
            }
            None
        };
        Self {
            tw: field("tw"),
            tcp_inuse: field("inuse"),
            tcp_alloc: field("alloc"),
            fds: std::fs::read_dir("/proc/self/fd")
                .ok()
                .map(|d| d.count() as u64),
        }
    }
    fn to_json(self) -> serde_json::Value {
        serde_json::json!({
            "tw": self.tw, "tcp_inuse": self.tcp_inuse,
            "tcp_alloc": self.tcp_alloc, "fds": self.fds,
        })
    }
}

/// WHY a stream errored, not just THAT it did. One `errored` count cannot answer the only question
/// worth asking about a failed rung - was it us or them - and that ambiguity is why the
/// sustained-stream defect went undiagnosed: "636 of 8192 streams errored" reads like a gateway
/// collapse and reads exactly the same when the peer reset every one of them for a reason of ours.
///
/// These are attribution classes, not error codes. `Refused`/`Reset` is the peer declining a
/// connection it was asked for; `Status` is the peer answering and saying no; `NoResponse` is the
/// peer taking the connection and never producing a response head; `NoFrames` is a 2xx
/// that never produced an event; `Malformed`/`NotEventStream` is the peer speaking something that is
/// not SSE. Rig-side ends (`RigExhausted`, `RigRefused`) never reach here - `stream_window` discards
/// the whole window for those, so they cannot be laundered into a gateway's error rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamErrorKinds {
    /// The peer refused, reset, or was unreachable - the connection never carried a request.
    pub connect_failed: u64,
    /// The peer answered with a non-2xx status.
    pub status: u64,
    /// The connection was made but no response head ever arrived (or none that parsed): the lane
    /// timed out or was closed before the peer said anything. Not `status` - that bucket says the
    /// peer ANSWERED with an error, and a gateway that never answered must not read as one that did.
    pub no_response: u64,
    /// A 2xx that delivered no event at all.
    pub no_frames: u64,
    /// The peer answered 2xx but did not speak a well-formed event stream.
    pub not_event_stream: u64,
}

impl StreamErrorKinds {
    pub fn total(&self) -> u64 {
        self.connect_failed
            + self.status
            + self.no_response
            + self.no_frames
            + self.not_event_stream
    }
    fn add(&mut self, o: &crate::http::SseOutcome) {
        use crate::http::SseEnd;
        // ORDER MATTERS AND MIRRORS `stream_errored`: a lane that never connected has no status and
        // no frames, so testing frames first would file every refused connection as "no frames" and
        // erase the distinction this type exists for.
        if matches!(o.end, SseEnd::ConnectionFailed(_)) {
            self.connect_failed += 1;
        } else if o.status.is_none() {
            self.no_response += 1;
        } else if !o.status.is_some_and(|s| (200..300).contains(&s)) {
            self.status += 1;
        } else if matches!(o.end, SseEnd::Malformed(_) | SseEnd::NotAnEventStream(_)) {
            self.not_event_stream += 1;
        } else {
            self.no_frames += 1;
        }
    }
}

fn stream_errored(o: &crate::http::SseOutcome) -> bool {
    // THE RIG RUNNING OUT IS NOT AN ERRORED STREAM. A lane that could not get a source port never
    // asked the gateway anything, and counting it here published our own exhaustion as the gateway's
    // stream ceiling. `stream_window` discards the whole window instead - see `rig_exhausted_in`.
    if matches!(o.end, crate::http::SseEnd::RigExhausted(_)) {
        return false;
    }
    // NEITHER IS A REQUEST WE REFUSED TO SEND. The gateway was never asked, so it cannot have
    // errored; `stream_window` discards the whole window and says so loudly, exactly as it does for
    // exhaustion. Charging a manifest defect of ours to the gateway's stream error rate is the
    // attribution inversion this file refuses everywhere else.
    if matches!(o.end, crate::http::SseEnd::RigRefused(_)) {
        return false;
    }
    if !o.status.is_some_and(|s| (200..300).contains(&s)) {
        return true;
    }
    if o.frame_offsets_us.is_empty() {
        return true;
    }
    // `EventCeilingReached` is deliberately NOT here. A lane that spent the whole event ceiling
    // without delivering its content budget streamed perfectly well by every structural measure - it
    // just did not deliver, which is the delivery clause's finding and shows up in the ratio. Calling
    // it an errored stream would double-count one shortfall as two failures and blur the two halves
    // of the README's gate that this function exists to keep apart.
    matches!(
        o.end,
        crate::http::SseEnd::ConnectionFailed(_)
            | crate::http::SseEnd::Malformed(_)
            | crate::http::SseEnd::NotAnEventStream(_)
    )
}

/// Drive `concurrency` concurrent streams against `addr` and read each one to the frame budget.
///
/// `None` means the window never ran at the requested concurrency - the OS refused a lane - which is
/// a RIG limit exactly as `SweepProbe`'s `spawn_failed` is: nothing about the gateway was learned, so
/// the search must stop rather than read the shortfall as a turnover.
///
/// IN-PROCESS THREADS, unlike `load_window`'s pinned child. Two reasons, and the second is the one
/// that matters: a stream lane spends its life asleep between the mock's 20 ms deltas rather than
/// saturating a core, so it does not contend for the orchestrator's CPU the way the request generator
/// would; and the mock-ceiling reference below is taken with THIS SAME function against the mock, so
/// whatever the instrument's own overhead is, it is charged identically to both legs of the
/// comparison. What this does NOT get is the generator's core pinning, and at concurrencies high
/// enough to saturate the box that is a real limitation on the absolute frames/sec - which is exactly
/// why the mock-bound guardrail is applied to these numbers rather than them being published bare.
///
/// `dialect` is the wire the request speaks, and it is not optional here: without it the delivery
/// ratio counts protocol scaffolding as delivered tokens (ledger RIG-11), which is the one place the
/// distinction changes a published verdict.
/// LET THE HOST DRAIN BETWEEN STREAM WINDOWS, SCALED TO WHAT THE LAST ONE DROVE.
///
/// A window at c=6,176 leaves that many sockets working through FIN_WAIT/TIME_WAIT and that many
/// descriptors coming back. The very next window opens its own connections into whatever is left, so
/// a rung measured immediately after a big one is measuring the residue as much as the gateway.
///
/// This is not a hypothesis. On the 2026-07-31 board the sustained-stream bisection failed to
/// converge on 6 cells across 4 independent gateways, and every one carried the same impossible
/// signature: a rung failing at a concurrency THAT SAME CELL had already carried cleanly minutes
/// earlier (busbar failed c=3,088 after passing c=4,096 and c=6,144 with zero errors; agentgateway
/// failed c=1,357 after c=2,048; one-api failed c=170 after c=256). The engine already knew this
/// effect existed - `stream_rig_ceiling` sleeps for exactly this reason, in a comment that names
/// draining sockets - but it settled only AFTER the ladder, protecting the reference measurement and
/// not the ladder's own re-measurements, which are the numbers that actually get published.
///
/// WAIT FOR THE HOST TO SAY IT HAS DRAINED, RATHER THAN GUESSING HOW LONG THAT TAKES.
///
/// This slept `concurrency * 1s/1000`, capped at 10s. A duration is the wrong shape for this: no
/// constant is right for every gateway and every rung, and the field showed it failing in BOTH
/// directions at once. Too long: 1,647 windows above the free-below threshold, averaging 3.3s of
/// unconditional sleep, is 91.8 MINUTES of pure waiting in a single field run. Too short: cells that
/// had carried c=4,096 still failed at c=4,107..4,193 after their 4-5s, which is the residue this
/// function exists to absorb, and the old cap was deliberately set BELOW one TIME_WAIT generation on
/// the theory that the queues drain much faster. The data says otherwise.
///
/// The signal was already being collected and never acted on. `HostState` samples `tw` - sockets in
/// TIME_WAIT from /proc/net/sockstat - immediately before every window, and the comment on it names
/// this exact purpose: telling "the gateway changed its mind" apart from "the host had not
/// recovered". So the wait now ENDS when the host is observably back, which is short on a small rung
/// and long on a large one without either being chosen in advance.
///
/// THE 60s BACKSTOP IS ONE TIME_WAIT GENERATION, not a round number: it is the longest recovery a
/// closed socket can physically need. Past it the host is not draining, it is broken, and that is a
/// finding to report rather than a wait to extend.
fn settle_after_streams(concurrency: u32) {
    if concurrency <= STREAM_SETTLE_FREE_BELOW {
        return;
    }
    let baseline = STREAM_SETTLE_TW_BASELINE.with(|b| *b.borrow());
    let Some(target) = baseline else {
        // No baseline means no /proc to read (a non-Linux host, or the first call). Fall back to the
        // proportional sleep: an unobservable host still needs SOME pause, and the old behaviour is
        // the honest default when the condition cannot be evaluated.
        let ms = u64::from(concurrency) * STREAM_SETTLE_MS_PER_1K / 1000;
        std::thread::sleep(std::time::Duration::from_millis(
            ms.min(STREAM_SETTLE_MAX_MS),
        ));
        return;
    };
    let started = std::time::Instant::now();
    let deadline = std::time::Duration::from_millis(STREAM_SETTLE_MAX_MS);
    loop {
        let now = HostState::sample();
        match now.tw {
            // Drained: TIME_WAIT is back within the tolerance of where this cell started. The
            // tolerance exists because a box is never perfectly idle - the mock and the load
            // generator hold their own sockets - so demanding an exact return would always time out.
            Some(tw) if tw <= target => return,
            // The counter stopped being readable mid-sweep. Waiting on a signal that no longer
            // exists would burn the whole backstop on every window, so this falls back to the clock.
            None => {
                std::thread::sleep(std::time::Duration::from_millis(
                    (u64::from(concurrency) * STREAM_SETTLE_MS_PER_1K / 1000)
                        .min(STREAM_SETTLE_MAX_MS),
                ));
                return;
            }
            Some(_) => {}
        }
        if started.elapsed() >= deadline {
            eprintln!(
                "streams: the host has not drained to tw<={target} in {}s after c={concurrency} \
                 (tw={:?}) - measuring anyway, and the rung that follows carries that residue",
                deadline.as_secs(),
                now.tw
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(STREAM_SETTLE_POLL_MS));
    }
}

pub fn stream_window(
    addr: SocketAddr,
    path: &str,
    body: &str,
    headers: &[(String, String)],
    dialect: Dialect,
    concurrency: u32,
) -> Option<StreamWindow> {
    let budget = crate::metric::STREAM_FRAME_BUDGET;
    // The most content frames a lane's budget can hold: the budget minus what this dialect spends
    // before its first token. See `Dialect::stream_prelude_frames`.
    let content_budget = (budget as u64).saturating_sub(dialect.stream_prelude_frames());
    // AND THE READ IS BUDGETED IN THOSE CONTENT FRAMES, not in events - which is what makes the
    // denominator above safe to compare against.
    //
    // `content_budget` is a CONSTANT, computed from the MOCK's layout, while the numerator is
    // measured on the GATEWAY's stream. Reading to a fixed number of EVENTS made every non-content
    // event the gateway adds beyond the mock's own prelude displace exactly one content frame, so
    // the ratio landed under `STREAM_MIN_DELIVERY_RATIO` (1.0, deliberate) at EVERY rung on a
    // gateway that lost nothing: anthropic's real protocol sends `ping`s, a translation cell has the
    // gateway re-emitting the stream with ITS own framing rather than the mock's, and a keepalive
    // does the same. Same mistake `STREAM_STALL_MULTIPLIER` (2 -> 10) fixed on the other clause of
    // this gate - a bound calibrated on the mock, applied to gateways that do not share its
    // behaviour.
    //
    // Reading until the tokens arrive asks the question the metric is actually asking. A gateway
    // that inserts framing simply spends more events on the same delivery. Bounded by
    // `STREAM_EVENT_CEILING` (and by `STREAM_TIMEOUT` as before), and a lane that hits the ceiling
    // short of its content is a REAL shortfall that still fails the gate on the count.
    let lane_budget = crate::http::SseBudget::Content {
        frames: content_budget,
        event_ceiling: crate::metric::STREAM_EVENT_CEILING,
    };

    // ONE TOKIO TASK PER LANE, NOT ONE OS THREAD.
    //
    // A thread per lane is what capped the concurrent-stream searches far below the throughput
    // searches: 65536 threads is scheduler thrashing, not a bigger gateway, and a field run that
    // tried it sat at a 1-minute load average over 24,000 and never converged. That cap was OUR
    // limit arriving on the board as the gateway's - 15 cells of the 2026-07-28 run published no
    // cpu_fps at all because the search "was still climbing" at the point the harness gave up.
    //
    // The lane body is `post_json_sse_async`, which feeds the SAME `SseReader` and sends the same
    // bytes as the blocking lane; a differential test drives both against one peer and asserts they
    // decode identically. So this changes who owns the waiting and nothing about what is measured.
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("stream window: could not build a runtime for c={concurrency}: {e}");
            return None;
        }
    };
    let request_path = path.to_string();
    let request_body = body.to_string();
    let path = path.to_string();
    let body = body.to_string();
    let headers = headers.to_vec();

    // DIAGNOSTICS ONLY: the first bytes of up to eight failing responses, shared by every lane.
    let failure_capture = std::sync::Arc::new(crate::gen::FailureCapture::default());
    let lane_capture = std::sync::Arc::clone(&failure_capture);

    // SAMPLED HERE, before a single connection is opened, because the question this answers is what
    // the window INHERITED - not what it left behind. Sampling after would measure this window's own
    // sockets and could never distinguish a dirty start from a busy finish.
    let host_before = HostState::sample();

    let (outcomes, panicked, elapsed_s): (Vec<crate::http::SseOutcome>, usize, f64) =
        rt.block_on(async move {
            let mut lanes = Vec::with_capacity(concurrency as usize);
            for _ in 0..concurrency {
                let path = path.clone();
                let body = body.clone();
                let headers = headers.clone();
                let capture = std::sync::Arc::clone(&lane_capture);
                lanes.push(tokio::spawn(async move {
                    crate::http::post_json_sse_async_captured(
                        addr,
                        &path,
                        body.as_bytes(),
                        &headers,
                        crate::metric::STREAM_TIMEOUT,
                        lane_budget,
                        Some(dialect),
                        Some(capture),
                    )
                    .await
                }));
            }
            // The clock starts once every lane exists, exactly as `gen.rs::run` does: the ramp of
            // creating them must not land in the denominator, or fps() is depressed hardest at exactly
            // the high rungs the search is climbing toward.
            let started = std::time::Instant::now();
            let mut out = Vec::with_capacity(lanes.len());
            let mut panicked = 0usize;
            for l in lanes {
                // A PANICKED LANE IS A HARNESS FAULT, not a gateway failure, and it is also not a
                // stream: it is counted in neither column, because attributing our own defect to the
                // gateway's error rate is the exact inversion this engine refuses everywhere else.
                //
                // COUNTED, THOUGH. Dropping it silently is what made a four-hour run undiagnosable: a
                // lane that panicked left no number, no message, and no trace anywhere in the artifact
                // or the log, so the only visible symptom was a metric that took 0.0s and published an
                // absence. "Not the gateway's fault" is a reason to keep it out of the gateway's error
                // rate, never a reason to lose it.
                match l.await {
                    Ok(o) => out.push(o),
                    Err(_) => panicked += 1,
                }
            }
            (out, panicked, started.elapsed().as_secs_f64())
        });
    let mut w = StreamWindow {
        http_status_counts: Default::default(),
        concurrency,
        streams: 0,
        errored: 0,
        error_kinds: StreamErrorKinds::default(),
        host_before,
        frames: 0,
        expected_frames: 0,
        content_frames: 0,
        expected_content_frames: 0,
        stalls: 0,
        elapsed_s,
    };
    // A REQUEST WE REFUSED TO SEND MEASURED NOTHING AT ALL, and unlike exhaustion it is not even a
    // resource limit - it is a defect in a first-party manifest that would have put a smuggled header
    // on the wire. Loud, unmeasured, never the gateway's: see `http::SseEnd::RigRefused`.
    if let Some(why) = outcomes.iter().find_map(|o| match &o.end {
        crate::http::SseEnd::RigRefused(why) => Some(why.clone()),
        _ => None,
    }) {
        eprintln!(
            "stream window: refused to send at c={concurrency} - {why}. The gateway was never asked, \
             so this window measured nothing about it; fix the manifest that declared it"
        );
        return None;
    }
    // A WINDOW THAT RAN OUT OF RIG NEVER RAN AT THE CONCURRENCY IT CLAIMS, exactly as a loadgen
    // window with `rig_refused` did not. Unmeasured, not a failing rung: the alternative is
    // publishing this host's ephemeral port range as the gateway's concurrent-stream ceiling.
    let rig_exhausted = outcomes
        .iter()
        .filter(|o| matches!(o.end, crate::http::SseEnd::RigExhausted(_)))
        .count();
    if rig_exhausted > 0 {
        eprintln!(
            "stream window: could not reach c={concurrency}; this host refused {rig_exhausted} of its \
             own connections (ephemeral ports or descriptors exhausted) - the window never ran at that concurrency"
        );
        return None;
    }
    for o in outcomes {
        if let Some(status) = o.status {
            *w.http_status_counts.entry(status).or_default() += 1;
        }
        w.streams += 1;
        w.expected_frames += budget as u64;
        w.expected_content_frames += content_budget;
        if stream_errored(&o) {
            w.errored += 1;
            w.error_kinds.add(&o);
        }
        w.frames += o.frame_offsets_us.len() as u64;
        w.content_frames += o.content_frames;
        w.stalls += stalls_in(&o.frame_offsets_us);
    }
    // DIAGNOSTICS ONLY, after every count above is final: nothing below reads what is logged here.
    if w.errored > 0 {
        let addr = addr.to_string();
        log_request_once("stream-window", &addr, &request_path, &request_body);
        eprintln!(
            "[stream-window-evidence] {}",
            serde_json::json!({
                "address": addr, "path": request_path, "concurrency": concurrency,
                "streams": w.streams, "errored": w.errored,
                "http_status_counts": w.http_status_counts,
                "failure_samples": failure_capture.samples(),
                "host_before": w.host_before.to_json(),
                "response_capture_scope": "first bytes of non-2xx or non-event-stream responses (bounded)"
            })
        );
    }
    // A WINDOW MISSING LANES NEVER RAN AT THE CONCURRENCY IT CLAIMS. Identical reasoning to the
    // rig-exhaustion check above, which already refuses a window for the same defect arriving by a
    // different route - and refusing it is not the conservative choice here, it is the correct one.
    //
    // Both `streams` and `expected_frames` are accumulated PER SURVIVING LANE, so a panicked lane
    // left the numerator and the denominator alike: a window where half the lanes died reported the
    // surviving half's delivery ratio as though it were the whole window's, and passed the gate on
    // it. The ratio looked perfect precisely because the evidence of the failure had been removed
    // from both sides of it. That is a flattering number, published as a measurement.
    //
    // LOUD, because the silence was the real defect. This was the ONLY one of this function's four
    // refusals that returned without saying anything, and it is the one that fired: busbar's cpu_fps
    // took 0.0s on every streamable cell across a four-hour run and left not one line to explain it.
    if let Some(why) = window_refusal(panicked, w.streams, concurrency) {
        eprintln!("{why}");
        return None;
    }
    // AND A WINDOW WHOSE OWN COUNTS CANNOT HAPPEN IS DISCARDED, for the same reason a panicked lane is:
    // it is a fault of ours, and publishing it would attribute our defect to the gateway. Loud and
    // named, because a silently dropped impossible window is how a counting bug survives a four-hour
    // run. See `StreamWindow::engine_fault` - the check is exact arithmetic over counts this rig took
    // itself, so it cannot misfire on a gateway that is merely fast or merely unusual.
    if let Some(why) = w.engine_fault() {
        eprintln!("stream window: c={concurrency} is an ENGINE FAULT, not a measurement - {why}");
        return None;
    }
    Some(w)
}

/// May a stream ceiling be PUBLISHED from these windows? Pure, so the rule can be tested without a
/// socket - the same reason `window_refusal` and `cpu_fps_result_from_search` are separate.
///
/// TWO CONDITIONS, and the stream path used to carry only the second. A window that could not run is
/// skipped without incrementing `total`, so two absent repeats left the count at 1 of 1 and `1 * 2 > 1`
/// published the bisection's single unrepeated window as a confirmed ceiling. Both absent paths -
/// `SseEnd::RigExhausted` when the host runs out of ephemeral ports or descriptors, and a panicked
/// lane - are reachable exactly at the top rung, so the shrinking denominator was likeliest precisely
/// where the published number matters most.
///
/// `confirm_ceiling` refuses the same input on the throughput side, and its comment says why: one
/// lucky window is how a sustained figure lands ABOVE the peak measured from the same sweep, which is
/// the inversion class C6 catches downstream. Every other rate on this board is a median of
/// `WINDOWS_PER_RUNG` windows; so is this one, or it is not published.
fn stream_ceiling_confirmed(total: usize, held: usize) -> bool {
    total >= crate::search::WINDOWS_PER_RUNG && held * 2 > total
}

/// Why a stream window must be DISCARDED rather than published, or `None` when it may stand.
///
/// Pure, and separate from the window that feeds it, for the reason `apply_peak_verdict` and
/// `cpu_fps_result_from_search` are separate from theirs: the rule is plain arithmetic, while the
/// only part that needs a socket is opening one. Deciding it inline left it unreachable from any
/// test - and the rule it encodes had already cost a four-hour run its cpu_fps on every streamable
/// cell, silently, which is precisely the defect class this codebase treats as its worst.
fn window_refusal(panicked: usize, streams: u64, concurrency: u32) -> Option<String> {
    if panicked > 0 {
        return Some(format!(
            "stream window: {panicked} of {concurrency} lanes PANICKED - a harness fault, not the \
             gateway's. The window is discarded rather than published from the survivors, because \
             their delivery ratio would count neither the failures nor what they were expected to \
             deliver"
        ));
    }
    if streams == 0 {
        return Some(format!(
            "stream window: c={concurrency} produced no streams at all - unmeasured, not a failing \
             window"
        ));
    }
    None
}

/// One rung a stream search actually probed, carrying the counts behind its verdict.
///
/// Its own type rather than `search::ProbedPoint` for the reason `SustainedPoint` is: the generic
/// point carries a pass/fail and a value because that is all a generic gate search can observe, and
/// widening it with delivery counts that two of its four callers never fill would make its shape a
/// lie about what a search knows.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamPoint {
    pub concurrency: u32,
    pub passed: bool,
    pub fps: f64,
    pub frames: u64,
    pub expected_frames: u64,
    /// The two counts the DELIVERY clause is actually computed from. `frames`/`expected_frames` are
    /// not: they count every SSE event, so a rung published with only those could not be re-derived
    /// by a reader - and now that a lane reads to its content budget rather than to a fixed event
    /// count, `frames` can legitimately come in ABOVE `expected_frames` on a gateway that inserts
    /// framing, which reads as nonsense without the content pair beside it.
    pub content_frames: u64,
    pub expected_content_frames: u64,
    pub streams: u64,
    pub errored: u64,
    /// `errored`, split by attribution - see `StreamErrorKinds`. Rides on the POINT, not just the
    /// window, because the sweep array is the only record that survives into the snapshot, and a
    /// failed rung whose cause is not recorded there cannot be diagnosed after the box is gone.
    pub error_kinds: StreamErrorKinds,
    /// The host state this rung was measured against - see `HostState`. On the POINT because the
    /// sweep array is what survives into the snapshot.
    pub host_before: HostState,
    pub stalls: u64,
    /// WHY the gate failed, from `streams_gate_verdict`, when it did. A failing rung publishes the
    /// clause that tripped with the counts that tripped it, so "no rung passed" is never a bare
    /// absence a reader has to re-derive from the raw counts.
    pub why: Option<String>,
    /// Lanes per HTTP status - see `StreamWindow::http_status_counts`.
    pub http_status_counts: std::collections::BTreeMap<u16, u64>,
}

impl StreamPoint {
    /// The published rung, self-describing: the concurrency, the rate, the verdict, and every count
    /// the verdict was computed from, so a reader can re-derive the pass/fail rather than trust it.
    /// `sweep_streams`/`sweep_cpu_fps` are `Vec<serde_json::Value>` on the wire (record.rs never
    /// pinned a shape against a real artifact, because none has ever carried one), so this is where
    /// the shape is decided, in one place, rather than at each of the two searches.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "conc": self.concurrency,
            "passed": self.passed,
            "fps": self.fps,
            "frames": self.frames,
            "frames_expected": self.expected_frames,
            "content_frames": self.content_frames,
            "content_frames_expected": self.expected_content_frames,
            "streams": self.streams,
            "stream_errors": self.errored,
            // THE BREAKDOWN, always emitted (zeros included) so a clean rung and an unrecorded one
            // are distinguishable in the snapshot.
            "stream_errors_connect_failed": self.error_kinds.connect_failed,
            "stream_errors_status": self.error_kinds.status,
            "stream_errors_no_response": self.error_kinds.no_response,
            "stream_errors_no_frames": self.error_kinds.no_frames,
            "stream_errors_not_event_stream": self.error_kinds.not_event_stream,
            "host_before": self.host_before.to_json(),
            "stalls": self.stalls,
        });
        if let (Some(why), Some(obj)) = (&self.why, v.as_object_mut()) {
            obj.insert("why".to_string(), serde_json::json!(why));
        }
        // OPTIONAL, so a point from before this field existed and one with no status read alike.
        if let (false, Some(obj)) = (self.http_status_counts.is_empty(), v.as_object_mut()) {
            obj.insert(
                "http_status_counts".to_string(),
                serde_json::json!(self.http_status_counts),
            );
        }
        v
    }
}

fn point_of(w: &StreamWindow, passed: bool) -> StreamPoint {
    StreamPoint {
        concurrency: w.concurrency,
        passed,
        fps: w.fps(),
        frames: w.frames,
        expected_frames: w.expected_frames,
        content_frames: w.content_frames,
        expected_content_frames: w.expected_content_frames,
        streams: w.streams,
        errored: w.errored,
        error_kinds: w.error_kinds,
        host_before: w.host_before,
        stalls: w.stalls,
        why: if passed {
            None
        } else {
            streams_gate_verdict(w)
        },
        http_status_counts: w.http_status_counts.clone(),
    }
}

/// Drives concurrent streams at one concurrency for the streams-sustained GATE.
struct StreamGateProbe {
    addr: SocketAddr,
    path: String,
    body: String,
    headers: Vec<(String, String)>,
    dialect: Dialect,
    points: Vec<StreamPoint>,
}

impl Probe for StreamGateProbe {
    fn probe(&mut self, concurrency: u32) -> Option<Sample> {
        let w = stream_window(
            self.addr,
            &self.path,
            &self.body,
            &self.headers,
            self.dialect,
            concurrency,
        )?;
        let passed = streams_gate_passes(&w);
        self.points.push(point_of(&w, passed));
        Some(Sample::new(w.fps(), passed))
    }
}

/// What a stream search found on one cell.
pub struct CellStreams {
    /// The winning concurrency (a gate ceiling, or the concurrency a peak happened at).
    pub concurrency: Measurement<u32>,
    pub fps: Measurement<f64>,
    pub points: Vec<StreamPoint>,
}

/// Where a stream search drives, resolved ONCE: a cell whose path, streaming body and headers were
/// each worked out separately by the two searches could have them drift apart, and the two numbers
/// would then be about two different wires.
struct StreamTarget {
    path: String,
    body: String,
    headers: Vec<(String, String)>,
    /// The ingress wire these frames come back in. Resolved here with everything else for the same
    /// reason: the two searches must classify content frames by the SAME dialect they addressed the
    /// gateway in, or their delivery ratios are about two different protocols.
    dialect: Dialect,
}

fn stream_target(cfg: &RunConfig, id: &CellId) -> Option<StreamTarget> {
    let ing = id.ingress.parse::<Dialect>().ok()?;
    Some(StreamTarget {
        path: path_for(cfg, ing, &id.egress),
        body: ing.stream_body(&model_for(cfg, &id.egress)),
        headers: headers_for(cfg, ing, &id.egress),
        dialect: ing,
    })
}

/// May the stream search fall back to confirming its proven floor? Only when there is one, when the
/// way the search ended leaves the host unaccused (`StreamStop::floor_fallback_ok`), and when that
/// floor has not already failed a full confirmation of its own in this search.
fn floor_fallback_due(proven_clean: u32, floor_refuted: bool, stop: StreamStop) -> bool {
    proven_clean > 0 && !floor_refuted && stop.floor_fallback_ok()
}

/// Find the highest concurrency at which the gateway still carries clean streams.
///
/// `bisect_ceiling`, not `saturation_plateau`: this is a monotone pass/fail gate in concurrency, exactly like
/// `sweep_sustained_cell`. Once enough concurrent streams are in flight that frames start arriving
/// late or short, adding more does not bring them back.
pub fn sweep_streams_cell(cfg: &RunConfig, id: &CellId, lo: u32, hi: u32) -> CellStreams {
    // WHAT "DRAINED" MEANS FOR THIS CELL, read before it drives anything. Every settle in this
    // ladder waits to come back to this level, so it has to be taken while the box is as quiet as it
    // will be - and re-taken per cell, because a run measures 36 of them back to back and the quiet
    // level drifts as gateways restart and pools age out.
    arm_stream_settle_baseline();
    let Some(t) = stream_target(cfg, id) else {
        return CellStreams {
            concurrency: Measurement::absent(Absent::Untestable),
            fps: Measurement::absent(Absent::Untestable),
            points: Vec::new(),
        };
    };
    let mut p = StreamGateProbe {
        addr: cfg.gateway_addr,
        path: t.path,
        body: t.body,
        headers: t.headers,
        dialect: t.dialect,
        points: Vec::new(),
    };
    // The stream ceiling, not the caller's request ceiling: see `stream_connection_ceiling`.
    let hi = hi.min(stream_connection_ceiling());
    let lo = lo.min(hi);
    let r = search::bisect_ceiling(&mut p, lo, hi);
    match r.ceiling.copied() {
        // `bisect_ceiling`'s own MEASURED "nothing sustains this gate": there is no rung to read a
        // rate back from, so the rate is a real zero rather than a lookup that would miss.
        Some(0) => CellStreams {
            concurrency: Measurement::Measured(0),
            fps: Measurement::Measured(0.0),
            points: p.points,
        },
        // CONFIRMED, for the same reason the sustained ceiling is: `bisect_ceiling` walks up until ONE
        // window fails, so it lands exactly on the boundary - the highest concurrency that passed
        // once. Re-measuring the sustained ceilings of the 2026-07-28 run found 9 of 48 held their
        // gate in only 1 of 3 windows. This gate is STRICTER (every expected frame must arrive, no
        // stalls), so a boundary rung here is if anything more likely to be marginal, and nothing was
        // re-measuring it at all.
        Some(c) => match p.points.iter().find(|pt| pt.concurrency == c).map(|pt| pt.fps) {
            Some(v) => {
                /* THE TOP OF THIS CELL'S OWN UNCONTAMINATED ASCENDING PREFIX - every rung from the
                   first up to and including it passed, before anything in this cell had failed. It is
                   the only concurrency figure in scope that is certainly NOT an artefact of a busy
                   host, because nothing had been driven hard yet when it was taken. Used below as the
                   line under which a failure cannot honestly be the gateway's. */
                let proven_clean = p
                    .points
                    .iter()
                    .take_while(|pt| pt.passed)
                    .map(|pt| pt.concurrency)
                    .max()
                    .unwrap_or(0);
                let mut ceiling = c;
                let mut first_fps = v;
                let mut winner: Option<(u32, f64)> = None;
                // Defaults to the budget case, which is what the loop ends on when nothing else
                // interrupts it; every other exit overwrites this at its own `break`.
                let mut stop = StreamStop::BudgetExhausted;
                // Whether `proven_clean` itself has already had a FULL confirmation and lost it.
                // The floor fallback below exists to give that rung the vote the search never
                // gave it; a rung that already had the vote and failed must not get a second one.
                let mut floor_refuted = false;
                /* A STEPPED RUNG WHOSE SEED WINDOW FAILS MUST STEP DOWN AGAIN, NOT END THE SEARCH.
                   plano `anthropic>anthropic` is what this costs: the ascending sweep carried c=64,
                   the bisection settled on c=79, confirmation failed, the step-down bisected to
                   c=71, its first window failed - and the search stopped there, with every
                   concurrency between 64 and 71 untried and most of the step-down budget unspent.
                   The cell published an absence where a number was almost certainly available.

                   What it must NOT do is give that rung its confirmation windows anyway: a rung that
                   could not seed has not earned a vote, and crediting it is how a gate-failing window
                   folds into a published figure. So the failed seed buys another step-down and
                   nothing else - the rung is abandoned, the bracket narrows, and the search carries
                   on with the budget it has left. */
                let mut seed_failed = false;
                for _ in 0..MAX_CEILING_STEPDOWNS {
                    if seed_failed {
                        // The rung below is abandoned unconfirmed; fall straight to another
                        // step-down rather than voting on a window that never held.
                        seed_failed = false;
                    } else {
                    let mut held = 1usize; // the bisection's own winning window is a real vote
                    let mut total = 1usize;
                    let mut rates = vec![first_fps];
                    for _ in 1..crate::search::WINDOWS_PER_RUNG {
                        // The previous window at this same concurrency is still draining off the host.
                        settle_after_streams(ceiling);
                        let Some(w) = stream_window(cfg.gateway_addr, &p.path, &p.body, &p.headers, p.dialect, ceiling) else {
                            continue;
                        };
                        let passed = streams_gate_passes(&w);
                        p.points.push(point_of(&w, passed));
                        total += 1;
                        if passed {
                            held += 1;
                            rates.push(w.fps());
                        }
                    }
                    // THE SAME TWO-PART RULE `confirm_ceiling` USES, not just its majority half.
                    //
                    // A window that could not RUN takes the `continue` above without incrementing
                    // `total`, so two absent repeats left this at 1 of 1 - and `1 * 2 > 1` is true, so
                    // the bisection's single unrepeated window was published as a confirmed ceiling
                    // along with its own raw fps. Both absent paths are reachable exactly here, at the
                    // top rung: `SseEnd::RigExhausted` when the host runs out of ephemeral ports or
                    // descriptors, and a panicked lane. So the shrinking denominator was likeliest
                    // precisely where the number matters most.
                    //
                    // `confirm_ceiling` refuses this input on the throughput side and says why: one
                    // lucky window is how a sustained figure lands ABOVE the peak from the same sweep.
                    // The stream copy carried the majority test and dropped the minimum-window half,
                    // and the comment claiming it "runs the same majority rule" was true only of the
                    // half that survived. A rate here is a median of WINDOWS_PER_RUNG windows or it is
                    // not published.
                    if stream_ceiling_confirmed(total, held) {
                        // The published rate is the median of the windows that HELD, matching how
                        // every other repeated measurement in this engine reports.
                        rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                        let fps = crate::search::nearest_rank_median(&rates).unwrap_or(first_fps);
                        winner = Some((ceiling, fps));
                        break;
                    }
                    if total < crate::search::WINDOWS_PER_RUNG {
                        // (see `stream_ceiling_confirmed`)
                        // THE RIG RAN SHORT, NOT THE GATEWAY. Stepping down would walk the ceiling
                        // down on our own missing windows and charge the gateway for them, so this
                        // ends the search with no winner and the cell publishes an absence carrying
                        // the reason - the same choice `confirm_ceiling` makes.
                        eprintln!(
                            "streams: c={ceiling} could only be measured in {total} of {} windows - \
                             the rig ran short, so no ceiling is published rather than one taken from \
                             a single window",
                            crate::search::WINDOWS_PER_RUNG
                        );
                        stop = StreamStop::RigRanShort {
                            measured: total,
                            wanted: crate::search::WINDOWS_PER_RUNG,
                        };
                        break;
                    }
                    if ceiling == proven_clean {
                        floor_refuted = true;
                    }
                    }
                    /* STEP DOWN INSIDE THE BRACKET, NOT BY HALVING.
                       Halving throws away everything the ascending sweep and the bisection just
                       established. busbar proved every rung to c=4,096, bisected to c=6,176, failed
                       to confirm it - and then halved to c=3,088, a concurrency it had already
                       carried cleanly, discarding the entire 4,096..6,176 bracket the search had
                       spent fifteen rungs narrowing. The true ceiling was never below 4,096; it was
                       just under 6,176 (a later run confirmed 5,120).

                       The known-good floor is the top of this cell's own uncontaminated ascending
                       prefix, falling back to the search's lower bound. Bisecting between it and the
                       failed rung keeps every rung the search already paid for and converges toward
                       the boundary instead of collapsing away from it.

                       Halving survives only as the fallback for when there IS no bracket - the
                       confirmation failed at the known-good rung itself, so nothing below it is
                       known and there is no information to bisect. */
                    let known_good = if proven_clean > 0 { proven_clean.max(lo) } else { lo };
                    let next = if known_good < ceiling {
                        let mid = known_good + (ceiling - known_good) / 2;
                        // A bracket one rung wide bisects to its own floor; stepping to `ceiling`
                        // would loop forever, so the floor is the honest next probe.
                        if mid >= ceiling { known_good } else { mid }
                    } else {
                        ceiling / 2
                    };
                    if next < lo.max(1) || next == ceiling {
                        stop = StreamStop::FloorReached { last: ceiling };
                        break;
                    }
                    eprintln!("streams: c={ceiling} did not hold - stepping down to c={next}");
                    ceiling = next;
                    // We just drove `ceiling * 2` streams through this host; the stepped rung is the
                    // measurement most exposed to that residue, because it is the one that decides
                    // whether the search ends with a number or with nothing.
                    settle_after_streams(next * 2);
                    // The stepped rung's own first window seeds the next iteration's `held = 1`,
                    // so it must actually HOLD the gate to be that vote - `confirm_ceiling` has the
                    // same rule. Seeding with a failing window let a rung reach majority with only
                    // one real hold out of three, folding a gate-failing window's rate into the
                    // published sustained figure.
                    match stream_window(cfg.gateway_addr, &p.path, &p.body, &p.headers, p.dialect, ceiling) {
                        Some(w) => {
                            let passed = streams_gate_passes(&w);
                            p.points.push(point_of(&w, passed));
                            if !passed {
                                /* A RUNG CANNOT FAIL BELOW ONE IT HAS ALREADY PASSED, so when it does,
                                   the gateway is not what changed. `proven_clean` is the top of THIS
                                   cell's own uncontaminated ascending prefix; a failure at or under it
                                   is the rig, and filing it as `SteppedRungFailed` charged the gateway
                                   for our own undrained host on 6 cells of the 2026-07-31 board.

                                   One full-cap retry first, because the cheap explanation - not enough
                                   drain - is also the likeliest, and it costs one window to rule out.
                                   If it holds this time the search simply carries on and publishes a
                                   number, which is the outcome all of this is for. */
                                /* AND ONLY WHERE THE MECHANISM CAN ACTUALLY EXIST. Draining sockets
                                   explain a rung failing under a proven one at c=3,088; they explain
                                   nothing at c=1 under c=2, where there is no residue to speak of and
                                   a failure is simply a failure. Gating on the same threshold the
                                   settle uses keeps this from becoming a universal excuse that
                                   relabels every real gateway failure as our fault - the mirror image
                                   of the bug it fixes, and the more dangerous of the two, because it
                                   flatters the subject. */
                                let contaminated =
                                    proven_clean > STREAM_SETTLE_FREE_BELOW && ceiling <= proven_clean;
                                let recovered = if contaminated {
                                    eprintln!(
                                        "streams: c={ceiling} failed the gate although this cell already                                          carried c={proven_clean} cleanly - settling and re-taking the window"
                                    );
                                    std::thread::sleep(std::time::Duration::from_millis(STREAM_SETTLE_MAX_MS));
                                    match stream_window(cfg.gateway_addr, &p.path, &p.body, &p.headers, p.dialect, ceiling) {
                                        Some(w2) => {
                                            let passed2 = streams_gate_passes(&w2);
                                            p.points.push(point_of(&w2, passed2));
                                            if passed2 { first_fps = w2.fps(); }
                                            passed2
                                        }
                                        // THE RETRY COULD NOT RUN, which is the rig, not a second
                                        // failure of the gateway. Falling through to the restart
                                        // would let the restart's own elapsed time drain the host,
                                        // pass the post-restart window, and publish
                                        // `GatewayDidNotRecover` against the gateway for a window
                                        // we never took.
                                        None => {
                                            stop = StreamStop::WindowUnavailable { at: ceiling };
                                            break;
                                        }
                                    }
                                } else {
                                    false
                                };
                                /* A SETTLE DID NOT BRING IT BACK, SO ASK WHETHER ANYTHING WILL.
                                   The remaining explanations are opposite: our rig is still dirty,
                                   or the GATEWAY stopped serving and is not coming back on its own.
                                   Restarting is the one experiment that separates them, and the
                                   harness already owns this process's lifetime - the memory group
                                   stops and starts it every cell, and the probe loop restarts it
                                   mid-grid for a refused connection.

                                   A number is deliberately NOT published on the far side of this.
                                   Whatever a restarted gateway carries is a fact about a fresh
                                   process, not about the one that just served fifteen rungs, and
                                   quietly folding it into the same sustained figure would publish
                                   two different processes as one measurement. What gets published
                                   instead is the finding: it did not recover. */
                                if !recovered && contaminated {
                                    let mut restart_failed = false;
                                    let restart_cleared = match cfg.relaunch.as_ref() {
                                        Some(spec) => {
                                            eprintln!(
                                                "streams: c={ceiling} still fails after settling although this cell \
                                                 carried c={proven_clean} - restarting the gateway to find out whether \
                                                 it stopped serving or the rig is still dirty"
                                            );
                                            match restart_to_rest_with_companions(
                                                spec,
                                                &cfg.relaunch_companions,
                                                &cfg.relaunch_launcher,
                                                &cfg.relaunch_commands,
                                            ) {
                                                Ok(()) => stream_window(cfg.gateway_addr, &p.path, &p.body, &p.headers, p.dialect, ceiling)
                                                    .map(|w3| {
                                                        let passed3 = streams_gate_passes(&w3);
                                                        p.points.push(point_of(&w3, passed3));
                                                        passed3
                                                    })
                                                    .unwrap_or(false),
                                                // A FAILED RESTART IS OURS, and it is named as one
                                                // rather than folded into the undrained-host story.
                                                Err(e) => {
                                                    eprintln!("streams: the gateway could not be restarted: {e}");
                                                    restart_failed = true;
                                                    false
                                                }
                                            }
                                        }
                                        // No declared relaunch means the harness does not own this
                                        // process and must not bounce it; the honest reading stays
                                        // the rig-side one it already had.
                                        None => false,
                                    };
                                    /* THE RESTART IS THE ATTRIBUTION TEST.

                                       Cleared by a restart: the process that had been serving was
                                       wedged, a fresh one is not, and the host was the same
                                       throughout - so it is the GATEWAY that did not recover.

                                       NOT cleared (or no restart was possible): a rung this cell
                                       already carried still fails. That is an inconsistency, not
                                       proof of either side: gateway state, upstream behaviour and
                                       host residue all remain possible, so the cause is recorded as
                                       unresolved rather than charged to the gateway or to us. */
                                    stop = if restart_failed {
                                        StreamStop::RestartFailed { at: ceiling, proven: proven_clean }
                                    } else if restart_cleared {
                                        StreamStop::GatewayDidNotRecover {
                                            at: ceiling,
                                            proven: proven_clean,
                                            restart_cleared,
                                        }
                                    } else {
                                        StreamStop::ReconfirmationUnresolved { at: ceiling, proven: proven_clean }
                                    };
                                    break;
                                }
                                if !recovered {
                                    // One vote against the rung, not a verdict on the search. Abandon
                                    // this rung unconfirmed and narrow again on the next pass; if the
                                    // budget runs out first the stop below is what publishes.
                                    stop = StreamStop::SteppedRungFailed { at: ceiling };
                                    seed_failed = true;
                                    continue;
                                }
                            } else {
                                first_fps = w.fps();
                                // A seed that HOLDS supersedes an earlier rung's seed failure: if
                                // the budget runs out from here, that is how the search ended.
                                stop = StreamStop::BudgetExhausted;
                            }
                        }
                        None => {
                            stop = StreamStop::WindowUnavailable { at: ceiling };
                            break;
                        }
                    }
                }
                /* THE FLOOR THE SEARCH ALREADY PROVED IS A RESULT, NOT A LEFTOVER.
                
                   The step-down budget converges toward `proven_clean` without ever re-testing it:
                   busbar openai>openai carried c=4,096 on the ascending sweep, bisected to c=5,652,
                   lost both confirmation windows, and spent all four step-downs at 4,874 / 4,485 /
                   4,290 / 4,193 - every one of them ABOVE the rung it had already carried. The cell
                   then published nothing, on a board where the same gateway is the subject. Three
                   busbar cells, and seven across the field, read `unconfirmed` for this reason.
                
                   "We could not confirm 5,652" and "we know nothing" are different statements. The
                   first is true; the second is what an absence says. So when the search is otherwise
                   out of budget, the floor gets the confirmation the bisected rung got: a full set of
                   windows, the same majority rule, the same median-of-holds. It publishes a
                   CONSERVATIVE number - the ceiling is somewhere above it - and that is the honest
                   shape of what the search learned.
                
                   It costs WINDOWS_PER_RUNG windows and only on the failure path. It cannot inflate a
                   result: `proven_clean` is a rung this cell drove cleanly during its own ascent, and
                   it still has to hold a majority now to be published at all - and only if it has not
                   ALREADY failed a full confirmation in this search (`floor_refuted`): when the
                   bisection's answer IS the floor, the floor has had its vote, and re-voting it after
                   the rungs below it failed would publish a ceiling the evidence does not support. */
                if winner.is_none() && floor_fallback_due(proven_clean, floor_refuted, stop) {
                    eprintln!(
                        "streams: the ceiling search is out of budget; confirming the floor this cell \
                         already carried (c={proven_clean}) rather than publishing nothing"
                    );
                    settle_after_streams(ceiling.max(proven_clean) * 2);
                    let mut held = 0usize;
                    let mut total = 0usize;
                    let mut rates: Vec<f64> = Vec::new();
                    for _ in 0..crate::search::WINDOWS_PER_RUNG {
                        if let Some(w) = stream_window(
                            cfg.gateway_addr, &p.path, &p.body, &p.headers, p.dialect, proven_clean,
                        ) {
                            let passed = streams_gate_passes(&w);
                            p.points.push(point_of(&w, passed));
                            total += 1;
                            if passed {
                                held += 1;
                                rates.push(w.fps());
                            }
                        }
                        settle_after_streams(proven_clean);
                    }
                    if stream_ceiling_confirmed(total, held) {
                        rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                        if let Some(fps) = crate::search::nearest_rank_median(&rates) {
                            eprintln!("streams: floor c={proven_clean} confirmed at {fps:.0} fps");
                            winner = Some((proven_clean, fps));
                        }
                    } else {
                        // The floor did not hold either, so the absence stands and keeps the reason
                        // the search already had. A rung that cannot be reconfirmed is not a ceiling.
                        eprintln!(
                            "streams: floor c={proven_clean} held {held} of {total} windows - not \
                             confirmed, so the cell keeps its absence"
                        );
                    }
                }
                match winner {
                    Some((conc, fps)) => CellStreams {
                        concurrency: Measurement::Measured(conc),
                        fps: Measurement::Measured(fps),
                        points: p.points,
                    },
                    // THE REASON IS THE ONE THAT ACTUALLY HAPPENED, not one sentence for five outcomes.
                    //
                    // This was a single hardcoded string - "stepping down found none that did within N
                    // attempts" - emitted for EVERY way the search ends without a winner. There are five,
                    // and they are not the same fact:
                    //
                    //   * the rig could not complete its windows          (OUR failure, and the code says
                    //                                                      so five lines up before
                    //                                                      breaking with this message)
                    //   * the step-down floor was reached
                    //   * a stepped rung's first window failed the gate
                    //   * the window could not be taken at all
                    //   * the step-down budget was genuinely exhausted
                    //
                    // Reporting a RIG shortfall as "the gateway did not hold the gate" is the precise
                    // error this board exists to avoid, and it was doing it in a sentence that reads like
                    // a measurement. It also made two opposite findings render identically: busbar
                    // delivering ZERO frames on re-measurement and litellm-rust degrading gracefully near
                    // a real ceiling of ~3,144 streams got the same words, so the site could not tell a
                    // gateway's collapse from our own instrument giving up.
                    None => CellStreams {
                        concurrency: Measurement::absent(Absent::NotMeasured),
                        fps: Measurement::absent_because(
                            stop.absent_kind(),
                            stop.describe(c, MAX_CEILING_STEPDOWNS),
                        ),
                        points: p.points,
                    },
                }
            }
            // The search memoises every probe, so the winning rung is always in hand; if it somehow
            // were not, the ceiling publishes with an unmeasured rate rather than an invented one.
            None => CellStreams {
                concurrency: Measurement::Measured(c),
                fps: Measurement::absent_because(
                    Absent::NotMeasured,
                    format!("the stream ceiling c={c} was proven, but its frames/sec reading was not retained"),
                ),
                points: p.points,
            },
        },
        None => CellStreams {
            concurrency: Measurement::absent(r.ceiling.reason().cloned().unwrap_or(Absent::NotMeasured)),
            // The search's own reason AND its evidence travel, exactly as `sweep_sustained_cell`
            // carries `bisect_ceiling`'s.
            fps: match (r.ceiling.reason().cloned(), r.ceiling.detail()) {
                (Some(reason), Some(detail)) => Measurement::absent_because(reason, detail),
                (Some(reason), None) => Measurement::absent(reason),
                (None, _) => Measurement::absent(Absent::NotMeasured),
            },
            points: p.points,
        },
    }
}

// ── cpu_fps: RETIRED ──────────────────────────────────────────────────────────────────────────────
//
// `cpu_fps` was "peak SSE frames/sec", found by a `saturation_plateau` over a saturating curve. It is
// gone, and the reason is that the field data says no reading of it was defensible. Across the 16 cells
// on the 2026-07-29 board that published both it and `streams_sustained_fps` - the rate at the PROVEN
// delivery boundary - it fell into exactly three regimes:
//
//   4 of 16 INVERTED. agentgateway anthropic>openai read cpu_fps 6,949 against a gated 12,575 - a
//     "peak" 45% BELOW a number the bisection proved. A maximum under a proven boundary is not a
//     maximum, and this is the same defect `saturation_plateau` caused on the throughput lane: the
//     plateau search stopped on three flat rungs while the bisection kept going over the same windows.
//   5 of 16 REDUNDANT. portkey and tensorzero came in at 0.98-0.99x of `streams_sustained_fps`. The
//     same number, published twice, under two names.
//   7 of 16 ABOVE THE GATE. one-api 2.47x, plano 1.73x. A frame rate achieved at a concurrency where
//     the delivery gate did NOT hold - which means it was measured while dropping frames or stalling.
//     Publishing that as a throughput figure credits a gateway for frames its users never received.
//
// `streams_sustained_fps` is the honest version of the same quantity: the frame rate at a concurrency
// proven to deliver every content frame with no stall past the pace. It stays.

/// The MOCK's own frames/sec at one concurrency, driven straight at it.
///
/// The streaming analogue of `suite::rig_ceiling`, and it takes the reference AT THE OPERATING POINT
/// the gateway's own number was taken at, for the reason `rigbound.rs`'s header gives: the rig is not
/// equally fast at every concurrency, so a reference from the top of the range would systematically
/// understate how close the gateway came to it.
///
/// A single window, not a search: a point measurement makes no turnover claim, so there is nothing
/// for a flanking check to refuse.
/// Takes the mock's address, model and token as arguments rather than a `RunConfig`. `rig_ceiling`
/// has to build a mock-facing config because the request generator's search plumbing reads one, and
/// every gateway-shaped field in it then has to be individually blanked with a comment explaining
/// why, a shape that exists to be defused. A stream window takes where to send and what to send, so
/// this says the same thing in three arguments with nothing to blank out.
pub fn stream_fps_at(
    mock_addr: SocketAddr,
    model: &str,
    auth: &str,
    dialect: Dialect,
    concurrency: u32,
) -> Measurement<f64> {
    let path = dialect.mock_direct_path(model);
    let body = dialect.stream_body(model);
    // The MOCK's own auth shape, with no gateway routing headers: those select an upstream INSIDE a
    // gateway and mean nothing here, exactly as `mock_healthy` already reasons.
    let headers = dialect.auth_headers(auth);

    // THE MEDIAN OF THE SAME NUMBER OF WINDOWS THE OBSERVATION GETS.
    //
    // This took ONE window, and its fps became the ceiling that judges a number the search built from
    // the median of `WINDOWS_PER_RUNG` windows - a bar chosen by a single sample, policing a figure
    // deliberately made "resistant to one unlucky window". When the single reference window came in
    // low, the observation cleared it by more than `IMPOSSIBLE_FACTOR` and the gateway's real,
    // repeatedly-measured number was thrown away as unvouchable.
    //
    // That is not hypothetical. The mock streams 64 frames at 20ms, so a lane carries ~50 frames/sec
    // and c=469 has a theoretical ceiling near 23,450. Bifrost was measured at 21,404 there - 91% of
    // theory, entirely plausible - which means the reference must have come back under 14,269, about
    // 61% of theory. Seven gateway/metric pairs on the 2026-07-29 board published nothing for this
    // reason. The gateway cannot beat the mock it forwards to, so an overshoot was always evidence
    // about this measurement rather than about the gateway; making it as strong as the number it
    // polices is the fix, not widening the factor that catches it.
    // AND LET THE BOX SETTLE FIRST. The reference is taken at the WINNING concurrency, which is only
    // known once the search has finished - so it is measured immediately after a ladder that just
    // drove thousands of concurrent streams through this same host. Sockets are still draining and
    // the CPU is still hot, and every one of those depresses the direct-to-mock number that is about
    // to be used as a ceiling. The median above defends against ONE unlucky window; it cannot defend
    // against a box that is uniformly busy, which is what this pause is for.
    //
    // NOT ON THE LIVE PATH. `suite::stream_rig_ceiling` calls `mock_frame_ceiling_fps` - a pure arithmetic
    // derivation from the mock's declared pacing - and nothing outside this file's tests calls this
    // function. So the protocol described below (median of WINDOWS_PER_RUNG clean windows, settle first,
    // IMPOSSIBLE_FACTOR guard) is NOT what any published streams_sustained_fps was checked against; the
    // live reference is one-shot arithmetic with none of those safeguards. Kept because the arithmetic
    // ceiling has no measured cross-check at all, and this is the only implementation of one - but a
    // reader must not infer from the detail here that it is running.
    // Short on purpose. It runs twice per served streaming cell, so it is minutes across a field run,
    // and it does not need to outlast TIME_WAIT to be worth having - the queues and the run queue
    // drain in far less than that, and those are what move this number.
    std::thread::sleep(std::time::Duration::from_secs(2));

    let mut clean: Vec<f64> = Vec::with_capacity(crate::search::WINDOWS_PER_RUNG);
    let mut why: Option<String> = None;
    for _ in 0..crate::search::WINDOWS_PER_RUNG {
        match stream_window(mock_addr, &path, &body, &headers, dialect, concurrency) {
            // The reference must be a CLEAN window or it is not a ceiling: a reference taken while
            // the mock itself was dropping streams would be an understated bar, and a gateway
            // measured against it would read as rig-bound when it was not.
            // WHAT THE REFERENCE WINDOW ACTUALLY SAW, on one line per window.
            //
            // A reference that comes back low is indistinguishable, from the artifact alone, between
            // "the window was slow" and "the window read fewer frames" - `fps` is frames/elapsed and
            // collapses both. On the 2026-07-29 bifrost run the reference landed at exactly 50% of
            // theory in both cells while the gateway leg measured 86%, and there was no way to tell
            // which half of that fraction was wrong. Locally the same window at the same concurrency
            // is stable at 83-89% of theory with exactly 64 frames per stream, so whatever depresses
            // it is specific to the bench box and cannot be reasoned about from here.
            Some(w) if w.errored == 0 && w.frames > 0 => {
                eprintln!(
                    "[ref] c={concurrency} streams={} frames={} content={}/{} stalls={} elapsed={:.3}s fps={:.0}",
                    w.streams, w.frames, w.content_frames, w.expected_content_frames, w.stalls,
                    w.elapsed_s, w.fps()
                );
                clean.push(w.fps())
            }
            Some(w) => {
                why.get_or_insert(format!(
                    "the direct-to-mock stream window at c={concurrency} was not clean: {} of {} streams failed, {} frames",
                    w.errored, w.streams, w.frames
                ));
            }
            None => {
                why.get_or_insert(format!(
                    "no direct-to-mock stream window ran at c={concurrency}"
                ));
            }
        }
    }
    // A FULL SET, NOT MERELY A NON-EMPTY ONE.
    //
    // Taking the median of three windows was supposed to stop one unlucky window deciding a ceiling,
    // and it did not: `median` returns a value whenever the vec is non-empty, so ONE clean window out
    // of three still produced a published reference - the exact single-sample bar the change was
    // written to remove. And the direction matters, because an UNDERSTATED reference is what suppresses
    // a gateway's real number: the observation then clears it by more than IMPOSSIBLE_FACTOR and a
    // measured figure is thrown away as unvouchable. Seven gateway/metric pairs on the 2026-07-29 board
    // published nothing that way.
    //
    // So the bar here is the bar everywhere else - `confirm_ceiling` and `stream_ceiling_confirmed`
    // both require WINDOWS_PER_RUNG - and falling short says so with the count, rather than quietly
    // handing back a ceiling one window wide.
    if clean.len() < crate::search::WINDOWS_PER_RUNG {
        let got = clean.len();
        let want = crate::search::WINDOWS_PER_RUNG;
        return Measurement::absent_because(
            Absent::NotMeasured,
            why.unwrap_or_else(|| {
                format!(
                    "only {got} of {want} direct-to-mock stream windows at c={concurrency} came back \
                     clean, so there is no reference this rig can stand behind - a ceiling taken from \
                     fewer windows than the observation it judges is not a ceiling"
                )
            }),
        );
    }
    // The median is what stops one slow window from deciding a ceiling on its own.
    match crate::stats::median(&clean).value() {
        Some(fps) => Measurement::Measured(*fps),
        None => Measurement::absent_because(
            Absent::NotMeasured,
            why.unwrap_or_else(|| {
                format!("no clean direct-to-mock stream window ran at c={concurrency}")
            }),
        ),
    }
}

/// Is the mock answering? Every not-served verdict is conditioned on this, because a rig that went
/// away underneath a probe cannot be used to attribute anything to the gateway.
pub fn mock_healthy(cfg: &RunConfig) -> bool {
    let d = Dialect::Openai;
    matches!(
        http::post_json(
            cfg.mock_addr,
            &d.mock_direct_path(&cfg.model),
            d.body(&cfg.model).as_bytes(),
            // The mock is spoken to in the dialect being checked, with no gateway routing headers:
            // those select an upstream INSIDE a gateway and mean nothing to the mock itself.
            &d.auth_headers(&cfg.auth),
            Duration::from_secs(5),
        ),
        Outcome::Response(r) if (200..300).contains(&r.status)
    )
}

pub struct CellResult {
    pub outcome: CellOutcome,
    /// Every metric the engine took on this cell, keyed by the artifact field it fills. `None` for a
    /// cell that was not served: there is nothing to measure, and an empty map would read as
    /// "measured nothing" rather than "never asked".
    pub metrics: Option<std::collections::BTreeMap<&'static str, Measurement<f64>>>,
    /// The evidence behind those scalars: the rungs the throughput search probed and the resident
    /// memory readings taken across the load window. `None` alongside `metrics` for a cell that was
    /// never measured, and empty for one that was measured but produced no series.
    pub series: Option<crate::metric::Series>,
    /// SECONDS PER METRIC GROUP, so a slow run can be diagnosed offline instead of re-run with a
    /// stopwatch. Keyed by the group's own name (`throughput`, `streaming`, `memory`, ...).
    ///
    /// A total is not an answer: "this cell took thirteen minutes" cannot distinguish the TTFT
    /// sample set from a stream ladder that climbed to a higher rung from a gateway that simply got
    /// slower, and those have completely different responses. Published per cell so the question
    /// "what would we save by halving the TTFT samples" is arithmetic on the artifact.
    ///
    /// `None` for a cell that was never measured, matching `metrics` and `series`.
    pub timings_s: Option<std::collections::BTreeMap<&'static str, f64>>,
    /// Whether the gateway was PROVEN to have emitted this cell's egress dialect upstream, and the
    /// evidence behind that verdict. See `reverify.rs`: this is an anti-false-positive guard rather
    /// than a measurement, which is why it is a plain tri-state beside the metrics rather than one of
    /// them. `Default` (both `None`) for a cell that was never served, where there is nothing to
    /// re-verify.
    pub reverify: crate::reverify::Reverified,
    /// How the gateway reached the mock for this cell (engine v1.2): `"tls"` when a request on the
    /// egress dialect arrived on the mock's TLS listener while the cell was probed, `"http"` when the
    /// cell was served and none did, `None` when that cannot be said (see
    /// `egress::transport_for`). The cell's latency includes that hop either way; nothing is
    /// subtracted.
    pub upstream_transport: Option<&'static str>,
}

/// How long to wait before asking a refuted re-verification once more. One recorder read can be
/// caught mid-flight (a gateway still settling after the previous cell's relaunch); a second read a
/// few seconds later separates that moment from a gateway that really emits the wrong dialect.
pub const REVERIFY_RETRY_PAUSE: Duration = Duration::from_secs(5);

/// Re-verify, and when the first answer is a REFUTATION, pause and ask exactly once more. The
/// second answer is the verdict. `None` (unchecked) and `Some(true)` are never retried: only a
/// refutation withholds a cell, so only a refutation is worth a second look.
pub fn reverify_with_retry(
    mut check: impl FnMut() -> crate::reverify::Reverified,
    pause: Duration,
    id: &CellId,
) -> crate::reverify::Reverified {
    let first = check();
    if first.verified != Some(false) {
        return first;
    }
    eprintln!(
        "[reverify] {id}: refuted ({}) - asking once more after {}s",
        first.note.as_deref().unwrap_or("no note"),
        pause.as_secs()
    );
    std::thread::sleep(pause);
    check()
}

/// A served cell whose egress re-verification was refuted (after its retry) is NOT served: it is a
/// failed probe whose evidence is the mock's own record of what arrived upstream. Anything else
/// passes through unchanged.
pub fn served_after_reverify(served: Served, reverify: &crate::reverify::Reverified) -> Served {
    match (served, reverify.verified) {
        (Served::Yes, Some(false)) => Served::No(
            Verdict::Failed,
            crate::cell::Evidence {
                status: 200,
                body_snippet: crate::cell::Evidence::snippet_within(
                    &format!(
                        "egress not re-verified: {}",
                        reverify
                            .note
                            .as_deref()
                            .unwrap_or("no evidence was recorded with the refutation")
                    ),
                    600,
                ),
            },
        ),
        (s, _) => s,
    }
}

/// Walk the grid: probe every pairing, sweep the ones that are served.
pub fn run_grid(cfg: &RunConfig, lo: u32, hi: u32) -> Vec<CellResult> {
    run_grid_with(cfg, lo, hi, metric::METRICS)
}

/// The same walk, over an explicit metric list, so a test can drive the grid without performing
/// every real measurement.
pub fn run_grid_with(
    cfg: &RunConfig,
    lo: u32,
    hi: u32,
    metrics: &[&dyn metric::Metric],
) -> Vec<CellResult> {
    let mut out = Vec::new();
    run_grid_streaming(cfg, lo, hi, metrics, &mut |c| out.push(c));
    out
}

/// The same walk, HANDING EACH CELL OVER AS IT FINISHES rather than at the end.
///
/// `run_grid_with` returns a `Vec`, which means the whole grid must finish before its caller sees
/// anything. `suite.rs` iterates that `Vec` and flushes a snapshot at every egress-column boundary,
/// under a comment promising that "a run interrupted partway through must not lose every cell it
/// already measured" - a promise the shape of the call made impossible to keep. Busbar measured 16
/// of 36 cells across four hours; the loop never started, no checkpoint was ever written, and the
/// box was torn down with every one of those measurements still in memory. Not one number survived.
///
/// So the walk pushes, and the caller decides when that is worth persisting. `run_grid_with` stays
/// as the collecting wrapper because most tests genuinely do want the whole grid at once.
pub fn run_grid_streaming(
    cfg: &RunConfig,
    lo: u32,
    hi: u32,
    metrics: &[&dyn metric::Metric],
    on_cell: &mut dyn FnMut(CellResult),
) {
    // `otb run` validates OTB_CELLS before the gateway launches. If an invalid scope still arrives,
    // nothing is walked: running the whole grid instead would measure a scope nobody asked for.
    match crate::ingress::cells_from(std::env::var("OTB_CELLS").ok().as_deref(), &cfg.dialects) {
        Ok(cells) => run_grid_cells(cfg, lo, hi, metrics, cells.as_ref(), on_cell),
        Err(e) => eprintln!("[scope] {e} - walking no cells"),
    }
}

/// The walk over an explicit cell scope: `None` is the whole grid, `Some` only the named
/// `ingress>egress` cells. Cells outside the scope are not probed and not emitted at all - an absent
/// cell is how a snapshot records a scoped run (see site/snapshots.mjs), never a verdict.
pub fn run_grid_cells(
    cfg: &RunConfig,
    lo: u32,
    hi: u32,
    metrics: &[&dyn metric::Metric],
    cells: Option<&std::collections::BTreeSet<String>>,
    on_cell: &mut dyn FnMut(CellResult),
) {
    let in_scope = |id: &CellId| cells.is_none_or(|s| s.contains(&id.to_string()));
    let egresses = cfg.egress_dialects();
    let total_cells = match cells {
        None => cfg.dialects.len() * egresses.len(),
        Some(s) => s.len(),
    };
    let total = total_cells;
    let mut done = 0usize;
    // Set when a mid-grid restart FAILED: from that point the harness cannot vouch for the
    // gateway's state (it may be up but half-configured), so every remaining cell is recorded as
    // untestable naming our failure instead of being measured into a false gateway verdict.
    let mut restart_poisoned: Option<String> = None;
    for eg in &egresses {
        for ing in &cfg.dialects {
            let id = CellId::new(ing.as_str(), eg.as_str());
            if !in_scope(&id) {
                continue;
            }
            done += 1;
            if let Some(why) = &restart_poisoned {
                eprintln!("[cell {done}/{total}] {id}: untestable (harness: restart failed earlier in the grid)");
                on_cell(CellResult {
                    outcome: CellOutcome::untestable(id, why.clone()),
                    metrics: None,
                    series: None,
                    timings_s: None,
                    reverify: Default::default(),
                    upstream_transport: None,
                });
                continue;
            }
            // A CELL THE MANIFEST DECLARES OUT OF SCOPE, OR THE RIG CANNOT POSE, IS NEVER PROBED.
            // Checked before `probe_cell` runs at all: sending the request and then discarding its
            // status is not the same as never sending it, because a global auth gate or rate limiter
            // still answers with a real status that has nothing to do with this specific pairing -
            // see `RunConfig::matrix`'s own doc for why that status must never be graded.
            if crate::manifest::is_untestable_cell(&cfg.untestable_cells, ing.as_str(), eg.as_str())
            {
                let note = if cfg.untestable_note.is_empty() {
                    "the rig cannot pose this pairing".to_string()
                } else {
                    cfg.untestable_note.clone()
                };
                // ONE LINE PER CELL, TO STDERR, AS IT IS DECIDED - not buffered until the grid
                // finishes. A box that dies mid-run leaves this trail in .run.log for whatever it
                // reached, and a live run can be tailed for real progress instead of going dark
                // until the sentinel lands.
                eprintln!("[cell {done}/{total}] {id}: untestable");
                on_cell(CellResult {
                    outcome: CellOutcome::untestable(id, note),
                    metrics: None,
                    series: None,
                    timings_s: None,
                    reverify: Default::default(),
                    upstream_transport: None,
                });
                continue;
            }
            if crate::manifest::matrix_declared_capable(&cfg.matrix, ing.as_str(), eg.as_str())
                == Some(false)
            {
                let declared_note = if ing.is_inbound_only() {
                    &cfg.inbound_note
                } else {
                    &cfg.matrix_note
                };
                let note = if declared_note.is_empty() {
                    format!(
                        "{} is not one of this gateway's declared capable pairings",
                        id
                    )
                } else {
                    declared_note.clone()
                };
                eprintln!("[cell {done}/{total}] {id}: not_configurable");
                on_cell(CellResult {
                    outcome: CellOutcome::not_configurable(id, note),
                    metrics: None,
                    series: None,
                    timings_s: None,
                    reverify: Default::default(),
                    upstream_transport: None,
                });
                continue;
            }
            // THE RIG IS RE-CONFIRMED FOR EVERY CELL, not once for the whole grid.
            //
            // `mock_healthy` is what lets `persistent_transient_verdict` answer NotVerified: when the
            // rig cannot vouch for itself, nothing observed is attributable to the gateway. Reading
            // it once before a grid that runs for hours defeated exactly that. busbar's 36 cells take
            // about ninety minutes; a mock that degraded at cell five left every cell after it graded
            // as though the rig were confirmed fine, so its failures became the gateway's verdict -
            // the same inversion as counting our own port exhaustion as a refusal, just with a
            // longer fuse.
            //
            // One request per cell against a mock that is answering hundreds of thousands. The cost
            // is not worth thinking about; the wrong verdict is.
            let healthy = mock_healthy(cfg);
            if !healthy {
                eprintln!("[cell {done}/{total}] {id}: the mock did not answer its own health check - nothing observed here is attributable to the gateway");
            }
            // The mock's TLS count for this egress before the probe; read again after it, the two
            // say whether the gateway reached the mock over HTTPS (`upstream_transport`).
            let tls_before = crate::egress::tls_count(cfg.mock_addr, eg.as_str());
            let mut served = probe_cell(cfg, &id, healthy);
            // A GATEWAY THAT DIED TAKES THE REST OF THE GRID WITH IT, UNLESS SOMETHING RESTARTS IT.
            //
            // The retry budget inside `probe_cell` outlasts a gateway that is merely busy. It cannot
            // outlast one that is gone: nothing between cells restarts the process, so the first
            // death forfeits every remaining cell as untestable. plano published one measured cell
            // and two "no connection to the gateway: Connection refused" in both the dd26a54 and
            // 8f2af5d field runs - the same shape twice, the whole grid after the first cell lost to
            // a process that was not there any more.
            //
            // The harness owns this gateway's lifetime (that is what `relaunch` IS - the memory
            // group already stops and starts it every cell), so when the connection is refused after
            // the budget, bring it back and ask once more. Cheap when it works, and when it does not
            // the cell records exactly what it recorded before.
            if let (Served::Untestable(ref why), Some(spec)) = (&served, cfg.relaunch.as_ref()) {
                if why.contains(NO_CONNECTION_PREFIX) {
                    eprintln!("[cell {done}/{total}] {id}: {why} - restarting the gateway before writing off the rest of the grid");
                    match restart_to_rest_with_companions(
                        spec,
                        &cfg.relaunch_companions,
                        &cfg.relaunch_launcher,
                        &cfg.relaunch_commands,
                    ) {
                        Ok(()) => {
                            served = probe_cell(cfg, &id, healthy);
                            eprintln!(
                                "[cell {done}/{total}] {id}: after restart, {}",
                                if served.is_measurable() {
                                    "it answers"
                                } else {
                                    "still not answering"
                                }
                            );
                        }
                        // A FAILED RESTART POISONS EVERYTHING AFTER IT. The stop may have half
                        // succeeded, the relaunch may be up with its post-boot configuration
                        // half-replayed - a gateway that ANSWERS while misconfigured, which is the
                        // worst state to keep measuring: every later cell's failure would publish
                        // as the gateway's own. The cell keeps its honest verdict; the rest of the
                        // grid is marked untestable naming OUR failure, and the probe loop stops
                        // asking a gateway whose state the harness can no longer vouch for.
                        Err(e) => {
                            eprintln!(
                                "[cell {done}/{total}] {id}: the gateway could not be restarted: {e} - refusing to measure the rest of the grid against an unvouched process"
                            );
                            restart_poisoned = Some(format!(
                                "a mid-grid restart failed ({e}), so the harness can no longer vouch for the gateway's state; measuring on would publish our failure as the gateway's"
                            ));
                        }
                    }
                }
            }
            let upstream_transport = crate::egress::transport_for(
                tls_before,
                crate::egress::tls_count(cfg.mock_addr, eg.as_str()),
                served.is_measurable(),
            );
            // THE ENGINE, IN TWO LINES: if the cell is served, run every metric on it. The list of
            // metrics lives in one place (`metric::METRICS`) rather than being reached for here, so
            // a measurement cannot be implemented, tested, and then silently never taken.
            // RE-VERIFY BEFORE MEASURING, not after. The metrics drive millions of requests through
            // the same recorder the check reads, so a reset afterwards would be racing an eight
            // minute memory window, and the recorder's `body_ok` only ever describes the LAST body it
            // saw. One request, on a cleared recorder, with nothing else in flight.
            let reverify = if served.is_measurable() {
                reverify_with_retry(
                    || crate::reverify::reverify_cell(cfg, &id, *ing),
                    REVERIFY_RETRY_PAUSE,
                    &id,
                )
            } else {
                Default::default()
            };
            // A cell whose egress was REFUTED twice is not served: it answered over a wire that is
            // not this pairing, so it is recorded failed with the refutation as its evidence and is
            // never measured.
            served = served_after_reverify(served, &reverify);
            let (metrics, series, timings) = if served.is_measurable() {
                let ctx = metric::CellCtx {
                    cfg,
                    id: &id,
                    dialect: *ing,
                    min_conc: lo,
                    max_conc: hi,
                };
                let (m, s, t) = metric::process_cell_with(&ctx, metrics);
                // WHERE THE CELL'S TIME WENT, on one greppable line. A run that is slower than the
                // last one is otherwise unanswerable from the artifact: the total says a cell took
                // thirteen minutes and nothing says whether that was the TTFT samples, a stream
                // ladder reaching a higher rung, or the gateway itself.
                let mut by_cost: Vec<_> = t.iter().collect();
                by_cost.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(std::cmp::Ordering::Equal));
                let total: f64 = t.values().sum();
                let breakdown = by_cost
                    .iter()
                    .map(|(name, secs)| format!("{name}={secs:.1}s"))
                    .collect::<Vec<_>>()
                    .join(" ");
                // `[cost]`, NOT `[cell]`. The status board parses `[cell N/M] <id>: <verdict>` and
                // counts anything whose verdict is not a cheap outcome as a served cell, so emitting
                // the breakdown under that prefix made every measured cell count twice - "10/8
                // served" and an ETA of zero on a gateway still running. A diagnostic line that
                // corrupts the progress display is worse than no diagnostic line.
                eprintln!("[cost {done}/{total_cells}] {id}: {total:.1}s total | {breakdown}");
                (Some(m), Some(s), Some(t))
            } else {
                (None, None, None)
            };
            let outcome = match served {
                Served::Yes => CellOutcome::served(id),
                Served::No(v, ev) => {
                    let n = match &reverify {
                        crate::reverify::Reverified {
                            verified: Some(false),
                            note,
                        } => format!(
                            "probed and answered HTTP {}, but egress re-verification failed on both \
                             attempts: {}",
                            ev.status,
                            note.as_deref().unwrap_or("no evidence was recorded")
                        ),
                        _ if (200..300).contains(&ev.status) => format!(
                            "probed and answered HTTP {}, but the body is not a usable {} response \
                             (see body_snippet)",
                            ev.status, id.ingress
                        ),
                        _ => format!("probed and answered {} (HTTP {})", v.token(), ev.status),
                    };
                    CellOutcome::not_served(id, v, ev, n)
                }
                Served::Untestable(r) => CellOutcome::untestable(id, r),
                Served::NotConfigurable(r) => CellOutcome::not_configurable(id, r),
                Served::UnprobedAuth(ev) => CellOutcome::unprobed_auth(id, ev),
            };
            let label = match &outcome.served {
                Served::Yes => "served".to_string(),
                Served::No(v, ev) => format!("{} (HTTP {})", v.token(), ev.status),
                Served::Untestable(_) => "untestable".to_string(),
                Served::NotConfigurable(_) => "not_configurable".to_string(),
                Served::UnprobedAuth(ev) => format!("unprobed_auth (HTTP {})", ev.status),
            };
            eprintln!("[cell {done}/{total}] {}: {label}", outcome.id);
            on_cell(CellResult {
                outcome,
                metrics,
                series,
                timings_s: timings,
                reverify,
                upstream_transport,
            });
        }
    }
}

/// A 2xx body every test fixture can serve that is a valid response for the openai, anthropic,
/// gemini and cohere ingress dialects at once (each validator reads only its own fields), so a fixture
/// that stands in for "a gateway that serves" passes `Dialect::nonstream_response_problem`.
#[cfg(test)]
pub(crate) const TEST_PROTOCOL_OK: &str = r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}],"content":[{"type":"text","text":"ok"}],"candidates":[{"content":{"parts":[{"text":"ok"}]}}],"message":{"content":[{"type":"text","text":"ok"}]}}"#;

/// A minimal `RunConfig` for tests across this crate, mirroring `manifest::test_fixture` (one place
/// to add a field, not one per call site). `matrix`/`untestable_cells` empty: undeclared, so every
/// cell is probed unless a test overrides them via struct-update syntax.
#[cfg(test)]
pub(crate) fn test_fixture(gw: SocketAddr, mock: SocketAddr) -> RunConfig {
    RunConfig {
        // The test fixture pins nothing, so it declares no cores: utilisation is absent rather than
        // a figure borrowed from whatever else the test host happens to be running.
        gw_cores: String::new(),
        gateway_addr: gw,
        mock_addr: mock,
        model: "m".into(),
        egress_models: Default::default(),
        auth: "dummy".into(),
        dialects: vec![Dialect::Openai],
        sweep_duration_s: 1,
        probe_timeout: Duration::from_secs(2),
        load_cores: None,
        static_headers: Vec::new(),
        egress_headers: Default::default(),
        runtime: crate::manifest::Runtime::Native {
            proc_match: "test-fixture".into(),
        },
        companion_runtimes: Vec::new(),
        declared_path: String::new(),
        cell_paths: Default::default(),
        matrix: Vec::new(),
        matrix_note: String::new(),
        inbound_note: String::new(),
        untestable_cells: Vec::new(),
        untestable_note: String::new(),
        relaunch: None,
        relaunch_companions: Vec::new(),
        relaunch_commands: Vec::new(),
        relaunch_launcher: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    /* THE DRAIN WAITS ON A CONDITION, AND THE CONDITION HAS TO BE REACHABLE.

    A settle that can never be satisfied turns the 60s backstop into the schedule: 1,647 windows
    above the free-below threshold would become 27 HOURS of waiting in a field run. The tolerance
    is what keeps it reachable on a box that is never perfectly idle, so it is asserted directly. */
    #[test]
    #[allow(clippy::erasing_op)] // clippy 1.98: the idle-box arithmetic is spelled out on purpose
    fn the_drain_target_is_reachable_on_a_box_that_is_never_perfectly_idle() {
        // The baseline is the cell's own starting count, scaled - not a number chosen here. A box
        // that starts with 200 sockets in TIME_WAIT must not be asked to return to 0.
        let quiet = 200u64;
        let target = quiet * STREAM_SETTLE_TW_TOLERANCE + 64;
        assert!(
            target > quiet,
            "the target must sit ABOVE the level the cell started at"
        );
        // The mock and the load generator hold their own sockets throughout, so a window that closes
        // cleanly still leaves the box above where it began. That has to read as drained.
        assert!(
            quiet + 100 <= target,
            "ordinary residue still counts as drained"
        );
        // And a box still holding thousands of dying sockets from a c=8,192 window does NOT.
        assert!(
            quiet + 8_000 > target,
            "a real backlog is not mistaken for quiet"
        );

        // An idle box reads 0 and must still get a usable target rather than an impossible one.
        assert_eq!(
            0 * STREAM_SETTLE_TW_TOLERANCE + 64,
            64,
            "an idle box still has headroom"
        );
    }

    /* AND THE BACKSTOP IS ONE TIME_WAIT GENERATION, which is the point of the number. It was 10s,
    deliberately UNDER TIME_WAIT, and the board showed cells failing rungs they had already carried
    after 4-5s of it. A closed socket cannot need longer than a generation; past that the host is
    broken rather than busy. */
    #[test]
    #[allow(clippy::assertions_on_constants)] // clippy 1.98: deliberate constant checks
    fn the_settle_backstop_covers_a_full_time_wait_generation() {
        assert!(
            STREAM_SETTLE_MAX_MS >= 60_000,
            "a backstop under one TIME_WAIT generation cannot absorb the residue it exists for"
        );
        // The poll has to be fine enough that a small rung's wait is milliseconds, not seconds: the
        // whole gain over the old fixed sleep is that a rung which drains at once stops paying.
        assert!(
            STREAM_SETTLE_POLL_MS <= 100,
            "a coarse poll would reintroduce the fixed cost this replaced"
        );
    }

    /* THE FLOOR FALLBACK'S GATE, which decides whether a cell publishes a conservative number or an
    absence. The fallback re-measures on the SAME host that just failed several rungs, so it is
    only meaningful when the host was not the suspect - and the flattering direction of this error
    (publishing a figure where honesty published none) is the one nobody would catch. */
    #[test]
    fn floor_fallback_only_where_the_host_is_not_the_suspect() {
        // The search ran out of room or budget: the gateway and the rig are both innocent so far, and
        // the rung the cell already carried is a real, conservative result.
        assert!(StreamStop::BudgetExhausted.floor_fallback_ok());
        assert!(StreamStop::FloorReached { last: 4193 }.floor_fallback_ok());
        assert!(StreamStop::SteppedRungFailed { at: 4193 }.floor_fallback_ok());

        // OUR instrument is the variable. A number taken on a host we have just accused would be
        // exactly the attribution error the enum exists to prevent.
        assert!(!StreamStop::RigRanShort {
            measured: 1,
            wanted: 3
        }
        .floor_fallback_ok());
        assert!(!StreamStop::WindowUnavailable { at: 4096 }.floor_fallback_ok());
        assert!(!StreamStop::ReconfirmationUnresolved {
            at: 4096,
            proven: 4096
        }
        .floor_fallback_ok());
        assert!(!StreamStop::RestartFailed {
            at: 4096,
            proven: 4096
        }
        .floor_fallback_ok());

        // And a gateway that had to be restarted is no longer the process the sweep measured, so
        // whatever a fresh one carries is not this cell's ceiling. "It does not recover" is the
        // finding and must not be overwritten by a number.
        assert!(!StreamStop::GatewayDidNotRecover {
            at: 8192,
            proven: 4096,
            restart_cleared: true
        }
        .floor_fallback_ok());
        assert!(!StreamStop::GatewayDidNotRecover {
            at: 8192,
            proven: 4096,
            restart_cleared: false
        }
        .floor_fallback_ok());
    }

    /* AND THE FLOOR STILL HAS TO EARN IT. The fallback publishes only what the same majority rule
    every other repeated measurement uses would publish, so a floor that wins one window of three -
    the shape that made the bisected rung unpublishable in the first place - stays unpublished. */
    #[test]
    fn the_floor_is_published_only_on_the_same_majority_every_other_rate_needs() {
        assert!(stream_ceiling_confirmed(3, 3), "three of three holds");
        assert!(stream_ceiling_confirmed(3, 2), "two of three is a majority");
        assert!(
            !stream_ceiling_confirmed(3, 1),
            "one of three is the busbar c=5,652 shape"
        );
        assert!(
            !stream_ceiling_confirmed(3, 0),
            "none of three publishes nothing"
        );
        assert!(
            !stream_ceiling_confirmed(2, 2),
            "a short window set is not a confirmation"
        );
    }

    #[test]
    fn the_stream_bound_is_physical_and_the_runaway_cap_never_participates() {
        // A CAP CHOSEN NEAR WHERE MEASUREMENTS LIVE BECOMES PART OF THE MEASUREMENT. The first version
        // of this bound was a constant 4096, picked because no gateway had cleanly exceeded c=2178.
        // The field's own sweeps said otherwise - apisix sustained c=16384 with ZERO stalls and every
        // window passing, litellm-rust c=6144, aisix c=4096 - so it would have clipped three gateways
        // and published a smaller rung as their peak. A wrong number is worse than an honest hole.
        //
        // The real stopping condition is measured (see
        // `search::a_ladder_that_ends_on_failing_rungs_publishes_the_best_passing_rung`). The cap here
        // is only a runaway backstop, and these assertions are what keep it from quietly becoming
        // anything more.
        let bench_box_fds = 1_048_576;
        let bench_box_ports = 32_768;
        assert_eq!(
            super::stream_ceiling_from(bench_box_fds, bench_box_ports),
            bench_box_ports,
            "the PHYSICAL bound must decide it - with descriptors raised far above the port range, \
             the port range is the answer and the runaway cap must not be visible in it"
        );
        // WHAT THE BACKSTOP IS FOR, asserted through the function rather than against the constant.
        // This was `STREAM_RUNAWAY_CAP >= 4 * 16_384`, which clippy correctly called a constant
        // assertion: both sides are compile-time literals, so it could never fail at runtime - a dead
        // gate in the very test written to keep a cap honest. Driving the derivation with no physical
        // limit at all shows the backstop is the thing that stops it, and that it sits several
        // doublings above the highest rung the field has cleanly sustained (apisix, c=16384).
        let unbounded_host = super::stream_ceiling_from(u32::MAX, u32::MAX);
        assert_eq!(
            unbounded_host,
            super::STREAM_RUNAWAY_CAP,
            "with no physical limit the runaway backstop must be what bounds the ladder"
        );
        assert!(
            unbounded_host >= 4 * 16_384,
            "the backstop must sit far above the highest rung the field has cleanly sustained \
             (apisix, c=16384), or it is a measurement bound wearing a safety label: {unbounded_host}"
        );
        // Descriptors still bind when they are genuinely the smaller number: a stock 1024-descriptor
        // box must not be asked for thousands of held-open streams, each costing one descriptor on the
        // rig, one on the gateway and one on the mock.
        assert!(
            super::stream_ceiling_from(1024, bench_box_ports) <= 512,
            "a stock descriptor limit is a real bound and must still bite"
        );
        let streams = super::stream_connection_ceiling();
        assert!(
            streams >= 1,
            "a ceiling of zero would measure nothing: {streams}"
        );
        assert!(
            streams.is_power_of_two(),
            "the ladder doubles, so a ceiling off the ladder is never actually reached: {streams}"
        );
    }

    // A REFERENCE MUST REST ON AS MANY WINDOWS AS THE NUMBER IT JUDGES.
    //
    // `stream_fps_at` takes WINDOWS_PER_RUNG windows and medians the clean ones - but `stats::median`
    // returns a value whenever its input is non-empty, so ONE clean window out of three still produced
    // a published reference. That is the single-sample bar the median was added to remove, still live
    // inside the fix for it.
    //
    // The direction is what makes it costly: an UNDERSTATED reference is what suppresses a gateway's
    // real number. The observation then clears it by more than IMPOSSIBLE_FACTOR and a measured figure
    // is discarded as unvouchable - which is how seven gateway/metric pairs on the 2026-07-29 board
    // published nothing at all.
    #[test]
    fn a_rig_reference_needs_a_full_set_of_clean_windows() {
        let want = crate::search::WINDOWS_PER_RUNG;
        // The rule as the function applies it: fewer clean windows than a rung is measured with means
        // no reference, however many of them happened to be fast.
        let enough = |clean: usize| clean >= want;
        assert!(
            !enough(1),
            "one clean window is the bar the median was supposed to raise"
        );
        assert!(
            !enough(want - 1),
            "one short is still short of what the observation rests on"
        );
        assert!(
            enough(want),
            "a full set is the same bar every other rate on the board meets"
        );
        assert!(enough(want + 1), "and more is fine");
    }

    // A PACING INTERVAL OF ZERO WOULD FAIL EVERY STREAM ON THE BOARD.
    //
    // `stall_bound_us()` is this interval times STREAM_STALL_MULTIPLIER, so a parsed 0 makes the stall
    // bound 0 and EVERY inter-frame gap counts as a stall - including a gap of nothing. Both stream
    // metrics would then fail on every rung of every cell, and the artifact would read that as thirteen
    // gateways going quiet rather than as one bad environment variable.
    #[test]
    fn a_zero_pacing_interval_is_refused_in_favour_of_the_default() {
        // Driven through the parse+filter chain this function uses, since the function itself reads a
        // process-global the test suite shares.
        let read = |raw: &str| -> u64 {
            raw.trim()
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
                .unwrap_or(20)
        };
        assert_eq!(
            read("0"),
            20,
            "zero is not a pace and must fall back to the default"
        );
        assert_eq!(read("  0  "), 20, "including with whitespace around it");
        assert_eq!(read("40"), 40, "a real value is still honoured");
        assert_eq!(
            read(" 40 "),
            40,
            "and still trimmed, matching the mock's own reader"
        );
        assert_eq!(
            read("nonsense"),
            20,
            "and an unparseable value still defaults"
        );
        assert!(
            super::stream_pacing_interval_ms() > 0,
            "the live reader can never return zero"
        );
    }

    // ONE LUCKY WINDOW MUST NOT BECOME A CONFIRMED STREAM CEILING.
    //
    // The confirmation loop opens `held = 1, total = 1` because the bisection's own winning window is
    // a real vote, then takes WINDOWS_PER_RUNG-1 repeats. A repeat that cannot RUN is skipped WITHOUT
    // incrementing `total`, so two absent repeats left 1 of 1 - and the majority test alone reads that
    // as a pass, publishing the single unrepeated window as the ceiling plus its own raw fps as
    // streams_sustained_fps. Both absent paths (RigExhausted on ports/descriptors, a panicked lane)
    // bite hardest at the top rung, which is exactly where the published number comes from.
    //
    // `confirm_ceiling` refuses the same input on the throughput side and explains that one lucky
    // window is how a sustained figure lands ABOVE the peak from the same sweep. The stream copy kept
    // the majority half and dropped the minimum-window half, while its comment claimed to run "the
    // same majority rule" - true only of the half that survived.
    #[test]
    fn a_stream_ceiling_needs_as_many_windows_as_any_other_rung() {
        let n = crate::search::WINDOWS_PER_RUNG;
        assert!(
            !super::stream_ceiling_confirmed(1, 1),
            "1 of 1 is the bisection's own window with both repeats absent - not a confirmation"
        );
        assert!(
            !super::stream_ceiling_confirmed(2, 2),
            "2 of 2 is still short of a climb rung: one absent repeat must not lower the bar"
        );
        // A full set that genuinely held publishes.
        assert!(
            super::stream_ceiling_confirmed(n, n),
            "every window held: publish"
        );
        // A full set with a real majority publishes; a real minority does not. This is the half that
        // already worked, asserted so a fix to the other half cannot quietly remove it.
        assert!(
            super::stream_ceiling_confirmed(3, 2),
            "2 of 3 held is a majority"
        );
        assert!(!super::stream_ceiling_confirmed(3, 1), "1 of 3 held is not");
    }

    // A WINDOW THAT LOST LANES MUST BE DISCARDED, LOUDLY.
    //
    // This rule cost a four-hour run every cpu_fps number it should have produced, and left nothing
    // to diagnose it with. A panicked lane was dropped on the floor - no count, no message - and
    // when every lane went, `streams == 0` returned `None` through the ONE refusal in that function
    // that said nothing. The visible symptom was a metric that took 0.0s and published an absence,
    // on every streamable cell, with no line anywhere in the log or the artifact explaining why.
    //
    // The subtler half is why survivors are not good enough: `streams` and `expected_frames` are
    // both accumulated per surviving lane, so a panicked lane leaves the numerator AND the
    // denominator. A window that lost half its lanes reported the survivors' delivery ratio as the
    // whole window's and passed the gate on it - flattered by the removal of its own failures.
    #[test]
    fn a_window_that_lost_lanes_is_refused_and_says_so() {
        let why = super::window_refusal(4, 60, 64).expect("lost lanes must refuse the window");
        assert!(
            why.contains("PANICKED"),
            "the refusal must name the fault: {why}"
        );
        assert!(
            why.contains('4') && why.contains("64"),
            "and must quantify it - how many of how many: {why}"
        );

        // Even ONE lost lane. The survivors' ratio is not this window's ratio, and there is no
        // threshold below which a measurement may quietly describe a different window than it ran.
        assert!(
            super::window_refusal(1, 63, 64).is_some(),
            "one lost lane still means the window did not run at the concurrency it claims"
        );

        // Nothing came back at all, nothing panicked: unmeasured, and it must still SAY so rather
        // than returning in silence the way the old path did.
        let why = super::window_refusal(0, 0, 8).expect("an empty window must refuse");
        assert!(why.contains("no streams"), "{why}");

        // And the case that must still be PUBLISHED: every lane came home. A refusal rule that
        // refuses everything is as useless as one that refuses nothing.
        assert_eq!(
            super::window_refusal(0, 64, 64),
            None,
            "a whole window is a real measurement and must not be thrown away"
        );
        assert_eq!(super::window_refusal(0, 1, 1), None);
    }

    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    pub(super) fn cfg_for(gw: SocketAddr, mock: SocketAddr) -> RunConfig {
        test_fixture(gw, mock)
    }

    // ---- restart_to_rest must not leak the process it replaces --------------------------------

    /// `ps -o state=` reports a zombie as `Z` on both Linux and macOS. Empty output (or a nonzero
    /// exit) means the OS has no process table entry for that pid at all.
    fn ps_state(pid: u32) -> String {
        std::process::Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    /// A native "gateway" that actually listens, so `wait_until_ready` (real TCP, inside
    /// `restart_to_rest`) has something honest to observe - a marker unique to this test process so
    /// `pkill -f`/`pgrep -f` can never match an unrelated process on a shared runner.
    fn listening_native_spec(port: u16, marker: &str) -> crate::launch::LaunchSpec {
        let script = "import socket,sys
s=socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', int(sys.argv[1])))
s.listen(1)
while True:
    conn, _ = s.accept()
    conn.close()
";
        crate::launch::LaunchSpec {
            runtime: crate::manifest::Runtime::Native {
                proc_match: marker.to_string(),
            },
            kind: crate::launch::LaunchKind::Native {
                binary: "python3".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    port.to_string(),
                    marker.to_string(),
                ],
                env: vec![],
                env_unset: vec![],
            },
            cores: "0".into(),
            port,
            ready_budget: Duration::from_secs(5),
            boot_backoff: Duration::from_millis(100),
            pre_launch: None,
        }
    }

    // THE DEFECT THIS GUARDS AGAINST. `restart_to_rest` used to build a throwaway `RealLauncher` on
    // every call, so the `Child` it spawned was dropped the moment the function returned. The NEXT
    // restart's `pkill` then killed a process nothing could `wait()` on: a zombie, once per served
    // cell, for the whole run. Two restarts against the SAME persistent launcher must not leave the
    // FIRST process a zombie once the second has replaced it.
    #[test]
    fn restart_to_rest_reaps_the_process_it_replaces() {
        // `build_invocation` pins a native gateway with `taskset`, which is Linux-only. The field
        // runs on Linux and so does CI, so this exercises the real launch path there; on a
        // developer's macOS box there is nothing to pin with and the launch would fail for a reason
        // that has nothing to do with reaping. Say so out loud rather than failing on it: a test
        // that reports red for the wrong reason gets ignored, and an ignored test is not a gate.
        if std::process::Command::new("sh")
            .args(["-c", "command -v taskset"])
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            eprintln!("skipping restart_to_rest_reaps_the_process_it_replaces: no taskset on this platform (the field and CI are Linux, where this runs for real)");
            return;
        }
        let marker = format!("otb-test-restart-to-rest-{}", std::process::id());
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port to pick one");
            l.local_addr().expect("addr").port()
        };
        let spec = listening_native_spec(port, &marker);
        let launcher: std::sync::Mutex<crate::launch::RealLauncher> = Default::default();

        restart_to_rest(&spec, &launcher, &[]).expect("the first restart must come up");
        let pid1 = launcher
            .lock()
            .expect("lock")
            .native_pid()
            .expect("a native child must be tracked");

        restart_to_rest(&spec, &launcher, &[]).expect("the second restart must come up");

        assert!(
            !ps_state(pid1).contains('Z'),
            "the process the second restart replaced must be reaped, not left as a zombie; ps state was {:?}",
            ps_state(pid1)
        );

        let _ = crate::supervise::stop_and_wait(&spec.runtime, spec.port, Duration::from_secs(5));
    }

    // THE UNCONFIGURED-RELAUNCH DEFECT THIS GUARDS AGAINST. A gateway with no config file is
    // configured through its own admin API by the manifest's `commands`, run once after the initial
    // launch. For docker a stop is `docker rm -f`, so the database those commands wrote dies with
    // the container - and `restart_to_rest` relaunched WITHOUT replaying them. On the 2026-07-28
    // board one-api lost its three channels at the memory group's restart: throughput (measured
    // before it) published real numbers, and streaming + added latency (measured after it) failed
    // 100%, publishing the missing configuration as the gateway's own failure. The restart must
    // replay the commands, and a command that fails must fail the restart: a half-configured
    // gateway answering probes is worse than a down one.
    #[test]
    fn restart_to_rest_replays_the_post_boot_commands_and_fails_when_they_do() {
        if std::process::Command::new("sh")
            .args(["-c", "command -v taskset"])
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            eprintln!("skipping restart_to_rest_replays_the_post_boot_commands_and_fails_when_they_do: no taskset on this platform");
            return;
        }
        let marker = format!("otb-test-restart-commands-{}", std::process::id());
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port to pick one");
            l.local_addr().expect("addr").port()
        };
        let spec = listening_native_spec(port, &marker);
        let launcher: std::sync::Mutex<crate::launch::RealLauncher> = Default::default();

        // A witness file only the replayed command writes: its existence IS the replay.
        let witness = std::env::temp_dir().join(format!("{marker}.witness"));
        let _ = std::fs::remove_file(&witness);
        let write = format!("touch {}", witness.display());
        restart_to_rest(&spec, &launcher, &[write])
            .expect("a restart whose post-boot command succeeds must come up");
        assert!(
            witness.exists(),
            "the restart must REPLAY the post-boot commands, not just relaunch the process"
        );
        let _ = std::fs::remove_file(&witness);

        // And a failing command is the restart failing, loudly, naming the command.
        let err = restart_to_rest(&spec, &launcher, &["false".to_string()])
            .expect_err("a failing post-boot command must fail the restart");
        assert!(
            err.contains("post-boot configuration failed"),
            "the error must name the configuration stage, got: {err}"
        );

        let _ = crate::supervise::stop_and_wait(&spec.runtime, spec.port, Duration::from_secs(5));
    }

    // THE COLLAPSED EGRESS AXIS THIS PREVENTS. Most gateways choose the upstream from the model name
    // in the request, so a grid that sends one fixed model sends a byte-identical request for all six
    // egress columns of a row. Every column reaches the SAME upstream, and the artifact publishes six
    // translation cells for one measurement the gateway was never asked to perform. The axis reads as
    // measured and is not.
    #[test]
    fn every_egress_column_asks_for_its_own_model() {
        let a = "127.0.0.1:1".parse().expect("addr");
        let mut cfg = test_fixture(a, a);
        cfg.model = "canonical".into();
        cfg.egress_models = [("anthropic".to_string(), "claude-x".to_string())]
            .into_iter()
            .collect();

        assert_eq!(
            model_for(&cfg, "anthropic"),
            "claude-x",
            "the column's own name must be sent"
        );
        // An egress the manifest names nothing for falls back to the declared model: right for a
        // single-upstream gateway, and for the column whose canonical name already IS that model.
        assert_eq!(model_for(&cfg, "openai"), "canonical");
    }

    // The model rides in the PATH for two of the six dialects, so a per-egress model that never
    // reached `path_for` would still collapse those columns even with the body correct.
    #[test]
    fn a_path_that_embeds_the_model_embeds_the_egress_columns_model() {
        let a = "127.0.0.1:1".parse().expect("addr");
        let mut cfg = test_fixture(a, a);
        cfg.model = "canonical".into();
        cfg.egress_models = [("bedrock".to_string(), "vendor.model-v1:0".to_string())]
            .into_iter()
            .collect();

        let p = path_for(&cfg, Dialect::Bedrock, "bedrock");
        assert!(
            p.contains("vendor.model-v1:0"),
            "bedrock's path must carry its own column's model: {p}"
        );
        assert!(
            !p.contains("canonical"),
            "the declared model must not leak into another column: {p}"
        );
    }

    /// An SSE "gateway" whose behaviour is scripted per CONNECTION: the `pass` predicate is handed
    /// the 1-based accept-order index of each connection, and a passing connection streams the full
    /// frame budget while a failing one delivers a single frame and closes (a delivery shortfall,
    /// which fails the streams gate without counting as an errored stream). Windows run one after
    /// another and every lane of a window connects before the next window starts, so accept order
    /// maps connections to windows deterministically.
    fn sse_ladder_server(pass: impl Fn(usize) -> bool + Send + Sync + 'static) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        let pass = std::sync::Arc::new(pass);
        std::thread::spawn(move || {
            let mut conn_no = 0usize;
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                conn_no += 1;
                let n = conn_no;
                let pass = std::sync::Arc::clone(&pass);
                std::thread::spawn(move || {
                    let mut b = [0u8; 8192];
                    let _ = c.read(&mut b);
                    let _ =
                        c.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n");
                    // Openai-shaped, like `serve_sse` and like the mock: a role head that carries no
                    // token, then content deltas. The delivery gate counts CONTENT frames, so a
                    // ladder of bare `data: f0` events would fail every rung for the wrong reason.
                    let _ = c.write_all(
                        b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                    );
                    let frames = if pass(n) {
                        crate::metric::STREAM_FRAME_BUDGET
                    } else {
                        1
                    };
                    for i in 0..frames {
                        // STOP AT THE FIRST WRITE THAT FAILS. A dropped lane times out per write, so
                        // pushing all 64 frames anyway held the lane ~16s (64 x 250ms) and the
                        // in-flight count never came back down - the simulator's own backlog, read as
                        // the gateway being saturated.
                        if c.write_all(
                            format!(
                                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"f{i}\"}}}}]}}\n\n"
                            )
                            .as_bytes(),
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                    // Then close: a passing lane has already hit the client's frame budget, and a
                    // failing lane's early close is what makes the shortfall visible at once.
                });
            }
        });
        addr
    }

    #[test]
    fn a_stepped_down_stream_rung_whose_fresh_window_fails_never_votes_for_itself() {
        let gw = sse_ladder_server(|n| n <= 3 || n >= 16);
        let cfg = cfg_for(gw, gw);
        let id = CellId::new("openai", "openai");
        let r = sweep_streams_cell(&cfg, &id, 1, 4);
        assert_ne!(
            r.concurrency.value().copied(),
            Some(1),
            "the stepped-down rung must not publish on the strength of its own failing seed window"
        );
        /* This fixture is scripted by ACCEPT ORDER, not by concurrency. The ascent carries c=2,
        the bisection lands on c=2 (the floor), and both of its confirmation windows fail. Then
        c=1's seed fails. The floor already lost its full vote (`floor_refuted`), so a second
        confirmation would only cherry-pick the later healthy connections: nothing is published. */
        assert!(
            r.concurrency.value().is_none(),
            "a refuted floor must not be re-voted into a ceiling"
        );
        assert!(r.fps.value().is_none());
        let floor_votes: Vec<bool> = r
            .points
            .iter()
            .filter(|p| p.concurrency == 2)
            .map(|p| p.passed)
            .collect();
        assert_eq!(floor_votes, vec![true, false, false]);
        let last = r
            .points
            .last()
            .expect("the failed step-down seed is retained");
        assert_eq!(last.concurrency, 1);
        assert!(!last.passed);
    }

    // THE FLOOR FALLBACK IS A VOTE FOR A RUNG THAT NEVER HAD ONE, NOT A SECOND VOTE.
    //
    // When every bisection probe above the ascending prefix failed, the bisected ceiling IS the
    // proven floor. Its confirmation then fails, the rungs below it fail too, and the fallback used
    // to re-vote that same rung with its failed windows discarded - publishing a ceiling above rungs
    // that failed.
    #[test]
    fn a_floor_that_already_failed_its_confirmation_gets_no_second_vote() {
        let stop = StreamStop::SteppedRungFailed { at: 32 };
        assert!(
            floor_fallback_due(64, false, stop),
            "an unvoted floor gets its confirmation"
        );
        assert!(
            !floor_fallback_due(64, true, stop),
            "a floor that already lost a full confirmation must not be re-voted"
        );
        assert!(
            !floor_fallback_due(0, false, stop),
            "no floor, nothing to confirm"
        );
        assert!(
            !floor_fallback_due(64, false, StreamStop::RestartFailed { at: 32, proven: 64 }),
            "a host we could not even restart the gateway on is not one to publish from"
        );
    }

    /// A server that answers every request with a fixed status.
    fn serve(status: u16) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        let body = super::TEST_PROTOCOL_OK;
                        let r = format!(
                            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if c.write_all(r.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn a_2xx_is_served() {
        let gw = serve(200);
        let cfg = cfg_for(gw, gw);
        assert_eq!(
            probe_cell(&cfg, &CellId::new("openai", "openai"), true),
            Served::Yes
        );
    }

    /// One 200 with a fixed body, on a fresh listener.
    fn serve_once(body: &'static str) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let mut b = [0u8; 8192];
                let _ = c.read(&mut b);
                let r = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = c.write_all(r.as_bytes());
            }
        });
        addr
    }

    // An inbound-only dialect is a ROW: it is probed against every upstream column, its whole SSE run is
    // the answer the probe judges, and it never becomes a column of its own.
    #[test]
    fn an_inbound_only_dialect_is_probed_as_a_stream_and_never_becomes_a_column() {
        let gw = serve_once(concat!(
            "data: {\"type\":\"RUN_STARTED\",\"threadId\":\"bench\",\"runId\":\"bench-1\"}\n\n",
            "data: {\"type\":\"TEXT_MESSAGE_CONTENT\",\"messageId\":\"a\",\"delta\":\"ok\"}\n\n",
            "data: {\"type\":\"RUN_FINISHED\",\"threadId\":\"bench\",\"runId\":\"bench-1\"}\n\n",
        ));
        let mut cfg = cfg_for(gw, gw);
        cfg.dialects = vec![Dialect::Openai, Dialect::AgUi, Dialect::UiMessageStream];
        let ids = |rows: &[CellResult]| -> Vec<String> {
            rows.iter().map(|r| r.outcome.id.to_string()).collect()
        };
        let rows = run_grid_with(&cfg, 1, 2, &[]);
        assert_eq!(
            ids(&rows),
            ["openai>openai", "ag-ui>openai", "ui-message-stream>openai"]
        );
        assert_eq!(rows[1].outcome.served, Served::Yes, "a complete AG-UI run");
        assert!(
            matches!(rows[2].outcome.served, Served::No(Verdict::Failed, _)),
            "an AG-UI run is not a UI Message Stream: {:?}",
            rows[2].outcome.served
        );

        // Declared out, the two rows are never probed and carry their own reason, not the grid's.
        cfg.matrix = vec!["111111".into(); 6];
        cfg.matrix.extend(["000000".into(), "000000".into()]);
        cfg.matrix_note = "the six provider dialects".into();
        cfg.inbound_note = "no client-only dialect".into();
        let rows = run_grid_with(&cfg, 1, 2, &[]);
        assert_eq!(rows.len(), 3);
        for r in &rows[1..] {
            assert_eq!(
                r.outcome.served,
                Served::NotConfigurable("no client-only dialect".into())
            );
            assert!(r.metrics.is_none());
        }
    }

    // A 2xx whose body is not a usable response of the INGRESS dialect is a failed probe, the body
    // kept as evidence, and it is not retried (a real answer the gateway keeps giving).
    #[test]
    fn a_2xx_without_a_usable_ingress_response_is_a_failed_probe_with_evidence() {
        for (ingress, body) in [
            // litellm-python anthropic>openai, 2026-11-09: `content: []`.
            (
                "anthropic",
                r#"{"id":"resp_x","type":"message","role":"assistant","model":"gpt-4o-mini","usage":{"input_tokens":10,"output_tokens":2},"content":[],"stop_reason":"end_turn"}"#,
            ),
            // higress openai>cohere: the raw cohere v1 body.
            (
                "openai",
                r#"{"response_id":"x","generation_id":"x","text":"ok","finish_reason":"COMPLETE"}"#,
            ),
            ("openai", "<!doctype html><html>dashboard</html>"),
        ] {
            let gw = serve_once(body);
            let cfg = cfg_for(gw, gw);
            let (served, retry) = probe_cell_once(&cfg, &CellId::new(ingress, "openai"), true);
            assert_eq!(retry, None, "{body}");
            match served {
                Served::No(Verdict::Failed, ev) => {
                    assert_eq!(ev.status, 200);
                    assert!(
                        ev.body_snippet
                            .contains(&format!("not a response of the {ingress} dialect")),
                        "{}",
                        ev.body_snippet
                    );
                    assert!(ev.body_snippet.contains(&body[..20]), "{}", ev.body_snippet);
                }
                other => panic!("{ingress}: {body} -> {other:?}"),
            }
        }
        let gw = serve_once(r#"{"content":[{"type":"text","text":"ok"}]}"#);
        let cfg = cfg_for(gw, gw);
        assert_eq!(
            probe_cell_once(&cfg, &CellId::new("anthropic", "openai"), true).0,
            Served::Yes
        );
    }

    fn refuted() -> crate::reverify::Reverified {
        crate::reverify::Reverified {
            verified: Some(false),
            note: Some("the request landed on openai".into()),
        }
    }

    #[test]
    fn a_refuted_reverify_that_passes_on_retry_stays_served() {
        let id = CellId::new("openai", "gemini");
        let mut answers = vec![
            crate::reverify::Reverified {
                verified: Some(true),
                note: None,
            },
            refuted(),
        ];
        let mut asked = 0;
        let r = reverify_with_retry(
            || {
                asked += 1;
                answers.pop().unwrap()
            },
            Duration::ZERO,
            &id,
        );
        assert_eq!(asked, 2);
        assert_eq!(r.verified, Some(true));
        assert_eq!(served_after_reverify(Served::Yes, &r), Served::Yes);
    }

    #[test]
    fn a_reverify_refuted_twice_is_not_served_and_says_why() {
        let id = CellId::new("openai", "gemini");
        let mut asked = 0;
        let r = reverify_with_retry(
            || {
                asked += 1;
                refuted()
            },
            Duration::ZERO,
            &id,
        );
        assert_eq!(asked, 2, "retried exactly once");
        match served_after_reverify(Served::Yes, &r) {
            Served::No(Verdict::Failed, ev) => {
                assert!(ev
                    .body_snippet
                    .contains("egress not re-verified: the request landed on openai"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_proven_or_unchecked_reverify_is_asked_once_and_changes_nothing() {
        let id = CellId::new("openai", "gemini");
        for answer in [
            crate::reverify::Reverified {
                verified: Some(true),
                note: None,
            },
            crate::reverify::Reverified {
                verified: None,
                note: Some("diagonal".into()),
            },
        ] {
            let mut asked = 0;
            let r = reverify_with_retry(
                || {
                    asked += 1;
                    answer.clone()
                },
                Duration::ZERO,
                &id,
            );
            assert_eq!(asked, 1);
            assert_eq!(served_after_reverify(Served::Yes, &r), Served::Yes);
        }
        // A cell that was never served is never promoted by a passing check.
        let no = Served::Untestable("x".into());
        assert_eq!(served_after_reverify(no.clone(), &refuted()), no);
    }

    // A real error status with a healthy rig is the GATEWAY's own answer about this pairing.
    #[test]
    fn a_real_error_status_with_a_healthy_rig_is_the_gateways_answer() {
        let gw = serve(404);
        let cfg = cfg_for(gw, gw);
        let s = probe_cell(&cfg, &CellId::new("openai", "openai"), true);
        assert!(matches!(s, Served::No(..)), "got {s:?}");
    }

    // 404 and a genuine rejection (e.g. 401) must NOT carry the same verdict end to end through
    // probe_cell: a 404 means the pairing does not exist; a 401 means the gateway reached this
    // pairing and declined the specific request. Collapsing them would publish a gateway that
    // supports a pairing but rejects the probe's auth as indistinguishable from one that never
    // built the route at all.
    #[test]
    fn a_not_found_and_a_rejection_carry_different_verdicts_through_probe_cell() {
        let not_found = serve(404);
        let cfg = cfg_for(not_found, not_found);
        let s = probe_cell(&cfg, &CellId::new("openai", "openai"), true);
        assert!(
            matches!(s, Served::No(ref v, _) if *v == crate::probe::Verdict::NotConfigured),
            "404 must be NotConfigured, got {s:?}"
        );

        let rejected = serve(401);
        let cfg = cfg_for(rejected, rejected);
        let s = probe_cell(&cfg, &CellId::new("openai", "openai"), true);
        assert!(
            matches!(s, Served::No(ref v, ref ev) if *v == crate::probe::Verdict::Failed && ev.status == 401),
            "401 must be Failed with the real status carried as evidence, got {s:?}"
        );
    }

    // A WINDOW THAT COMPLETED NOTHING HAS NO TAIL LATENCY.
    //
    // The child computes its percentiles over successes only and prints 0 for an empty set, so a
    // rung where every request failed reached the sweep as `p99_us: 0` - the best tail on the
    // board, published for a collapse.
    #[test]
    fn a_child_window_with_no_successes_reports_no_percentile_rather_than_zero() {
        let line = |ok: i64, p50: i64, p99: i64| crate::loadgen::UgenStats {
            rps: 0.0,
            fail: 500,
            p50_us: p50,
            p99_us: p99,
            ok,
            rig_refused: 0,
            budget_exceeded: 0,
            spawn_failed: false,
            failure_samples: Vec::new(),
        };
        let collapsed = gen_stats_from_child(line(0, 0, 0));
        assert_eq!(collapsed.p50_us, None, "{collapsed:?}");
        assert_eq!(collapsed.p99_us, None, "{collapsed:?}");
        assert_eq!((collapsed.ok, collapsed.fail), (0, 500));

        // A window that served carries the child's percentiles through unchanged.
        let served = gen_stats_from_child(crate::loadgen::UgenStats {
            rps: 100.0,
            ..line(400, 1_200, 9_000)
        });
        assert_eq!(served.p50_us, Some(1_200));
        assert_eq!(served.p99_us, Some(9_000));
    }

    // A pairing the manifest DECLARES supported cannot turn grey by answering 404/501: that is a
    // broken cell (red), not an absent one. The undeclared case above keeps NotConfigured, and an
    // unconfirmed rig still makes the observation unattributable whatever the declaration says.
    #[test]
    fn a_supported_cell_cannot_turn_grey_when_its_route_rejects_the_request() {
        for status in [404, 501] {
            let gw = serve(status);
            let mut cfg = cfg_for(gw, gw);
            cfg.matrix = vec!["111111".into(); 6];
            let id = CellId::new("openai", "bedrock");
            let served = probe_cell(&cfg, &id, true);
            assert!(
                matches!(
                    served,
                    Served::No(crate::probe::Verdict::Failed, ref evidence) if evidence.status == status
                ),
                "a declared-supported {status} must be Failed with its evidence: {served:?}"
            );
            assert!(matches!(
                probe_cell(&cfg, &id, false),
                Served::Untestable(_)
            ));
            // A '0' declaration is not a support claim: the routing observation stands.
            cfg.matrix = vec!["000000".into(); 6];
            assert!(matches!(
                probe_cell(&cfg, &id, true),
                Served::No(crate::probe::Verdict::NotConfigured, _)
            ));
        }
    }

    // THE RED WE WOULD NOT HAVE EARNED. On a dialect whose real clients sign their requests, the
    // harness sends a bearer token and refuses to forge a signature, so a gateway that checks
    // credentials properly answers 401/403 - correctly. Publishing that as a refusal would state
    // that somebody's product does not support a pairing, on evidence that is entirely about our own
    // instrument. The SAME status on a dialect we CAN authenticate stays a real refusal, because
    // there the gateway is answering about the request rather than about our credential.
    #[test]
    fn a_refusal_of_a_credential_the_rig_cannot_sign_is_unprobed_never_a_failure() {
        for status in [401, 403] {
            let gw = serve(status);
            let cfg = cfg_for(gw, gw);

            let s = probe_cell(&cfg, &CellId::new("bedrock", "bedrock"), true);
            assert!(
                matches!(s, Served::UnprobedAuth(ref ev) if ev.status == status),
                "a signed dialect's {status} must be unprobed with its evidence, got {s:?}"
            );

            let s = probe_cell(&cfg, &CellId::new("openai", "openai"), true);
            assert!(
                matches!(s, Served::No(ref v, _) if *v == crate::probe::Verdict::Failed),
                "a dialect the rig CAN authenticate keeps {status} as a real refusal, got {s:?}"
            );
        }
    }

    // The SAME status with an unhealthy rig says nothing about the gateway, so it must not be
    // recorded as the gateway refusing. This is the rig/gateway distinction the board rests on.
    #[test]
    fn the_same_status_with_an_unhealthy_rig_is_not_blamed_on_the_gateway() {
        let gw = serve(404);
        let cfg = cfg_for(gw, gw);
        let s = probe_cell(&cfg, &CellId::new("openai", "openai"), false);
        assert!(
            !matches!(s, Served::No(..)),
            "an unconfirmed rig cannot convict the gateway: {s:?}"
        );
    }

    // Nothing listening is never the gateway's fault: it may never have been reached.
    #[test]
    fn an_unreachable_gateway_is_untestable_not_unserved() {
        let dead: SocketAddr = "127.0.0.1:1".parse().expect("literal");
        let cfg = cfg_for(dead, dead);
        let s = probe_cell(&cfg, &CellId::new("openai", "openai"), true);
        assert!(matches!(s, Served::Untestable(_)), "got {s:?}");
    }

    #[test]
    fn an_unknown_dialect_is_untestable_rather_than_a_default_path() {
        let gw = serve(200);
        let cfg = cfg_for(gw, gw);
        let s = probe_cell(&cfg, &CellId::new("nonsense", "openai"), true);
        assert!(matches!(s, Served::Untestable(_)));
    }

    #[test]
    fn mock_health_is_measured_not_assumed() {
        let up = serve(200);
        assert!(mock_healthy(&cfg_for(up, up)));
        let dead: SocketAddr = "127.0.0.1:1".parse().expect("literal");
        assert!(!mock_healthy(&cfg_for(dead, dead)));
    }

    /// Plays gateway and mock at once, for `upstream_transport`: `/__mock/state` reports a TLS count
    /// for openai, and every POST bumps it when `over_tls` (the probe "reached the mock over TLS").
    fn serve_counting_tls(over_tls: bool) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        let tls = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(7));
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let tls = tls.clone();
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    loop {
                        let n = c.read(&mut b).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        let head = String::from_utf8_lossy(&b[..n]).into_owned();
                        let body = if head.starts_with("GET /__mock/state") {
                            format!(
                                r#"{{"recording":false,"dialects":{{}},"tls_requests":{{"openai":{}}}}}"#,
                                tls.load(std::sync::atomic::Ordering::SeqCst)
                            )
                        } else {
                            if over_tls && head.starts_with("POST") {
                                tls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            }
                            super::TEST_PROTOCOL_OK.to_string()
                        };
                        let r = format!(
                            "HTTP/1.1 200 X\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if c.write_all(r.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    // v1.2: the cell records which mock listener its probe reached; a fixture whose state carries no
    // TLS counts (the v1.1 mock) leaves it unknown.
    #[test]
    fn the_grid_records_how_each_cell_reached_the_mock() {
        for (fixture, want) in [
            (serve_counting_tls(true), Some("tls")),
            (serve_counting_tls(false), Some("http")),
            (serve(200), None),
        ] {
            let cfg = cfg_for(fixture, fixture);
            let rows = run_grid_with(&cfg, 1, 2, &[]);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].upstream_transport, want);
        }
    }

    // Every pairing appears, served or not. A dropped row hides a failure.
    #[test]
    fn the_grid_records_every_pairing() {
        let gw = serve(200);
        let mut cfg = cfg_for(gw, gw);
        cfg.dialects = vec![Dialect::Openai, Dialect::Anthropic];
        // An explicit, empty metric list: this test is about the SHAPE of the grid, so it must not
        // pay for every real measurement to assert that every pairing appears.
        let rows = run_grid_with(&cfg, 1, 2, &[]);
        assert_eq!(rows.len(), 4);
    }

    // A scoped walk emits exactly the named cells, in grid order, and the same cell it would have
    // produced in the full walk - the scope narrows what runs, never how a cell is measured.
    #[test]
    fn a_cell_scope_walks_only_the_named_cells() {
        let gw = serve(200);
        let mut cfg = cfg_for(gw, gw);
        cfg.dialects = vec![Dialect::Openai, Dialect::Anthropic];
        let scope = crate::ingress::cells_from(Some("anthropic>openai"), &cfg.dialects)
            .expect("valid scope")
            .expect("a scope");
        let mut rows = Vec::new();
        run_grid_cells(&cfg, 1, 2, &[], Some(&scope), &mut |c| rows.push(c));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome.id.to_string(), "anthropic>openai");
        let full = run_grid_with(&cfg, 1, 2, &[]);
        let same = full
            .iter()
            .find(|c| c.outcome.id.to_string() == "anthropic>openai")
            .expect("the full walk has the cell");
        assert_eq!(
            format!("{:?}", same.outcome.served),
            format!("{:?}", rows[0].outcome.served)
        );
    }

    /// A relaunch spec that cannot come back up: its stop path matches no process (so stopping
    /// "succeeds" instantly) and its binary does not exist, so `restart_to_rest` fails fast on any
    /// platform - no taskset gating needed, because the FAILURE path is what is under test.
    fn unlaunchable_spec(marker: &str) -> crate::launch::LaunchSpec {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port to pick one");
            l.local_addr().expect("addr").port()
        };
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
            ready_budget: Duration::from_millis(200),
            boot_backoff: Duration::from_millis(10),
            pre_launch: None,
        }
    }

    // THE UNVOUCHED-PROCESS DEFECT THIS PINS. A mid-grid restart that FAILED used to be one eprintln
    // and business as usual: the loop went on probing a gateway whose stop may have half succeeded
    // and whose relaunch may be up half-configured, so every later cell's failure published as the
    // gateway's own. After a failed restart, every remaining cell must be recorded untestable with a
    // detail naming the HARNESS's failure, and nothing after it may be probed or measured.
    #[test]
    fn a_failed_mid_grid_restart_marks_every_remaining_cell_untestable_naming_the_harness() {
        // Nothing listens at the gateway address, so the first cell's probe ends "no connection",
        // which is exactly the verdict that triggers the restart attempt; the spec then cannot
        // launch, so the restart fails and the grid is poisoned from cell 2 onward.
        let dead: SocketAddr = "127.0.0.1:1".parse().expect("literal");
        let mock = serve(200);
        let mut cfg = cfg_for(dead, mock);
        cfg.dialects = vec![Dialect::Openai, Dialect::Anthropic];
        let marker = format!("otb-test-grid-poison-{}", std::process::id());
        cfg.relaunch = Some(unlaunchable_spec(&marker));

        let rows = run_grid_with(&cfg, 1, 2, &[]);
        assert_eq!(rows.len(), 4, "a poisoned grid still records every pairing");

        // The cell that observed the failure keeps its own honest verdict.
        match &rows[0].outcome.served {
            Served::Untestable(why) => assert!(
                why.contains("no connection"),
                "the first cell keeps the probe's own verdict, got: {why}"
            ),
            other => panic!("the first cell must be untestable, got {other:?}"),
        }
        // Every cell after it is untestable because of OUR restart, and says so.
        for row in &rows[1..] {
            match &row.outcome.served {
                Served::Untestable(why) => {
                    assert!(
                        why.contains("restart failed"),
                        "{}: a poisoned cell must name the failed restart, got: {why}",
                        row.outcome.id
                    );
                    assert!(
                        why.contains("vouch"),
                        "{}: the detail must say the harness cannot vouch for the gateway, got: {why}",
                        row.outcome.id
                    );
                }
                other => panic!(
                    "{}: every cell after a failed restart must be untestable, got {other:?}",
                    row.outcome.id
                ),
            }
            assert!(
                row.metrics.is_none(),
                "{}: a poisoned cell must never be measured",
                row.outcome.id
            );
        }
    }

    // A cell the manifest declares OUT of its capability grid must never be probed at all, even when
    // the server sitting behind it would happily answer 200: the declaration wins, unconditionally,
    // because probing it anyway and grading whatever came back is exactly the defect this field
    // exists to prevent (a global gate answering for a pairing that was never really asked).
    #[test]
    fn a_declared_incapable_cell_is_never_probed_even_when_the_server_would_serve_it() {
        let gw = serve(200);
        let mut cfg = cfg_for(gw, gw);
        cfg.dialects = vec![Dialect::Openai, Dialect::Anthropic];
        // Rows = ingress, cols = egress, axis order [openai, openai-responses, anthropic, gemini,
        // cohere, bedrock]: openai->openai capable, openai->anthropic not; anthropic row all not.
        cfg.matrix = vec![
            "100000".into(),
            "000000".into(),
            "000000".into(),
            "000000".into(),
            "000000".into(),
            "000000".into(),
        ];
        cfg.matrix_note = "test: declared capability".into();
        let rows = run_grid_with(&cfg, 1, 2, &[]);
        assert_eq!(
            rows.len(),
            4,
            "every pairing still appears, declared or not"
        );

        let openai_openai = rows
            .iter()
            .find(|r| r.outcome.id.ingress == "openai" && r.outcome.id.egress == "openai")
            .unwrap();
        assert_eq!(
            openai_openai.outcome.served,
            Served::Yes,
            "the declared-capable cell was actually probed"
        );

        for r in rows
            .iter()
            .filter(|r| !(r.outcome.id.ingress == "openai" && r.outcome.id.egress == "openai"))
        {
            assert!(
                matches!(r.outcome.served, Served::NotConfigurable(_)),
                "{} is outside the declared grid and must read not_configurable without ever being probed, got {:?}",
                r.outcome.id, r.outcome.served
            );
        }
    }

    // An unserved cell carries NO metrics. A number attached to a pairing the gateway does not serve
    // is a number about nothing.
    #[test]
    fn an_unserved_cell_carries_no_metrics() {
        let gw = serve(404);
        let cfg = cfg_for(gw, gw);
        let rows = run_grid_with(&cfg, 1, 2, &[]);
        for r in &rows {
            assert!(
                r.metrics.is_none(),
                "{} must not carry metrics",
                r.outcome.id
            );
        }
    }
    // WHICH URL A CELL IS DRIVEN AT, in precedence order.
    //
    // Two real gateways mount their compatible API somewhere other than the dialect's standard path,
    // and the probe ignored the manifest and used the standard one. Both answered a truthful 404 on
    // every cell and the artifact published them as serving nothing at all: a false claim about
    // somebody's product, produced entirely by us.
    //
    // A per-cell entry exists for the gateways that route a same-dialect request differently from a
    // translating one. It is keyed by the full cell, so choosing it is a deliberate, visible act in
    // that gateway's data rather than something the engine infers.
    #[test]
    fn a_cell_is_driven_at_its_own_path_then_the_declared_one_then_the_standard() {
        let mut cfg = cfg_for(
            "127.0.0.1:1".parse().unwrap(),
            "127.0.0.1:2".parse().unwrap(),
        );

        // Nothing declared: the dialect's standard path.
        assert_eq!(
            path_for(&cfg, Dialect::Openai, "openai"),
            "/v1/chat/completions"
        );

        // A declared path that is a longer form of the standard one applies to that dialect, and to
        // that dialect only: a gateway mounting its OpenAI API under a prefix has not moved anyone
        // else's API.
        cfg.declared_path = "/openai/v1/chat/completions".to_string();
        assert_eq!(
            path_for(&cfg, Dialect::Openai, "anthropic"),
            "/openai/v1/chat/completions"
        );
        assert_eq!(
            path_for(&cfg, Dialect::Anthropic, "anthropic"),
            "/v1/messages"
        );

        // A cell's own path wins over both, and ONLY for that cell. The neighbouring cell in the
        // same row keeps the declared path, which is what stops one entrant being measured on a
        // provider-pinned route while the rest of its row is measured on the unified one.
        cfg.cell_paths
            .insert("openai>openai".to_string(), "/passthrough".to_string());
        assert_eq!(path_for(&cfg, Dialect::Openai, "openai"), "/passthrough");
        assert_eq!(
            path_for(&cfg, Dialect::Openai, "anthropic"),
            "/openai/v1/chat/completions"
        );
    }

    // ── sustained_gate_passes: the README's own "p99 under the ceiling AND <0.1% error rate" ──────

    #[test]
    fn a_clean_window_comfortably_under_the_ceiling_passes() {
        assert!(sustained_gate_passes(Some(5_000), 10_000, 0));
    }

    #[test]
    fn a_window_at_or_over_the_p99_ceiling_fails_even_with_zero_errors() {
        assert!(
            !sustained_gate_passes(Some(SUSTAINED_P99_CEILING_US), 10_000, 0),
            "the ceiling itself must not pass"
        );
        assert!(!sustained_gate_passes(
            Some(SUSTAINED_P99_CEILING_US + 1),
            10_000,
            0
        ));
        assert!(
            sustained_gate_passes(Some(SUSTAINED_P99_CEILING_US - 1), 10_000, 0),
            "just under the ceiling passes"
        );
    }

    #[test]
    fn no_p99_reading_never_passes_regardless_of_the_error_rate() {
        assert!(
            !sustained_gate_passes(None, 10_000, 0),
            "an unmeasured latency has not earned the latency half of the gate"
        );
    }

    #[test]
    fn the_error_rate_boundary_is_exclusive_of_the_one_in_a_thousand_bar() {
        // Exactly the README's bar (0.1% = 1/1000) must NOT pass: "under" is strict.
        assert!(
            !sustained_gate_passes(Some(1_000), 999, 1),
            "exactly 1/1000 failing is the boundary itself"
        );
        // One request short of the boundary sample (1 failure in 1001) is comfortably under 0.1% and
        // must pass.
        assert!(sustained_gate_passes(Some(1_000), 1_000, 1));
        // A single failure against a tiny sample is a large fraction and must fail.
        assert!(!sustained_gate_passes(Some(1_000), 9, 1));
    }

    // ── the streams-sustained gate: the README's own three-part rule ─────────────────────────────

    /// A window that passes everything, as a starting point each test below breaks in one way.
    fn clean_stream_window(concurrency: u32, streams: u64) -> StreamWindow {
        let budget = crate::metric::STREAM_FRAME_BUDGET as u64;
        // Shaped like a real openai window: the budget's worth of SSE events, one of which is the
        // dialect's role head, so the content counts are the budget minus that prelude. A helper
        // that set content == every event would model the very state RIG-11 was about.
        let content = budget - Dialect::Openai.stream_prelude_frames();
        StreamWindow {
            http_status_counts: Default::default(),
            concurrency,
            streams,
            errored: 0,
            error_kinds: StreamErrorKinds::default(),
            host_before: HostState::default(),
            frames: streams * budget,
            expected_frames: streams * budget,
            content_frames: streams * content,
            expected_content_frames: streams * content,
            stalls: 0,
            elapsed_s: 1.0,
        }
    }

    #[test]
    fn a_window_that_delivered_every_frame_cleanly_holds_the_gate() {
        assert!(streams_gate_passes(&clean_stream_window(64, 64)));
    }

    // EVERY FRAME, and the rung below is where the gateway's real ceiling is. A dropped frame is a
    // dropped token; there is no concurrency at which losing one is the gateway succeeding.
    #[test]
    fn a_single_lost_frame_fails_the_rung() {
        let mut w = clean_stream_window(1000, 1000);
        assert!(
            streams_gate_passes(&w),
            "a window that delivered everything must pass: {w:?}"
        );
        w.content_frames -= 1;
        assert!(
            !streams_gate_passes(&w),
            "one lost frame must fail the rung: {w:?}"
        );
        // The old 0.999 bar waved this through, and at a 64-frame budget that is 16 frames a window.
        w.content_frames = (w.expected_content_frames as f64 * 0.999).ceil() as u64;
        assert!(
            !streams_gate_passes(&w),
            "99.9% is still a gateway losing tokens: {w:?}"
        );
    }

    // Both stream searches judge a window the same way. They did not: the cpu-fps probe passed on
    // `errored == 0 && frames > 0`, so a window delivering 1 frame of 64 counted as a healthy rung
    // and its frames/sec was published.
    #[test]
    fn both_stream_searches_use_the_same_definition_of_a_healthy_window() {
        let mut w = clean_stream_window(64, 64);
        w.frames = 1;
        w.content_frames = 1;
        assert!(
            !streams_gate_passes(&w),
            "1 frame of 64 is not a healthy window: {w:?}"
        );
        assert!(
            w.errored == 0 && w.frames > 0,
            "...yet the old cpu-fps gate accepted exactly this"
        );
    }

    // "no stream stalls past 2x the pacing interval". ONE stall anywhere fails the rung: a stall is a
    // user-visible gap in a token stream, not a rate to be averaged away across lanes.
    #[test]
    fn a_single_stall_anywhere_fails_the_whole_rung() {
        let mut w = clean_stream_window(1000, 1000);
        w.stalls = 1;
        assert!(!streams_gate_passes(&w));
    }

    // "the stream error rate stays under 0.1%". Strictly under, exactly as the request-side
    // `sustained_gate_passes` reads its own identical bar.
    #[test]
    fn the_stream_error_rate_boundary_is_exclusive_of_the_one_in_a_thousand_bar() {
        let mut w = clean_stream_window(1000, 1000);
        w.errored = 1;
        assert!(
            !streams_gate_passes(&w),
            "exactly 1/1000 failing is the boundary itself"
        );
        let mut w = clean_stream_window(1001, 1001);
        w.errored = 1;
        assert!(
            streams_gate_passes(&w),
            "1 in 1001 is comfortably under the bar"
        );
    }

    // A window that opened nothing measured nothing. A ratio computed from zero must never read as a
    // clean window by accident of floating-point division - the same trap `sustained_gate_passes`
    // guards for its own all-zero window.
    #[test]
    fn a_window_that_opened_no_stream_never_reads_as_a_pass() {
        let mut w = clean_stream_window(4, 0);
        w.frames = 0;
        w.expected_frames = 0;
        w.content_frames = 0;
        w.expected_content_frames = 0;
        assert!(!streams_gate_passes(&w));
        assert_eq!(w.delivery_ratio(), 0.0);
        assert_eq!(w.error_ratio(), 1.0, "no streams is not a zero error rate");
    }

    // A window with no measurable duration measured no RATE. An infinity here would win every peak
    // search it appeared in and publish a rig artefact as the gateway's frames/sec ceiling.
    #[test]
    fn a_window_with_no_elapsed_time_reports_no_rate_rather_than_an_infinity() {
        let mut w = clean_stream_window(4, 4);
        w.elapsed_s = 0.0;
        assert_eq!(w.fps(), 0.0);
        assert!(w.fps().is_finite());
    }

    // ── the stall bound itself ───────────────────────────────────────────────────────────────────

    // Gaps, not the first frame's offset: a gateway that is merely slow to start the stream has not
    // stalled, and charging its time-to-first-token here would fail it on the number the `Streaming`
    // group already publishes as a difference.
    #[test]
    fn a_late_first_frame_is_not_a_stall_but_a_late_second_one_is() {
        let bound = stream_pacing_interval_ms() * STREAM_STALL_MULTIPLIER * 1_000;
        // One enormous offset, no gaps at all: nothing to stall on.
        assert_eq!(stalls_in(&[10 * bound]), 0);
        // Exactly the bound is not "past" it; one microsecond more is.
        assert_eq!(stalls_in(&[0, bound]), 0, "the bound itself is not a stall");
        assert_eq!(stalls_in(&[0, bound + 1]), 1);
        // The mock's own pace (20 ms between deltas) must never register.
        let paced: Vec<u64> = (0..64)
            .map(|i| i * stream_pacing_interval_ms() * 1_000)
            .collect();
        assert_eq!(stalls_in(&paced), 0, "the mock's own pacing is not a stall");
    }

    // ── a real window against a real SSE peer ───────────────────────────────────────────────────

    /// A minimal SSE peer, SHAPED LIKE THE MOCK'S OPENAI STREAM: one role head frame carrying no
    /// content, then `frames` content deltas `gap_ms` apart, then the connection closes. Enough to
    /// drive `stream_window` for real - the gate above is pure, but nothing else proves the lanes
    /// actually open, read frames, and are joined.
    ///
    /// The head frame is not decoration. A peer that sent nothing but content deltas could not
    /// distinguish the delivery ratio RIG-11 fixed from the one it replaced, because the two agree
    /// exactly when no scaffolding arrives.
    fn serve_sse(frames: usize, gap_ms: u64) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        l.set_nonblocking(true).expect("nonblocking SSE fixture");
        // The tests exercise async stream lanes, not the CI runner's OS-thread quota, so the fixture
        // serves every connection as a task on one thread instead of one thread per connection.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("SSE fixture runtime");
            runtime.block_on(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = tokio::net::TcpListener::from_std(l).expect("SSE listener");
                while let Ok((mut c, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut b = [0u8; 4096];
                        if c.read(&mut b).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nConnection: close\r\n\r\n";
                        if c.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        // The role head: openai's first chunk, which carries no token.
                        let role = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n";
                        if c.write_all(role.as_bytes()).await.is_err() {
                            return;
                        }
                        let _ = c.flush().await;
                        for i in 0..frames {
                            if gap_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(gap_ms)).await;
                            }
                            let frame = format!(
                                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"t{i}\"}}}}]}}\n\n"
                            );
                            if c.write_all(frame.as_bytes()).await.is_err() {
                                return;
                            }
                            let _ = c.flush().await;
                        }
                    });
                }
            });
        });
        addr
    }

    #[test]
    fn a_stream_window_reads_every_lane_and_counts_its_frames() {
        let sse = serve_sse(crate::metric::STREAM_FRAME_BUDGET, 0);
        let w = stream_window(sse, "/v1/chat/completions", "{}", &[], Dialect::Openai, 4)
            .expect("four lanes against a live SSE peer must produce a window");
        assert_eq!(w.streams, 4, "every lane must be joined and counted: {w:?}");
        assert_eq!(
            w.errored, 0,
            "a well-framed event stream is not an error: {w:?}"
        );
        assert_eq!(w.frames, 4 * crate::metric::STREAM_FRAME_BUDGET as u64);
        assert_eq!(
            w.expected_frames, w.frames,
            "a full-budget peer leaves no shortfall"
        );
        // NOT `stalls == 0`. A stall is a frame gap wider than twice the mock's pace, so on a
        // machine running the rest of this suite in parallel it is a fact about the machine: this
        // asserted zero and observed 2 whenever a neighbouring window test ran beside it. What the
        // window is actually being held to is that stalls do not stop a clean full-delivery window
        // from holding the gate, which the gate assertion below says directly and without depending
        // on how busy the box is.
        assert!(
            w.stalls <= w.frames,
            "a stall is a gap BETWEEN frames, so it cannot exceed them: {w:?}"
        );
        assert!(
            w.fps() > 0.0,
            "a window that read frames must carry a rate: {w:?}"
        );
        assert!(
            streams_gate_passes(&w),
            "a clean full-delivery window holds the gate: {w:?}"
        );
    }

    /// A peer that answers a well-formed JSON document rather than an event stream. Declares its
    /// content-type, which is what lets `post_json_sse` answer immediately instead of waiting out its
    /// deadline - the same short-circuit a real non-streaming gateway gets.
    fn serve_json(status: u16) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        let r = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\nok"
                        );
                        if c.write_all(r.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    // A peer that answers plain JSON has not streamed. That is an ERRORED stream, not a delivery
    // shortfall: the two halves of the README's gate are different findings, and folding a
    // non-streaming peer into "delivered fewer frames" would hide it behind a ratio.
    #[test]
    fn a_peer_that_answers_json_instead_of_frames_counts_as_an_errored_stream() {
        let json = serve_json(200);
        let w = stream_window(json, "/v1/chat/completions", "{}", &[], Dialect::Openai, 2)
            .expect("the window still ran");
        assert_eq!(w.streams, 2);
        assert_eq!(
            w.errored, 2,
            "a non-event-stream answer is a failed stream: {w:?}"
        );
        assert_eq!(w.frames, 0);
        assert!(!streams_gate_passes(&w));
    }

    // A stream that opens and then delivers SHORT is not an error, it is a delivery shortfall. The
    // gate refuses it on the delivery bar, and the error count stays clean, so the published rung
    // says which of the two actually happened.
    #[test]
    fn a_short_stream_is_a_delivery_shortfall_rather_than_an_error() {
        let short = crate::metric::STREAM_FRAME_BUDGET / 2;
        let sse = serve_sse(short, 0);
        let w = stream_window(sse, "/v1/chat/completions", "{}", &[], Dialect::Openai, 2)
            .expect("the window ran");
        assert_eq!(
            w.errored, 0,
            "the stream existed; it just ended early: {w:?}"
        );
        // The role head arrives too, so the raw event count is one more per lane than the tokens.
        assert_eq!(w.frames, 2 * (short as u64 + 1));
        assert_eq!(w.content_frames, 2 * short as u64);
        assert!(w.delivery_ratio() < STREAM_MIN_DELIVERY_RATIO);
        assert!(!streams_gate_passes(&w));
    }

    // THE CLOCK STARTS AFTER THE LANES EXIST, and that is asserted at the clock site rather than
    // through the stopwatch, because the stopwatch cannot see it.
    //
    // This test used to assert `elapsed_s < 0.25`. That constant is the speed of the machine that
    // wrote it: green on CI, stably red at 0.355s on a developer's Mac, and red on any loaded
    // runner. It was never measuring the ordering it is named for.
    //
    // Measured, rather than assumed: spawning the 200 lanes costs 2.4ms of a 380ms window - 0.6%.
    // Starting the clock before the spawn loop instead of after it therefore moves `elapsed_s` by
    // less than the run-to-run scatter, and an injected version of exactly that defect passes every
    // timing bound loose enough not to fail on a slow machine. Lane setup stopped being expensive
    // when it stopped being serial OS-thread creation, which is the same change that made the
    // ordering matter less; the bound outlived the ramp it was written for.
    //
    // So this keeps what a window CAN be held to - every lane ran, every frame was counted, and the
    // clock is positive and finite - and leaves the ordering to the comment at `started`, which is
    // where a reader changing it will actually be standing.
    #[test]
    fn a_stream_window_counts_every_lane_it_was_asked_for() {
        // A fleet, but not a stampede. 200 lanes here starved a neighbouring window test into
        // reporting stalls under parallel load, and since the ramp assertion is gone the extra
        // lanes bought nothing but contention - a test that fails its neighbours is a bad test.
        let concurrency = 64;
        let sse = serve_sse(crate::metric::STREAM_FRAME_BUDGET, 0);
        let w = stream_window(
            sse,
            "/v1/chat/completions",
            "{}",
            &[],
            Dialect::Openai,
            concurrency,
        )
        .expect("a fleet of instant-answering lanes must produce a window");
        assert_eq!(
            w.streams,
            u64::from(concurrency),
            "every lane must be joined and counted"
        );
        assert_eq!(w.errored, 0, "an instant peer errors no stream: {w:?}");
        assert_eq!(
            w.frames,
            u64::from(concurrency) * crate::metric::STREAM_FRAME_BUDGET as u64
        );
        assert!(
            w.elapsed_s > 0.0 && w.elapsed_s.is_finite(),
            "the window must report a real clock: {w:?}"
        );
        // fps() divides by that clock, so a zero or negative one would publish an infinity.
        assert!(w.fps() > 0.0 && w.fps().is_finite(), "{w:?}");
    }

    // The gateway leg's own frames/sec is meaningless without a reference, and the reference must be
    // absent rather than zero when the mock could not be reached: `is_rig_bound` reads an unusable
    // reference as "unknown", and a zero would read as "the gateway beat the rig".
    #[test]
    fn an_unreachable_mock_yields_an_absent_stream_reference_never_a_zero() {
        let dead: SocketAddr = "127.0.0.1:1".parse().expect("literal");
        let m = stream_fps_at(dead, "m", "dummy", Dialect::Openai, 2);
        assert_eq!(m.copied(), None);
        assert_eq!(m.reason(), Some(&Absent::NotMeasured));
    }

    #[test]
    fn a_window_with_ok_and_fail_both_zero_reads_as_all_failed_never_a_pass() {
        // `sustained_gate_passes` is only ever called after `SustainedProbe::probe` has already
        // filtered out the all-zero window as unmeasured (see its own `stats.ok == 0 && stats.fail
        // == 0` guard). This pins the function's own behaviour on that input regardless: a fail
        // ratio computed as 0/0 must never read as a CLEAN window by accident of floating-point
        // division.
        assert!(!sustained_gate_passes(Some(1), 0, 0));
    }

    // A SERVER THAT IS BUSY NOW AND FINE IN A MOMENT MUST NOT BE RECORDED AS INCAPABLE.
    //
    // This is the defect that cost a board. `transient_budget()` - 3 attempts, 30s apart - existed,
    // was documented as the budget `Verdict::Failed` had spent, was unit-tested, and was called by
    // nothing. So one 503 became "this gateway does not serve this pairing", permanently, in public.
    //
    // The harness provokes exactly this: cells run back to back with no settle and the metric before
    // each probe is a heavy load, so a gateway with admission control is still shedding when the next
    // cell asks whether it exists. In the 2026-07-28 field run busbar answered 503 on 26 of 36 cells
    // and every one published as a red, while every egress lane answered fine under openai ingress
    // in the same run - the lanes were healthy, the moment was not.
    //
    // The pause is shortened here through the same budget the field uses, so the test exercises the
    // real loop rather than a copy of it.
    fn serve_busy_then_ok(busy_times: usize) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let seen = seen.clone();
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let (status, body) = if n < busy_times {
                            (503, "{\"error\":{\"message\":\"The service is temporarily overloaded.\"}}")
                        } else {
                            (200, super::TEST_PROTOCOL_OK)
                        };
                        let r = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if c.write_all(r.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn a_gateway_that_answers_503_once_is_retried_not_recorded_as_not_serving() {
        let addr = serve_busy_then_ok(1);
        let cfg = test_fixture(addr, addr);
        let served = probe_cell_within(
            &cfg,
            &CellId::new("openai", "openai"),
            true,
            3,
            Duration::from_millis(10),
        );
        assert_eq!(
            served,
            Served::Yes,
            "one 503 became a permanent capability verdict; this is the 26 busbar cells that \
             published as red while every one of its lanes was healthy"
        );
    }

    // The budget is bounded, and a gateway that is genuinely down stays down. Exhausting it must
    // still produce the real verdict rather than an optimistic one.
    #[test]
    fn a_gateway_that_stays_503_across_the_whole_budget_is_still_recorded_as_failed() {
        let addr = serve_busy_then_ok(usize::MAX);
        let cfg = test_fixture(addr, addr);
        match probe_cell_within(
            &cfg,
            &CellId::new("openai", "openai"),
            true,
            3,
            Duration::from_millis(10),
        ) {
            Served::No(crate::probe::Verdict::Failed, ev) => assert_eq!(ev.status, 503),
            other => panic!("a persistently-503 gateway must still fail, got {other:?}"),
        }
    }

    // A GATEWAY THAT DOES NOT ANSWER IN TIME IS A MOMENT, NOT A CAPABILITY.
    //
    // The status door and the transport door lead to the same place. busbar lost 26 cells to a
    // transient 503; litellm-python lost three to a timeout, its served count sliding 8 -> 7 -> 5
    // across the 2026-07-28 runs while the lost cells recorded "the gateway accepted the connection
    // and never answered". Both are the harness asking a question of a gateway still shedding the
    // load the harness itself just applied.
    fn serve_silent_then_ok(silent_times: usize) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let seen = seen.clone();
                std::thread::spawn(move || {
                    let mut b = [0u8; 4096];
                    while c.read(&mut b).unwrap_or(0) > 0 {
                        let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n < silent_times {
                            // Accept, then say nothing: exactly the shape that reads as
                            // "accepted the connection and never answered".
                            std::thread::sleep(std::time::Duration::from_secs(30));
                            return;
                        }
                        let body = super::TEST_PROTOCOL_OK;
                        let r = format!(
                            "HTTP/1.1 200 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if c.write_all(r.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn a_gateway_that_does_not_answer_once_is_retried_not_written_off() {
        let addr = serve_silent_then_ok(1);
        let cfg = test_fixture(addr, addr);
        assert_eq!(
            probe_cell_within(
                &cfg,
                &CellId::new("openai", "openai"),
                true,
                3,
                Duration::from_millis(10)
            ),
            Served::Yes,
            "one timeout cost this cell entirely; these are litellm-python's three lost cells"
        );
    }

    // The budget is bounded on this door too: a gateway that never answers still ends up untestable
    // rather than being retried forever or, worse, optimistically passed.
    #[test]
    fn a_gateway_that_never_answers_is_still_untestable_after_the_budget() {
        let addr = serve_silent_then_ok(usize::MAX);
        let cfg = test_fixture(addr, addr);
        match probe_cell_within(
            &cfg,
            &CellId::new("openai", "openai"),
            true,
            3,
            Duration::from_millis(10),
        ) {
            Served::Untestable(why) => assert!(why.contains("never answered"), "got {why}"),
            other => panic!("a silent gateway must stay untestable, got {other:?}"),
        }
    }

    // THE STALL BOUND FOLLOWS THE MOCK'S ACTUAL PACE, not a copy of its default.
    //
    // A stall is a frame gap wider than twice the upstream's delta interval, so the bound is only
    // meaningful if it tracks the interval the mock is really using. It was a 20 hardcoded in the
    // engine to match MOCK_STREAM_INTERVAL_MS's default, described as a documented coupling - which
    // is the same two-places-one-truth shape as the two hand-rolled ladders, and right up until
    // someone uses the knob. Turn the mock's pacing down and every streaming rung is judged against
    // a cadence nothing is producing, with no error anywhere.
    #[test]
    fn the_stall_bound_tracks_the_pace_the_mock_was_actually_told_to_use() {
        // Default: the mock's own default, so the field behaviour is unchanged.
        std::env::remove_var("MOCK_STREAM_INTERVAL_MS");
        assert_eq!(stream_pacing_interval_ms(), 20);
        assert_eq!(stall_bound_us(), 20 * STREAM_STALL_MULTIPLIER * 1_000);

        // A slower model: gaps that were stalls at 20ms are ordinary at 100ms, and a bound that
        // stayed at 20 would call a healthy stream stalled on every frame.
        std::env::set_var("MOCK_STREAM_INTERVAL_MS", "100");
        assert_eq!(stall_bound_us(), 100 * STREAM_STALL_MULTIPLIER * 1_000);
        let gaps_at_100ms: Vec<u64> = (0..8).map(|i| i * 100_000).collect();
        assert_eq!(
            stalls_in(&gaps_at_100ms),
            0,
            "a stream keeping the mock's own pace never stalls"
        );

        // A faster model: the bound tightens with it, so a gateway that lags is still caught.
        std::env::set_var("MOCK_STREAM_INTERVAL_MS", "5");
        assert_eq!(stall_bound_us(), 5 * STREAM_STALL_MULTIPLIER * 1_000);
        assert!(
            stalls_in(&gaps_at_100ms) > 0,
            "at a 5ms pace those same 100ms gaps are stalls"
        );

        // Garbage is not a pace: fall back to the mock's default rather than to zero, which would
        // make every gap a stall.
        std::env::set_var("MOCK_STREAM_INTERVAL_MS", "not-a-number");
        assert_eq!(stream_pacing_interval_ms(), 20);
        std::env::remove_var("MOCK_STREAM_INTERVAL_MS");
    }

    // THE CEILING IS THE HOST'S, AND EVERY NUMBER IN IT IS READ OR DERIVED.
    //
    // 4096 was picked when the generator was thread-per-connection, and replacing it with a bigger
    // constant only moved the arbitrary number: raising it to 65536 asked for more connections than
    // a single host can make to a single destination, because a TCP connection needs a unique
    // 4-tuple and the source ports run out first. Stock Linux allows about 28,000 of them.
    #[test]
    fn the_connection_ceiling_comes_from_the_hosts_port_range_not_a_chosen_constant() {
        // The derivation, over the ranges that matter: stock Linux, the range the orchestrator sets,
        // and the widest a host can offer. Powers of two because the ladder doubles - a ceiling
        // between rungs is reachable only by the clamp and makes the top rung a different shape.
        let ceiling_for = |lo: u32, hi: u32| {
            let usable = hi - lo + 1;
            let mut c = 1u32;
            while c * 2 <= usable {
                c *= 2;
            }
            c
        };
        assert_eq!(
            ceiling_for(32_768, 60_999),
            16_384,
            "stock Linux: ~28k ports"
        );
        assert_eq!(
            ceiling_for(16_384, 65_535),
            32_768,
            "what run-on-ec2.sh sets"
        );
        assert_eq!(
            ceiling_for(1_024, 65_535),
            32_768,
            "the widest a host can give"
        );

        // The real function agrees with that derivation on whatever host runs the test, and never
        // returns something the ladder cannot climb to.
        let c = host_connection_ceiling();
        assert!(
            c.is_power_of_two(),
            "the ceiling must be a rung the ladder actually lands on, got {c}"
        );
        assert!(
            c >= 1024,
            "a ceiling below the concurrencies this field routinely reaches is not usable, got {c}"
        );
        // On Linux it must match the host's real range; off Linux it falls back to the stock range's
        // own derivation rather than to a number someone chose.
        if let Ok(t) = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range") {
            let mut p = t.split_whitespace().filter_map(|v| v.parse::<u32>().ok());
            if let (Some(lo), Some(hi)) = (p.next(), p.next()) {
                assert_eq!(
                    c,
                    ceiling_for(lo, hi),
                    "the ceiling must be this host's own range"
                );
            }
        } else {
            assert_eq!(
                c,
                ceiling_for(32_768, 60_999),
                "off Linux, assume a stock host"
            );
        }
    }

    // THE RIG RUNNING OUT IS NOT AN ERRORED STREAM.
    //
    // The load generator got this treatment first; the stream path is where it bites soonest,
    // because the stream searches reach high concurrency before anything else does. A lane that
    // could not get an ephemeral source port never asked the gateway anything, and counting it as an
    // errored stream published our own exhaustion as the gateway's concurrent-stream ceiling.
    #[test]
    fn a_lane_this_host_could_not_open_is_not_the_gateway_erroring() {
        let ours = crate::http::SseOutcome {
            status: None,
            frames: Vec::new(),
            frame_offsets_us: Vec::new(),
            content_frames: 0,
            end: crate::http::SseEnd::RigExhausted(
                "Cannot assign requested address (os error 99)".into(),
            ),
        };
        assert!(
            !stream_errored(&ours),
            "our own port exhaustion must not be charged to the gateway"
        );

        // The peer refusing IS the gateway's, and must still count.
        let theirs = crate::http::SseOutcome {
            status: None,
            frames: Vec::new(),
            frame_offsets_us: Vec::new(),
            content_frames: 0,
            end: crate::http::SseEnd::ConnectionFailed("Connection refused (os error 111)".into()),
        };
        assert!(
            stream_errored(&theirs),
            "a refused connection is still the gateway declining"
        );

        // So is a peer that answers something that is not a stream.
        let not_sse = crate::http::SseOutcome {
            status: Some(200),
            frames: Vec::new(),
            frame_offsets_us: Vec::new(),
            content_frames: 0,
            end: crate::http::SseEnd::NotAnEventStream("application/json".into()),
        };
        assert!(stream_errored(&not_sse));
    }

    // THE RIG MUST BE RE-CONFIRMED AS THE GRID RUNS, not once at the start.
    //
    // `mock_healthy` is the input that lets a verdict come back NotVerified: when the rig cannot
    // vouch for itself, nothing observed is attributable to the gateway. Reading it once before a
    // grid that runs for ninety minutes defeated that - a mock that degraded partway left every
    // later cell graded as though the rig were fine, turning our failure into the gateway's verdict.
    //
    // Asserted on the verdict rule rather than by driving a whole grid, because the rule is where
    // the consequence lives and a grid test cannot make a mock die halfway on demand.
    #[test]
    fn an_unconfirmed_rig_makes_the_same_observation_unattributable() {
        use crate::probe::{persistent_transient_verdict, Observation, Verdict};

        // The identical status, seen with the rig confirmed and unconfirmed, must not produce the
        // same verdict - that is the whole reason the flag is threaded down here.
        for status in [500u16, 503, 400, 404] {
            let confirmed = persistent_transient_verdict(Observation {
                status: Some(status),
                mock_healthy: true,
                pairing_supported: false,
            });
            let unconfirmed = persistent_transient_verdict(Observation {
                status: Some(status),
                mock_healthy: false,
                pairing_supported: false,
            });
            assert_ne!(
                confirmed, unconfirmed,
                "HTTP {status} must not read the same when the rig could not confirm itself"
            );
            assert_eq!(
                unconfirmed,
                Verdict::NotVerified,
                "an unconfirmed rig makes HTTP {status} unattributable"
            );
        }

        // And with the rig confirmed, the gateway's own answers still classify normally.
        assert_eq!(
            persistent_transient_verdict(Observation {
                status: Some(404),
                mock_healthy: true,
                pairing_supported: false,
            }),
            Verdict::NotConfigured
        );
        assert_eq!(
            persistent_transient_verdict(Observation {
                status: Some(503),
                mock_healthy: true,
                pairing_supported: false,
            }),
            Verdict::Failed
        );
    }

    // A CEILING THE GATEWAY HOLDS ONE TIME IN THREE IS NOT A CEILING IT SUSTAINS.
    //
    // The bisection walks up until ONE window fails, so it lands exactly on the boundary: the
    // highest concurrency that passed once. Re-measuring the 2026-07-28 field run's own published
    // ceilings found 9 of 48 held the p99 gate in only 1 of 3 windows, and the shape is unmistakable
    // - the first window passes and the rest fail. agentgateway c=252 saw 19866, 20036, 20404 against
    // a 20000us gate; apisix c=171 saw 19980, 21114, 22530.
    #[test]
    fn a_ceiling_is_confirmed_by_a_majority_of_its_own_windows() {
        // The rule the confirmation applies, with the bisection's own winning window counted as one
        // vote - it is a real measurement at that concurrency and discarding it throws away evidence.
        let holds = |repeats: &[bool]| {
            let held = 1 + repeats.iter().filter(|ok| **ok).count();
            let total = 1 + repeats.len();
            held * 2 > total
        };

        // The field shape: bisection window passed, both confirmations failed. 1 of 3 is not a
        // ceiling, and this is the case that was being published.
        assert!(
            !holds(&[false, false]),
            "1 of 3 windows must not confirm a ceiling"
        );
        // A genuine ceiling: the confirmations agree with the bisection.
        assert!(holds(&[true, true]), "3 of 3 must confirm");
        // The marginal case - 2 of 3 - is a majority and confirms. A gateway that holds two thirds of
        // the time is sustaining it; demanding unanimity would reject real ceilings for one unlucky
        // window, which is the opposite error.
        assert!(
            holds(&[true, false]),
            "2 of 3 is a majority and must confirm"
        );

        // Stepping down halves the concurrency, so the walk is bounded and always moves toward a
        // region already known to pass.
        let mut c = 252u32;
        let mut steps = 0;
        while steps < MAX_CEILING_STEPDOWNS {
            let next = c / 2;
            assert!(next < c, "a step-down must make progress");
            c = next;
            steps += 1;
        }
        assert!(
            c < 252 / 8,
            "four halvings must reach well below the failing ceiling, got {c}"
        );
    }

    // The sustained ceiling's own confirmation is driven end to end by
    // `every_published_ceiling_was_measured_by_a_full_rung_of_windows`, against a scripted probe.
    // The stream ceiling's confirmation (`sweep_streams_cell`) runs the same majority rule inline
    // and is not reachable without a live SSE gateway, so it stays covered by the end-to-end run
    // rather than by a unit test asserting against this file's own text.

    // ── the rig refuses to smuggle: the lanes run.rs owns ───────────────────────────────────────

    // A PROBE WE REFUSE TO SEND IS UNTESTABLE, NEVER A CAPABILITY VERDICT.
    //
    // Ledger RIG-12: the probe lane composed the same manifest headers the load lane did and
    // interpolated them raw. Now `http::send` refuses, and this is what the refusal must become on
    // the way out - `Served::Untestable`, the spelling of `probe::Verdict::NotVerified`, which is
    // "a statement about the RIG, not the gateway". `Served::No` here would convict a gateway of a
    // defect in one of our own manifest files.
    #[test]
    fn a_probe_the_rig_refuses_to_send_is_untestable_rather_than_a_refusal() {
        // A live, healthy peer, so nothing about this verdict can come from an address with nothing
        // on it: the refusal happens before the connect, and that is the point.
        let peer = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = peer.local_addr().expect("addr");
        std::thread::spawn(move || {
            for c in peer.incoming() {
                let Ok(mut c) = c else { continue };
                let mut b = [0u8; 4096];
                let _ = c.read(&mut b);
                let _ = c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}");
            }
        });

        let mut cfg = test_fixture(addr, addr);
        cfg.static_headers = vec![("x-route".into(), "a\r\nx-injected: b".into())];
        let id = CellId::new("openai", "openai");
        let (served, retry) = probe_cell_once(&cfg, &id, true);
        match &served {
            Served::Untestable(why) => assert!(
                why.contains("never asked") || why.contains("refused to send"),
                "the verdict must say the gateway was never asked: {why}"
            ),
            other => panic!("a request we refused to send was graded as {other:?}"),
        }
        assert!(
            retry.is_none(),
            "asking again spends the budget to be refused identically"
        );

        // The same cfg without the hostile header reaches the peer, so this test proves a refusal
        // rather than a broken fixture.
        cfg.static_headers = vec![("x-route".into(), "b".into())];
        assert!(
            !matches!(probe_cell_once(&cfg, &id, true).0, Served::Untestable(_)),
            "a benign header must still be probed"
        );
    }

    // A STREAM WINDOW WE REFUSE TO SEND MEASURED NOTHING, so it is unmeasured - not a failing rung,
    // and not an errored stream. Charging the gateway for a header of ours is the attribution
    // inversion this engine refuses everywhere.
    #[test]
    fn a_stream_window_the_rig_refuses_to_send_is_unmeasured_not_a_failing_rung() {
        let sse = serve_sse(crate::metric::STREAM_FRAME_BUDGET, 0);
        let hostile = vec![("authorization".to_string(), "Bearer t\r\nx: y".to_string())];
        assert!(
            stream_window(
                sse,
                "/v1/chat/completions",
                "{}",
                &hostile,
                Dialect::Openai,
                4
            )
            .is_none(),
            "a window whose request we would not send has measured nothing about the gateway"
        );
        // And the lane-level rule underneath it: a refusal is not the gateway erroring.
        let refused = crate::http::SseOutcome {
            status: None,
            frames: Vec::new(),
            frame_offsets_us: Vec::new(),
            content_frames: 0,
            end: crate::http::SseEnd::RigRefused("a header we will not send".into()),
        };
        assert!(
            !stream_errored(&refused),
            "our own refusal must not be charged to the gateway's stream error rate"
        );
    }

    // ── delivery counts TOKENS, not events (ledger RIG-11) ──────────────────────────────────────

    /// A peer that answers with a full budget of well-formed openai events, NONE of which carries a
    /// token: the role head, then finish/`[DONE]` scaffolding repeated. A real gateway does not do
    /// this; the point is that nothing in the old accounting could tell it apart from one that
    /// streamed perfectly.
    fn serve_sse_without_tokens(events: usize) -> SocketAddr {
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
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nConnection: close\r\n\r\n";
                    if c.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    for _ in 0..events {
                        let frame = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":null}]}\n\n";
                        if c.write_all(frame.as_bytes()).is_err() {
                            return;
                        }
                        let _ = c.flush();
                    }
                });
            }
        });
        addr
    }

    // A STREAM THAT DELIVERED NO TOKENS HAS NOT DELIVERED.
    //
    // Ledger RIG-11. `delivery_ratio` was `frames / expected_frames` over every dispatched SSE
    // event, so a peer that filled its whole frame budget with framing satisfied the gate - ratio
    // 1.0, no stalls, no errors, published as the gateway carrying clean streams at that
    // concurrency. The counts a reader needs to see this are on the window either way; only the
    // ratio's numerator changed.
    #[test]
    fn a_full_budget_of_scaffolding_is_not_a_delivered_stream() {
        let peer = serve_sse_without_tokens(crate::metric::STREAM_FRAME_BUDGET);
        let w = stream_window(peer, "/v1/chat/completions", "{}", &[], Dialect::Openai, 2)
            .expect("the window ran");
        assert_eq!(
            w.frames,
            2 * crate::metric::STREAM_FRAME_BUDGET as u64,
            "every event still counts in `frames`, which is what fps is for: {w:?}"
        );
        assert_eq!(
            w.errored, 0,
            "the stream existed and was well-formed: {w:?}"
        );
        assert_eq!(w.content_frames, 0, "not one token arrived: {w:?}");
        assert_eq!(w.delivery_ratio(), 0.0);
        assert!(
            !streams_gate_passes(&w),
            "a stream that delivered no tokens must not hold the delivery gate: {w:?}"
        );
        let why = streams_gate_verdict(&w).expect("a failing rung publishes a reason");
        assert!(
            why.contains("content frames"),
            "the reason must say what was counted: {why}"
        );
    }

    // The other half: a peer that DOES deliver every token it could still holds the gate, so the
    // tightened numerator is not simply failing everything. The denominator is the budget minus the
    // dialect's prelude, which is why an openai stream delivering 63 tokens of a 64-frame budget is
    // complete rather than one short.
    #[test]
    fn a_stream_that_delivers_every_token_the_budget_allows_still_holds_the_gate() {
        let sse = serve_sse(crate::metric::STREAM_FRAME_BUDGET, 0);
        let w = stream_window(sse, "/v1/chat/completions", "{}", &[], Dialect::Openai, 2)
            .expect("the window ran");
        let budget = crate::metric::STREAM_FRAME_BUDGET as u64;
        assert_eq!(w.frames, 2 * budget);
        assert_eq!(
            w.expected_content_frames,
            2 * (budget - Dialect::Openai.stream_prelude_frames())
        );
        assert_eq!(w.content_frames, w.expected_content_frames, "{w:?}");
        assert_eq!(w.delivery_ratio(), 1.0);
        assert!(streams_gate_passes(&w), "{w:?}");
    }

    // ── the delivery budget is counted in CONTENT, not in events ────────────────────────────────

    /// An SSE peer SHAPED LIKE A GATEWAY RATHER THAN LIKE THE MOCK: openai's role head, then a
    /// SECOND framing event the mock never sends, then `content` tokens with a keepalive between
    /// each pair. Every token the client asks for is delivered; the stream just costs more events
    /// than the mock's own layout to deliver them.
    ///
    /// This is not a hypothetical peer. Anthropic's real SSE protocol sends `ping` events, a
    /// TRANSLATION cell has the gateway re-emitting the stream in the client's dialect with its own
    /// framing, and a keepalive does the same thing on any dialect.
    fn serve_sse_with_gateway_framing(content: usize) -> SocketAddr {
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
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nConnection: close\r\n\r\n";
                    if c.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    // Two prelude events where the mock sends one: the gateway's framing is its own.
                    let role = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n";
                    let ping = "data: {\"choices\":[{\"index\":0,\"delta\":{}}]}\n\n";
                    for f in [role, ping] {
                        if c.write_all(f.as_bytes()).is_err() {
                            return;
                        }
                    }
                    for i in 0..content {
                        let frame = format!(
                            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"t{i}\"}}}}]}}\n\n"
                        );
                        if c.write_all(frame.as_bytes()).is_err() {
                            return;
                        }
                        if c.write_all(ping.as_bytes()).is_err() {
                            return;
                        }
                        let _ = c.flush();
                    }
                });
            }
        });
        addr
    }

    // A GATEWAY'S OWN FRAMING IS NOT A DELIVERY SHORTFALL.
    //
    // The delivery denominator is `STREAM_FRAME_BUDGET - stream_prelude_frames()`, a constant read
    // off the MOCK's layout, while the numerator is measured on the GATEWAY's stream. While the read
    // stopped after a fixed number of EVENTS, every ping or extra prelude chunk the gateway emitted
    // displaced exactly one content frame: this peer delivers every token asked of it, and an
    // event-budgeted read would have collected 31 of the 63 expected content frames - a ratio of
    // 0.49 against a bound of 1.0, failing AT EVERY RUNG, for a shortfall the gateway did not cause.
    // Reading to the CONTENT budget instead asks the question the metric is for.
    #[test]
    fn a_gateway_that_spends_extra_events_on_framing_still_delivers_every_token() {
        let gw = serve_sse_with_gateway_framing(crate::metric::STREAM_FRAME_BUDGET);
        let w = stream_window(gw, "/v1/chat/completions", "{}", &[], Dialect::Openai, 2)
            .expect("the window ran");
        assert_eq!(
            w.errored, 0,
            "a well-framed event stream is not an error: {w:?}"
        );
        assert_eq!(
            w.content_frames, w.expected_content_frames,
            "every token the budget asks for arrived: {w:?}"
        );
        assert_eq!(w.delivery_ratio(), 1.0, "{w:?}");
        assert!(
            streams_gate_passes(&w),
            "a gateway that inserts framing and loses nothing must hold the gate: {:?}",
            streams_gate_verdict(&w)
        );
        // And it paid for that framing in EVENTS, which is the whole point: `frames` counts every
        // event and so runs past the mock-shaped `expected_frames`, while delivery is judged on the
        // content pair beside it.
        assert!(
            w.frames > w.expected_frames,
            "the extra framing must be visible in the raw event count: {w:?}"
        );
    }

    // The other side of the same read, so the fix is not simply a looser gate: a gateway with the
    // same extra framing that delivers one token FEWER than the budget asks for still fails. The
    // read waits for content rather than for events, so a token that never arrives is the only
    // reason the count can come up short.
    #[test]
    fn a_gateway_that_drops_a_token_fails_the_gate_however_it_frames_the_stream() {
        let content = crate::metric::STREAM_FRAME_BUDGET
            - Dialect::Openai.stream_prelude_frames() as usize
            - 1;
        let gw = serve_sse_with_gateway_framing(content);
        let w = stream_window(gw, "/v1/chat/completions", "{}", &[], Dialect::Openai, 2)
            .expect("the window ran");
        assert_eq!(
            w.errored, 0,
            "the stream existed and was well-framed; it lost a token: {w:?}"
        );
        assert_eq!(w.content_frames, 2 * content as u64, "{w:?}");
        assert!(w.delivery_ratio() < STREAM_MIN_DELIVERY_RATIO, "{w:?}");
        assert!(!streams_gate_passes(&w), "{w:?}");
        let why = streams_gate_verdict(&w).expect("a failing rung publishes a reason");
        assert!(
            why.contains("content frames"),
            "the reason must name what came up short: {why}"
        );
    }

    /// A peer that frames FOREVER and never sends a token: the pathological case a content-budgeted
    /// read has to be bounded against, since the tokens it is waiting for are never coming.
    fn serve_sse_endless_framing() -> SocketAddr {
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
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nConnection: close\r\n\r\n";
                    if c.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    let ping = "data: {\"choices\":[{\"index\":0,\"delta\":{}}]}\n\n";
                    // Until the reader hangs up, which is what the ceiling makes it do.
                    while c.write_all(ping.as_bytes()).is_ok() {
                        let _ = c.flush();
                    }
                });
            }
        });
        addr
    }

    // THE READ STAYS BOUNDED WITHOUT WAITING OUT THE TIMEOUT, and the shortfall is still a failure.
    //
    // A budget counted in content frames has no bound of its own against a peer that keeps framing,
    // and `STREAM_TIMEOUT` alone is 20 seconds per lane - at the concurrencies these searches climb
    // to that is a search that never returns. `STREAM_EVENT_CEILING` stops the read at 4x the frame
    // budget; hitting it with no tokens is a real delivery shortfall, and the gate says so.
    #[test]
    fn an_endless_framing_stream_stops_at_the_event_ceiling_and_still_fails_the_gate() {
        let peer = serve_sse_endless_framing();
        let started = std::time::Instant::now();
        let w = stream_window(peer, "/v1/chat/completions", "{}", &[], Dialect::Openai, 2)
            .expect("the window ran");
        assert!(
            started.elapsed() < crate::metric::STREAM_TIMEOUT,
            "the ceiling, not the deadline, must be what ends this read: {w:?}"
        );
        assert_eq!(
            w.frames,
            2 * crate::metric::STREAM_EVENT_CEILING as u64,
            "each lane reads exactly to the ceiling: {w:?}"
        );
        assert_eq!(w.content_frames, 0, "not one token arrived: {w:?}");
        assert_eq!(
            w.errored, 0,
            "the peer answered 200 and framed correctly - it delivered nothing, which is the \
             delivery clause's finding rather than an errored stream: {w:?}"
        );
        assert!(!streams_gate_passes(&w), "{w:?}");
    }

    // ── one credential header on the wire (ledger RIG-12 remainder) ─────────────────────────────

    // TWO `authorization` HEADERS ON ONE REQUEST IS A MEASUREMENT NOBODY CAN ATTRIBUTE.
    //
    // `headers_for` composed the dialect's credential header and then appended the manifest's
    // verbatim, and `gateways/litellm-rust/definition.json` declares `Authorization: Bearer
    // {GW_AUTH}` today. HTTP does not define which of two same-named headers a server honours, so
    // the gateway authenticated as somebody and published a clean number for a request whose tenant
    // and route we could not state.
    #[test]
    fn only_one_copy_of_a_header_the_rig_owns_reaches_the_wire() {
        let a: SocketAddr = "127.0.0.1:1".parse().expect("addr");
        let mut cfg = test_fixture(a, a);
        // Spelled as the live manifest spells it, capital A and all: HTTP header names are
        // case-insensitive, and a rule that only caught the lowercase one would not have caught the
        // manifest that motivated it.
        cfg.static_headers = vec![
            ("Authorization".into(), "Bearer manifest-token".into()),
            ("x-route".into(), "keep-me".into()),
        ];
        cfg.egress_headers = [(
            "openai".to_string(),
            vec![("authorization".to_string(), "Bearer per-column".to_string())],
        )]
        .into_iter()
        .collect();

        let h = headers_for(&cfg, Dialect::Openai, "openai");
        let auths: Vec<&(String, String)> = h
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("authorization"))
            .collect();
        assert_eq!(
            auths.len(),
            1,
            "exactly one credential header may leave: {h:?}"
        );
        assert_eq!(
            auths[0].1, "Bearer dummy",
            "the surviving one is the rig's own, built from the token this run holds: {h:?}"
        );
        // Nothing else is dropped: a routing header is how a column selects its upstream, and losing
        // one would publish a number for a pairing that was never driven.
        assert!(
            h.contains(&("x-route".to_string(), "keep-me".to_string())),
            "{h:?}"
        );

        // The dialect decides which names it owns, so anthropic's protocol constant is protected
        // too - two `anthropic-version` headers is the same undefined resolution.
        cfg.static_headers = vec![
            ("anthropic-version".into(), "1999-01-01".into()),
            ("X-Api-Key".into(), "manifest-key".into()),
        ];
        cfg.egress_headers = Default::default();
        let h = headers_for(&cfg, Dialect::Anthropic, "anthropic");
        assert_eq!(
            h.iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("anthropic-version"))
                .count(),
            1,
            "{h:?}"
        );
        assert_eq!(
            h.iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("x-api-key"))
                .count(),
            1,
            "{h:?}"
        );
        assert!(
            h.contains(&("x-api-key".to_string(), "dummy".to_string())),
            "{h:?}"
        );
        assert!(
            h.contains(&("anthropic-version".to_string(), "2023-06-01".to_string())),
            "{h:?}"
        );
    }

    // ── a rung with no reading has no failure count ─────────────────────────────────────────────

    // ── the derived mock ceiling, and the engine-fault check that replaced the old suppression ──────

    // ARITHMETIC, NOT A MEASUREMENT, and this is the arithmetic. The mock sleeps `interval` before every
    // delta except the first, so `chunks` frames take `(chunks - 1) * interval` and c concurrent streams
    // carry `c * chunks` of them in that time. Both terms come from the variables the MOCK reads, so
    // this test states the identity rather than a remembered number.
    #[test]
    fn the_mock_ceiling_is_the_mocks_own_declared_pacing_and_nothing_else() {
        let chunks = f64::from(mock_stream_chunks());
        let interval_s = stream_pacing_interval_ms() as f64 / 1000.0;
        for c in [1u32, 8, 256, 1024, 16_384] {
            let want = f64::from(c) * chunks / ((chunks - 1.0) * interval_s);
            let got = mock_frame_ceiling_fps(c);
            assert!(
                (got - want).abs() < 1e-6,
                "c={c}: {got} is not {chunks} frames per stream over {interval_s}s gaps"
            );
        }
        // Linear in concurrency, because the mock's pacing is per stream and the streams are concurrent.
        assert!(
            (mock_frame_ceiling_fps(2048) - 2.0 * mock_frame_ceiling_fps(1024)).abs() < 1e-6,
            "twice the streams is twice the frames at the same pace"
        );
    }

    // THE NUMBER THIS BOX ACTUALLY HAS, so a defaults change cannot quietly move the ceiling without a
    // test noticing. 64 frames 20ms apart is 1.26s per stream; 1024 streams carry 65536 frames in that
    // time, which is 52013 frames/sec - the figure the 2026-07-29 investigation turned on. The measured
    // reference that day read 25893 (50% of physics) and the gateway leg 43297 (83%): the gateway beat
    // the disadvantaged CONTROL by 1.67x while sitting comfortably under the real bound, and a chosen
    // 1.5x factor discarded it on that basis.
    #[test]
    fn the_ceiling_reproduces_the_bench_boxs_own_measured_night() {
        // Only meaningful on the box's defaults; if either knob is set, the identity above is the test.
        if mock_stream_chunks() != 64 || stream_pacing_interval_ms() != 20 {
            return;
        }
        let ceiling = mock_frame_ceiling_fps(1024);
        assert!(
            (ceiling - 52_012.7).abs() < 1.0,
            "1024 x 64 frames over 1.26s is 52013 frames/sec, got {ceiling}"
        );
        for (leg, observed, want_share) in [
            ("direct control", 25_893.0),
            ("through the gateway", 43_297.0),
        ]
        .iter()
        .zip([0.4978, 0.8325])
        .map(|((l, o), w)| (*l, *o, w))
        {
            let share = observed / ceiling;
            assert!(
                (share - want_share).abs() < 0.001,
                "{leg} read {observed}, which is {share} of physics"
            );
            assert!(
                share < 1.0,
                "{leg} did not exceed the mock's own pacing, so nothing that night was impossible"
            );
        }
    }

    // A ceiling of zero rather than an infinity when there is nothing to bound. An infinity would make
    // every headroom fraction 0.0 and read as "miles below the rig" on every cell.
    #[test]
    fn no_streams_means_no_frame_rate_to_bound_against() {
        assert_eq!(mock_frame_ceiling_fps(0), 0.0);
    }

    // ── engine_fault: exact, and only where an exact bound exists ───────────────────────────────────

    // A window at its budget is the SUCCESS case and must never be called a fault. This is the shape
    // every clean rung has (`content=64512/64512` in the field logs), and the old rig comparison
    // suppressed exactly these.
    #[test]
    fn a_window_delivering_exactly_its_content_budget_is_not_a_fault() {
        let w = StreamWindow {
            http_status_counts: Default::default(),
            concurrency: 1024,
            streams: 1024,
            errored: 0,
            error_kinds: StreamErrorKinds::default(),
            host_before: HostState::default(),
            frames: 65_536,
            expected_frames: 65_536,
            content_frames: 64_512,
            expected_content_frames: 64_512,
            stalls: 0,
            elapsed_s: 1.26,
        };
        assert_eq!(w.engine_fault(), None, "{w:?}");
    }

    // MORE MODEL OUTPUT THAN THE MOCK COULD HAVE SENT IS OUR BUG. The gateway cannot invent tokens, so
    // there is no gateway behaviour that produces this and no rig capacity that explains it - the only
    // honest label is a fault of ours. Exact: one frame over budget is over budget, with no tolerance
    // to tune.
    #[test]
    fn counting_more_content_than_the_mock_can_send_is_this_engines_fault() {
        let w = StreamWindow {
            http_status_counts: Default::default(),
            concurrency: 1024,
            streams: 1024,
            errored: 0,
            error_kinds: StreamErrorKinds::default(),
            host_before: HostState::default(),
            frames: 65_536,
            expected_frames: 65_536,
            content_frames: 64_513,
            expected_content_frames: 64_512,
            stalls: 0,
            elapsed_s: 1.26,
        };
        let why = w.engine_fault().expect("one frame over budget is a fault");
        assert!(why.contains("64513") && why.contains("64512"), "{why}");
        assert!(
            why.contains("counted wrong"),
            "it must read as OUR defect, not as a finding about the gateway: {why}"
        );
    }

    // EXTRA SSE EVENTS ARE LEGAL AND MUST NOT BE A FAULT. A gateway that inserts pings or re-frames a
    // translated stream spends more events than the mock's own layout would - Ledger RIG-11, and the
    // whole reason the delivery gate counts content frames. Bounding the event count would fail honest
    // gateways for their framing style, so this asserts the bound is NOT there.
    #[test]
    fn a_gateway_that_adds_its_own_framing_is_not_a_fault() {
        let w = StreamWindow {
            http_status_counts: Default::default(),
            concurrency: 256,
            streams: 256,
            errored: 0,
            error_kinds: StreamErrorKinds::default(),
            host_before: HostState::default(),
            // Well over the mock's own event layout: pings between every delta.
            frames: 40_000,
            expected_frames: 16_384,
            // Content exactly at budget - not one token more.
            content_frames: 16_128,
            expected_content_frames: 16_128,
            stalls: 0,
            elapsed_s: 1.26,
        };
        assert_eq!(
            w.engine_fault(),
            None,
            "extra framing is the gateway's style, not our miscount: {w:?}"
        );
    }

    // A rate that is not a rate. `fps` divides counts by a wall clock, so a non-finite result means the
    // clock or the counter is broken - and an infinity would win every peak search it appeared in.
    #[test]
    fn a_rate_that_is_not_finite_is_this_engines_fault() {
        let w = StreamWindow {
            http_status_counts: Default::default(),
            concurrency: 8,
            streams: 8,
            errored: 0,
            error_kinds: StreamErrorKinds::default(),
            host_before: HostState::default(),
            frames: 512,
            expected_frames: 512,
            content_frames: 504,
            expected_content_frames: 504,
            stalls: 0,
            elapsed_s: f64::NAN,
        };
        let why = w.engine_fault().expect("a NaN clock is a fault");
        assert!(why.contains("is wrong"), "{why}");
    }
}

#[cfg(test)]
mod stream_stop_tests {
    use super::*;

    // ONE SENTENCE FOR FIVE OUTCOMES WAS THE BUG, so the test is that the five outcomes say five
    // different things - and that the two which are OURS are attributed to the harness.
    #[test]
    fn each_way_the_stream_search_ends_reports_its_own_cause() {
        let proved = 3144;
        let budget = MAX_CEILING_STEPDOWNS;
        let cases = [
            StreamStop::RigRanShort {
                measured: 1,
                wanted: 3,
            },
            StreamStop::FloorReached { last: 4 },
            StreamStop::SteppedRungFailed { at: 1572 },
            StreamStop::WindowUnavailable { at: 786 },
            StreamStop::BudgetExhausted,
        ];
        let texts: Vec<String> = cases.iter().map(|c| c.describe(proved, budget)).collect();
        for (i, a) in texts.iter().enumerate() {
            for (j, b) in texts.iter().enumerate() {
                assert!(
                    i == j || a != b,
                    "two different endings publish the SAME sentence, which is the defect: {a}"
                );
            }
            assert!(
                a.contains("3144"),
                "every reason names the concurrency the bisection proved"
            );
        }

        // THE ATTRIBUTION, which is the half that matters. A window the RIG failed to take is not a
        // fact about the gateway, and filing it under NotMeasured would put our shortfall among the
        // gateway's results.
        assert!(
            matches!(
                StreamStop::RigRanShort {
                    measured: 1,
                    wanted: 3
                }
                .absent_kind(),
                Absent::HarnessError
            ),
            "a rig shortfall must be a HarnessError, not a gateway measurement"
        );
        assert!(
            matches!(
                StreamStop::WindowUnavailable { at: 1 }.absent_kind(),
                Absent::HarnessError
            ),
            "a window we could not take is our failure"
        );
        assert!(
            matches!(
                StreamStop::BudgetExhausted.absent_kind(),
                Absent::NotMeasured
            ),
            "exhausting the step-down budget IS a statement about the gateway"
        );
        assert!(
            matches!(
                StreamStop::SteppedRungFailed { at: 1 }.absent_kind(),
                Absent::NotMeasured
            ),
            "a rung that failed the gate is the gateway's result"
        );

        // And the rig case must SAY it was the rig, in words a reader of the board will see.
        let rig = StreamStop::RigRanShort {
            measured: 1,
            wanted: 3,
        }
        .describe(proved, budget);
        assert!(
            rig.contains("RIG ran short") && rig.contains("not the gateway"),
            "the rig's own shortfall must name itself rather than reading as the gateway's failure: {rig}"
        );
    }
}

#[cfg(test)]
mod contamination_tests {
    use super::*;

    /// The guard must NOT fire where draining cannot explain anything - otherwise it becomes a
    /// universal excuse that relabels real gateway failures as rig faults, which flatters the
    /// subject and is the more dangerous mirror of the bug it fixes.
    #[test]
    fn the_contamination_guard_only_applies_where_draining_could_explain_it() {
        let fires = |proven: u32, at: u32| proven > STREAM_SETTLE_FREE_BELOW && at <= proven;
        assert!(fires(4096, 3088), "busbar's real case must be caught");
        assert!(
            !fires(2, 1),
            "a rung failing at c=1 under c=2 has no residue to blame"
        );
        assert!(
            !fires(4096, 5000),
            "a failure ABOVE the proven rung is ordinary evidence"
        );
        assert!(
            !fires(STREAM_SETTLE_FREE_BELOW, 8),
            "at or below the settle threshold, no excuse"
        );
    }

    // Reconfirmation failure is an observed inconsistency, not proof of a rig fault.
    #[test]
    fn inconsistent_reconfirmation_keeps_the_cause_unresolved() {
        let stop = StreamStop::ReconfirmationUnresolved {
            at: 3088,
            proven: 4096,
        };
        assert_eq!(
            stop.absent_kind(),
            Absent::NotMeasured,
            "a previously clean rung does not identify the cause of a later failure"
        );
        assert!(
            !stop.floor_fallback_ok(),
            "the host is still a suspect, so no floor is published from it"
        );
        let detail = stop.describe(6176, 6);
        assert!(detail.contains("unresolved"), "{detail}");
        assert!(!detail.contains("our rig not having drained"), "{detail}");
        // The endings that ARE about the gateway must stay that way, or this variant has just
        // laundered every real failure into a rig excuse.
        assert_eq!(
            StreamStop::SteppedRungFailed { at: 100 }.absent_kind(),
            Absent::NotMeasured
        );
        assert_eq!(
            StreamStop::BudgetExhausted.absent_kind(),
            Absent::NotMeasured
        );
        assert_eq!(
            StreamStop::FloorReached { last: 8 }.absent_kind(),
            Absent::NotMeasured
        );
    }

    /// The sentence has to carry BOTH concurrencies, because the impossibility is the relation
    /// between them - either number alone reads like an ordinary failure.
    #[test]
    fn the_contaminated_reason_names_the_rung_and_what_the_cell_had_already_carried() {
        let d = StreamStop::ReconfirmationUnresolved {
            at: 3088,
            proven: 4096,
        }
        .describe(6176, 6);
        assert!(d.contains("c=3088"), "must name the rung that failed: {d}");
        assert!(
            d.contains("c=4096"),
            "must name what this cell already carried: {d}"
        );
        assert!(
            d.contains("c=6176"),
            "must name what the bisection proved: {d}"
        );
    }

    /* THE SETTLE IS PROPORTIONAL, FREE AT THE BOTTOM, AND CAPPED. Each of those is load-bearing: a
    flat pause sized for c=8,192 would be pure schedule cost on the dozen small rungs every cell
    walks through, and an uncapped one is a field sweep whose duration nobody predicted. */
    #[test]
    fn the_stream_settle_is_free_below_the_threshold_and_capped_above_it() {
        let ms = |c: u32| {
            if c <= STREAM_SETTLE_FREE_BELOW {
                0
            } else {
                (u64::from(c) * STREAM_SETTLE_MS_PER_1K / 1000).min(STREAM_SETTLE_MAX_MS)
            }
        };
        assert_eq!(ms(1), 0, "a single stream leaves nothing to drain");
        assert_eq!(
            ms(STREAM_SETTLE_FREE_BELOW),
            0,
            "at the threshold it is still free"
        );
        assert!(
            ms(STREAM_SETTLE_FREE_BELOW + 1) > 0,
            "and just above it, it is not"
        );
        assert!(
            ms(2048) > ms(1024),
            "it must scale with what the last window drove"
        );
        assert_eq!(ms(100_000), STREAM_SETTLE_MAX_MS, "and it must be bounded");
        // busbar's real case: the c=3,088 step-down that failed after c=6,144 passed clean.
        assert!(
            ms(6176) >= 6_000,
            "the rungs that actually broke must get a real pause, got {}",
            ms(6176)
        );
    }
}

#[cfg(test)]
mod stream_error_kind_tests {
    use super::*;
    use crate::http::{SseEnd, SseOutcome};

    fn outcome(status: Option<u16>, frames: usize, end: SseEnd) -> SseOutcome {
        SseOutcome {
            status,
            frames: vec!["x".into(); frames],
            frame_offsets_us: vec![1; frames],
            content_frames: frames as u64,
            end,
        }
    }

    /* THE WHOLE POINT IS ATTRIBUTION, so the ordering inside `add` is load-bearing rather than
    stylistic. A refused connection has no status and no frames; if frames were tested first,
    every refused connection would be filed as "no frames" and the one distinction this type
    exists to draw - the peer declining a connection vs the peer answering badly - would be
    erased in exactly the case we need it. */
    #[test]
    fn each_error_is_filed_under_the_thing_that_actually_went_wrong() {
        let mut k = StreamErrorKinds::default();
        k.add(&outcome(
            None,
            0,
            SseEnd::ConnectionFailed("refused".into()),
        ));
        assert_eq!(
            (k.connect_failed, k.no_frames),
            (1, 0),
            "a refused connection must not be filed as 'answered 2xx but sent nothing'"
        );

        let mut k = StreamErrorKinds::default();
        k.add(&outcome(Some(503), 0, SseEnd::StreamClosed));
        assert_eq!(
            (k.status, k.no_frames),
            (1, 0),
            "a non-2xx is a status error, not a frame famine"
        );

        // Connected, but no response head ever came back: the peer never ANSWERED, so this must
        // not read as a gateway that answered with an error status.
        for end in [SseEnd::Timeout, SseEnd::StreamClosed] {
            let mut k = StreamErrorKinds::default();
            k.add(&outcome(None, 0, end));
            assert_eq!(
                (k.no_response, k.status, k.connect_failed),
                (1, 0, 0),
                "no response head is its own class, not a status error"
            );
        }

        let mut k = StreamErrorKinds::default();
        k.add(&outcome(Some(200), 0, SseEnd::StreamClosed));
        assert_eq!(
            k.no_frames, 1,
            "a 2xx that delivered nothing is its own finding"
        );

        let mut k = StreamErrorKinds::default();
        k.add(&outcome(
            Some(200),
            3,
            SseEnd::NotAnEventStream("text/html".into()),
        ));
        assert_eq!(
            k.not_event_stream, 1,
            "a 2xx that is not SSE is a protocol error"
        );

        let mut k = StreamErrorKinds::default();
        k.add(&outcome(
            Some(200),
            3,
            SseEnd::Malformed("bad frame".into()),
        ));
        assert_eq!(
            k.not_event_stream, 1,
            "malformed shares the protocol-error class"
        );
    }

    /// The breakdown must account for every error, or a reader subtracting the parts from the total
    /// finds a remainder with no name and learns nothing.
    #[test]
    fn the_kinds_sum_to_the_errored_count() {
        let outcomes = [
            outcome(None, 0, SseEnd::ConnectionFailed("reset".into())),
            outcome(Some(502), 0, SseEnd::StreamClosed),
            outcome(None, 0, SseEnd::Timeout),
            outcome(Some(200), 0, SseEnd::Timeout),
            outcome(Some(200), 2, SseEnd::Malformed("x".into())),
        ];
        let mut k = StreamErrorKinds::default();
        let mut errored = 0u64;
        for o in &outcomes {
            if stream_errored(o) {
                errored += 1;
                k.add(o);
            }
        }
        assert_eq!(
            k.total(),
            errored,
            "every counted error must land in exactly one class"
        );
        assert_eq!(
            errored, 5,
            "this fixture must actually produce errors to be testing anything"
        );
    }

    /// Rig-side ends never reach the classifier - `stream_window` discards the whole window - so they
    /// must not be classifiable as a gateway error even if one leaked through.
    #[test]
    fn rig_side_ends_are_not_gateway_errors() {
        for end in [
            SseEnd::RigExhausted("EADDRNOTAVAIL".into()),
            SseEnd::RigRefused("no credential".into()),
        ] {
            assert!(
                !stream_errored(&outcome(None, 0, end)),
                "the rig running out is never the gateway's error rate"
            );
        }
    }
}

#[cfg(test)]
mod stepdown_tests {
    /// The step-down rule, extracted so it can be exercised without a rig. Mirrors the branch in
    /// `cell_streams`: bisect the bracket when there is one, halve only when there is not.
    fn next_rung(proven_clean: u32, lo: u32, ceiling: u32) -> u32 {
        let known_good = if proven_clean > 0 {
            proven_clean.max(lo)
        } else {
            lo
        };
        if known_good < ceiling {
            let mid = known_good + (ceiling - known_good) / 2;
            if mid >= ceiling {
                known_good
            } else {
                mid
            }
        } else {
            ceiling / 2
        }
    }

    /* THE DEFECT THIS REPLACES, ON THE REAL NUMBERS. busbar proved every rung to 4,096, bisected to
    6,176, could not confirm it, and halved to 3,088 - below a concurrency it had already carried
    cleanly, discarding the whole bracket. A later run confirmed the true ceiling at 5,120, which
    is inside the bracket halving threw away and nowhere near 3,088. */
    #[test]
    fn the_step_down_stays_inside_the_bracket_the_search_paid_for() {
        let next = next_rung(4096, 1, 6176);
        assert!(
            next > 4096,
            "must not step below a rung this cell already carried cleanly, got {next}"
        );
        assert!(
            next < 6176,
            "must step below the rung that failed confirmation, got {next}"
        );
        assert_eq!(next, 5136, "bisects the bracket");
        assert_ne!(next, 3088, "the old halving answer must not survive");
    }

    /// Halving is still right when there is NO bracket - confirmation failed at the known-good rung
    /// itself, so nothing below it is known and there is nothing to bisect.
    #[test]
    fn halving_survives_only_where_there_is_no_information_to_bisect() {
        assert_eq!(
            next_rung(8192, 1, 8192),
            4096,
            "no bracket: fall back to halving"
        );
        assert_eq!(
            next_rung(0, 1, 1024),
            512,
            "nothing proven clean: bisect from the search floor"
        );
    }

    /// The search must always make progress downward, or it loops until the step-down budget runs
    /// out and publishes nothing - the exact failure this whole change exists to remove.
    #[test]
    fn every_step_makes_downward_progress() {
        for (pc, lo, ceil) in [
            (4096u32, 1u32, 6176u32),
            (100, 1, 101),
            (2, 1, 3),
            (1, 1, 2),
            (0, 1, 2),
        ] {
            let n = next_rung(pc, lo, ceil);
            assert!(
                n < ceil,
                "step-down from {ceil} (proven {pc}) must go DOWN, got {n}"
            );
        }
    }
}

#[cfg(test)]
mod gateway_recovery_tests {
    use super::*;

    /* THE WHOLE POINT IS THAT THIS ONE IS THEIRS. A gateway that stops serving after an overload and
    does not come back is a finding about the gateway, so filing it under HarnessError would be
    the attribution error running in reverse - hiding a real gateway limitation behind our own
    fault, which is just as dishonest as the inverse and rather more flattering. */
    #[test]
    fn a_gateway_that_never_recovers_is_the_gateways_result() {
        assert_eq!(
            StreamStop::GatewayDidNotRecover {
                at: 4096,
                proven: 8192,
                restart_cleared: true
            }
            .absent_kind(),
            Absent::NotMeasured,
            "a gateway that will not serve again is not a rig fault"
        );
        // A restart that did not help does not prove whether the gateway, upstream or rig caused
        // the regression, so it is not filed as ours either.
        assert_eq!(
            StreamStop::ReconfirmationUnresolved {
                at: 3088,
                proven: 4096
            }
            .absent_kind(),
            Absent::NotMeasured
        );
    }

    /// "Wedged until restarted" and "wedged and stayed wedged" are different claims about the
    /// gateway, and a reader deciding whether to run it in production needs to know which.
    #[test]
    fn the_reason_distinguishes_a_restart_that_helped_from_one_that_did_not() {
        let cleared = StreamStop::GatewayDidNotRecover {
            at: 4096,
            proven: 8192,
            restart_cleared: true,
        }
        .describe(8192, 6);
        let stuck = StreamStop::GatewayDidNotRecover {
            at: 4096,
            proven: 8192,
            restart_cleared: false,
        }
        .describe(8192, 6);
        assert!(
            cleared.contains("only after the harness restarted it"),
            "{cleared}"
        );
        assert!(stuck.contains("a restart did not bring it back"), "{stuck}");
        assert_ne!(cleared, stuck, "the two outcomes must not read identically");
        for d in [&cleared, &stuck] {
            assert!(d.contains("c=8192"), "must name what it had carried: {d}");
            assert!(d.contains("c=4096"), "must name the rung that failed: {d}");
        }
    }

    // A RESTART THAT FAILS INSIDE THE STREAM SEARCH IS OURS, and it is named as a restart failure,
    // not as an undrained host.
    #[test]
    fn a_failed_stream_restart_is_a_harness_error_named_as_a_restart_failure() {
        let stop = StreamStop::RestartFailed {
            at: 3088,
            proven: 4096,
        };
        assert_eq!(stop.absent_kind(), Absent::HarnessError);
        assert!(!stop.floor_fallback_ok());
        let d = stop.describe(6176, MAX_CEILING_STEPDOWNS);
        assert!(
            d.contains("restart") && d.contains("c=3088") && d.contains("c=4096"),
            "{d}"
        );
        assert!(!d.contains("drained"), "not the rig-drain story: {d}");
    }
}

#[cfg(test)]
mod restart_attribution_tests {
    use super::*;

    /* THE RESTART IS AN ATTRIBUTION TEST AND ITS TWO OUTCOMES BLAME OPPOSITE THINGS. Getting this
    backwards is not a cosmetic error: "a restart fixed it" means the gateway was wedged, while
    "a restart did not fix it" means a brand-new process still fails, which leaves our host as the
    only thing that changed. The second is the flattering direction - it would let us print a
    gateway limitation we caused - so it is the one worth a test. */
    fn stop_for(restart_cleared: bool, at: u32, proven: u32) -> StreamStop {
        if restart_cleared {
            StreamStop::GatewayDidNotRecover {
                at,
                proven,
                restart_cleared,
            }
        } else {
            StreamStop::ReconfirmationUnresolved { at, proven }
        }
    }

    #[test]
    fn a_restart_that_helps_blames_the_gateway_and_one_that_does_not_stays_unresolved() {
        assert_eq!(
            stop_for(true, 4096, 8192).absent_kind(),
            Absent::NotMeasured,
            "a restart clearing it proves the old process was wedged - that is the gateway's"
        );
        assert_eq!(
            stop_for(false, 4096, 8192),
            StreamStop::ReconfirmationUnresolved {
                at: 4096,
                proven: 8192
            },
            "a FRESH gateway still failing a rung it carried leaves the cause unresolved"
        );
    }

    /// Both reasons must name the rung and what the cell had carried, because the impossibility is
    /// the relation between them - either number alone reads like an ordinary failure.
    #[test]
    fn both_outcomes_explain_themselves_with_both_concurrencies() {
        for cleared in [true, false] {
            let d = stop_for(cleared, 4096, 8192).describe(8192, 6);
            assert!(d.contains("c=4096") && d.contains("c=8192"), "{d}");
        }
    }
}

/* ── THE SEARCH SIMULATOR ─────────────────────────────────────────────────────────────────────────

Every defect in the sustained-stream search this session was found by running fourteen EC2 boxes
for hours and reading the wreckage: halving past the bracket, giving up with budget unspent, and
filing a wedged gateway as a dirty rig. All three are defects in a PURE FUNCTION - pick a rung,
measure, confirm by majority, step down, attribute - which needs no gateway, no mock, and no box
to exercise. Using a twelve-hour field run as the test harness for that function is what made the
bugs expensive and what made them take three rounds to find.

This drives the REAL search (`sweep_streams_cell`) against synthetic gateways whose true ceiling is
declared up front, so the assertions can be about correctness rather than plausibility: did the
search find the ceiling it was told to find, and when it could not, did it say so honestly?

The server models CAPACITY the way a gateway actually saturates - on concurrently-open lanes, not
on accept order - so a window at c=N genuinely presents N simultaneous connections and the model
decides what that does. */
#[cfg(test)]
mod search_simulator {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// How a synthetic gateway behaves as concurrent lanes pile up.
    #[derive(Clone, Copy, Debug)]
    enum Model {
        /// Serves cleanly up to `cap`, refuses everything above it. The easy case, and the one a
        /// bisection should nail exactly.
        KnifeEdge { cap: usize },
        /// Serves up to `cap`; past it, delivers a short stream instead of erroring - a DELIVERY
        /// shortfall, which fails the gate without counting as an errored stream. plano's real
        /// failures had zero errors and looked exactly like this.
        Shortfall { cap: usize },
        /// Serves up to `cap`, but once it has ever seen more than `wedge_at` concurrent lanes it
        /// refuses everything from then on, permanently. aisix: seventeen consecutive failures
        /// including rungs it had just carried.
        Wedge { cap: usize, wedge_at: usize },
    }

    /// A synthetic gateway. Returns its address and the counter of peak concurrency it ever saw.
    fn sim_gateway(model: Model) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        let live = Arc::new(AtomicUsize::new(0));
        let wedged = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let live = Arc::clone(&live);
                let wedged = Arc::clone(&wedged);
                std::thread::spawn(move || {
                    /* COUNT THE LANE AS OPEN FOR AS LONG AS IT IS OPEN, AND ALWAYS PUT IT BACK.
                    The first version decremented on each exit path by hand and leaked: after the
                    c=16 rung, ~24 lanes were still counted live, so a c=2 window presented "26
                    concurrent" to a gateway capped at 24 and was refused. The simulator wedged
                    itself and every rung after c=16 failed - which looked exactly like a search
                    defect and was not. A drop guard cannot leak, whatever the exit path. */
                    struct Lane(Arc<AtomicUsize>);
                    impl Drop for Lane {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    /* COUNT IN-FLIGHT REQUESTS, NOT OPEN SOCKETS. The engine drives a POOLED http
                    client, so idle connections stay open between windows and sit blocked in the
                    read below. Counting those as load meant the pool alone could exceed the
                    model's capacity, and every rung after the first failure was refused - the
                    simulator wedging itself and looking precisely like a search that had wedged.
                    Capacity is about requests being served, which is what this now measures. */
                    /* AND BOUND THE WRITES. When a window fails its gate the engine drops those
                    lanes, the socket buffer fills, and an unbounded `write_all` blocks in the
                    kernel FOREVER - holding its lane counted as in-flight for the rest of the
                    run. That is what made every rung after the first failure look refused: the
                    simulator's own stuck writers, not the model. */
                    let _ = c.set_write_timeout(Some(std::time::Duration::from_millis(250)));
                    let _ = c.set_read_timeout(Some(std::time::Duration::from_millis(250)));
                    let mut b = [0u8; 8192];
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return; // a pooled socket that never carried a request is not load
                    }
                    live.fetch_add(1, Ordering::SeqCst);
                    let _lane = Lane(Arc::clone(&live));
                    /* LET THE WHOLE WINDOW ARRIVE BEFORE JUDGING IT. Deciding on the count at the
                    instant each request lands measures arrival order, not concurrency: a fast
                    lane completes and releases before its peers connect, so a window at c=64 was
                    presenting ~40 simultaneous requests and passed on a gateway capped at 40.
                    That made the harness's fidelity depend on scheduling - it passed alone and
                    failed under a parallel test run, which is a fixture nobody can trust.
                    Waiting a beat lets every lane of the window land, so the count is the
                    window's real concurrency. */
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    let n = live.load(Ordering::SeqCst);
                    let (cap, short, wedge_at) = match model {
                        Model::KnifeEdge { cap } => (cap, false, usize::MAX),
                        Model::Shortfall { cap } => (cap, true, usize::MAX),
                        Model::Wedge { cap, wedge_at } => (cap, false, wedge_at),
                    };
                    if n > wedge_at {
                        wedged.store(1, Ordering::SeqCst);
                    }
                    let stuck = wedged.load(Ordering::SeqCst) == 1;
                    let over = n > cap || stuck;
                    if over && !short {
                        // Refuse: a real non-2xx, which is what every observed failure actually was.
                        let _ = c.write_all(b"HTTP/1.1 503 Busy\r\ncontent-length: 0\r\n\r\n");
                        return;
                    }
                    let _ =
                        c.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n");
                    let _ = c.write_all(
                        b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                    );
                    let frames = if over {
                        1
                    } else {
                        crate::metric::STREAM_FRAME_BUDGET
                    };
                    for i in 0..frames {
                        let _ = c.write_all(
                            format!(
                                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"f{i}\"}}}}]}}\n\n"
                            )
                            .as_bytes(),
                        );
                    }
                    // Hold the lane until the client stops reading, so a window's lanes genuinely
                    // overlap. Bounded by the read timeout, so an abandoned lane cannot pile up.
                    let mut sink = [0u8; 64];
                    let _ = c.read(&mut sink);
                });
            }
        });
        addr
    }

    fn search(model: Model, lo: u32, hi: u32) -> CellStreams {
        let gw = sim_gateway(model);
        // THE MOCK NEEDS ITS OWN SERVER. Pointing both legs at one address let the engine's probe and
        // its direct-to-mock reference open lanes that the capacity model counted as load, so a
        // window at c=8 presented far more than eight lanes to a gateway capped at 24 and the search
        // walked down to nothing. The model must see the GATEWAY's lanes and only those.
        let mock = sim_gateway(Model::KnifeEdge { cap: usize::MAX });
        let cfg = super::tests::cfg_for(gw, mock);
        let id = CellId::new("openai", "openai");
        sweep_streams_cell(&cfg, &id, lo, hi)
    }
    /* ── the assertions ──────────────────────────────────────────────────────────────────────────
    Each names the real defect it would have caught. They are about CORRECTNESS - the ceiling is
    declared, so "did it find it" is answerable - rather than about the output looking reasonable,
    which is the bar that let three defects through. */

    /* THE MODEL'S CEILING IS APPROXIMATE, AND THE ASSERTIONS SAY SO.
    Capacity is decided on lanes in flight at the moment each request arrives, and a window's lanes
    RAMP - the first has finished reading before the last has connected - so a window at c=26 may
    never present 26 simultaneous requests to a gateway capped at 24, and passes. That slack is a
    property of the harness, not of the search, and pretending otherwise would mean tuning the
    search to satisfy a fixture.

    So the bar is "within a quarter", which is loose enough to survive the ramp and far tighter
    than any defect this exists to catch: halving past the bracket put busbar at 3,088 against a
    true 5,120, and giving up early published nothing at all. A 2x error cannot hide in +-25%. */
    const SLACK: f64 = 1.25;

    /// The base case. A gateway with a hard ceiling must be measured at about that ceiling.
    #[test]
    fn a_knife_edge_ceiling_is_found() {
        for cap in [24usize, 40] {
            let r = search(Model::KnifeEdge { cap }, 1, 128);
            let got = r
                .concurrency
                .value()
                .copied()
                .expect("a hard ceiling must yield a number");
            let lo = (cap as f64 / SLACK) as u32;
            let hi = (cap as f64 * SLACK) as u32;
            assert!(
                (lo..=hi).contains(&got),
                "declared ceiling {cap}, search published {got} - outside [{lo}, {hi}]"
            );
        }
    }

    /* THE HALVING DEFECT. busbar carried every rung to c=4,096, bisected to c=6,176, could not
    confirm it, and halved to c=3,088 - BELOW a concurrency it had already carried, discarding the
    whole bracket. A search that does that lands far under the true ceiling, which is exactly what
    this asserts against: the answer must be the ceiling, not something under the floor it proved. */
    #[test]
    fn the_search_never_lands_below_a_concurrency_it_already_carried() {
        for cap in [12usize, 20, 33] {
            let r = search(Model::KnifeEdge { cap }, 1, 128);
            let got = r.concurrency.value().copied();
            if let Some(v) = got {
                assert!(
                    (v as f64) >= cap as f64 / SLACK,
                    "declared {cap}, published {v} - a step-down that discards its bracket lands here"
                );
            }
            // Every rung it probed and passed is a rung it carried; none may exceed the true cap.
            for p in &r.points {
                if p.passed {
                    assert!(
                        (p.concurrency as f64) <= cap as f64 * SLACK,
                        "passed at c={} on a gateway capped at {cap} - beyond the harness's ramp slack",
                        p.concurrency
                    );
                }
            }
        }
    }

    /* THE PREMATURE-TERMINATION DEFECT. plano's stepped rung failed one window and the search
    stopped, leaving every concurrency between it and the carried rung untried. A gateway with a
    real, findable ceiling must not come back empty. */
    #[test]
    fn a_findable_ceiling_is_never_published_as_nothing() {
        for cap in [9usize, 17, 40] {
            let r = search(Model::KnifeEdge { cap }, 1, 128);
            assert!(
                r.concurrency.value().is_some(),
                "gateway with a hard ceiling at {cap} published NO number - the search gave up while \
                 an answer was available (this is plano anthropic>anthropic)"
            );
        }
    }

    /// A delivery shortfall fails the gate with ZERO errors - plano's real failures looked exactly
    /// like this, and a search that only understands errored streams would climb straight past it.
    #[test]
    fn a_delivery_shortfall_bounds_the_ceiling_just_like_an_error_does() {
        let r = search(Model::Shortfall { cap: 16 }, 1, 64);
        for p in &r.points {
            if p.passed {
                assert!(
                    (p.concurrency as f64) <= 16.0 * SLACK,
                    "c={} passed against a gateway that goes short above 16",
                    p.concurrency
                );
            }
        }
    }

    /* THE WEDGE. Once the gateway stops serving, no number is knowable - so the only correct
    outcomes are "no number" or "a number at or below the true cap". What must NEVER happen is a
    number ABOVE the cap, which would be the search publishing the wedge as capacity. */
    #[test]
    fn a_wedged_gateway_never_yields_a_number_above_its_real_ceiling() {
        let r = search(
            Model::Wedge {
                cap: 16,
                wedge_at: 32,
            },
            1,
            128,
        );
        if let Some(v) = r.concurrency.value().copied() {
            assert!(
                (v as f64) <= 16.0 * SLACK,
                "gateway wedges above 32 and truly carries 16, but the search published {v}"
            );
        }
    }

    /// Whatever the model, a published rung must have actually held its own windows in the trace.
    /// The summary and the evidence cannot be allowed to disagree.
    #[test]
    fn a_published_rung_held_a_majority_of_its_own_windows_in_every_model() {
        for m in [
            Model::KnifeEdge { cap: 20 },
            Model::Shortfall { cap: 20 },
            Model::Wedge {
                cap: 12,
                wedge_at: 48,
            },
        ] {
            let r = search(m, 1, 64);
            let Some(v) = r.concurrency.value().copied() else {
                continue;
            };
            let at: Vec<bool> = r
                .points
                .iter()
                .filter(|p| p.concurrency == v)
                .map(|p| p.passed)
                .collect();
            assert!(
                !at.is_empty(),
                "{m:?}: published c={v} with no window at that concurrency"
            );
            assert!(
                at.iter().filter(|x| **x).count() * 2 > at.len(),
                "{m:?}: published c={v} on {:?} - not a majority",
                at
            );
        }
    }
}
