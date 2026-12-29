// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// The engine binary. Subcommands mirror the shell functions one for one, taking the same input on
// stdin and printing the same thing on stdout, so a differential harness can run both
// implementations over generated inputs and diff them: parity that is executed catches more than
// parity that is only reviewed by eye.
//
// This is a separate crate target from the library (its own root, not lib.rs), so it needs its own
// copy of the same test-only unwrap/expect/panic exemption lib.rs documents.
#![cfg_attr(test, allow(clippy::panic, clippy::unwrap_used, clippy::expect_used))]

use std::io::Read;
use std::process::ExitCode;

use otb_engine::gen::{self, GenConfig};
use otb_engine::stats::{self, Sample};
use std::time::Duration;

/// If `commands` left a minted credential at `<gw_dir>/.minted-auth`, its trimmed contents are what
/// every probe should authenticate with instead of the manifest's declared (placeholder) `auth`.
/// `None` for the absent, unreadable, or whitespace-only cases - every one of those means "nothing
/// was minted", so the declared `auth` stands.
///
/// A file that exists but cannot be read is an error, not "no credential": falling back to the
/// manifest's static `auth` would measure a gateway that minted its own with a token it rejects.
fn resolve_minted_auth(gw_dir: &std::path::Path) -> Result<Option<String>, String> {
    let path = gw_dir.join(".minted-auth");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "{} exists but could not be read ({e}), so the credential the gateway minted is unknown",
                path.display()
            ))
        }
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(trimmed.to_string()))
}

/// WHY A GATEWAY THAT MINTS ITS OWN CREDENTIAL CANNOT BE MEASURED THROUGH A RESTART.
///
/// `resolve_minted_auth` runs ONCE, right after the initial launch, and the credential it finds is
/// copied into the config every later request authenticates with. The memory phase then stops and
/// relaunches the gateway (`run::restart_to_rest`), replaying the same `commands`: a gateway that
/// mints a fresh credential per boot mints a new one there, and every request after that point
/// carries a token the gateway no longer accepts. The symptom is not an error, it is a grid of
/// failures attributed to the gateway.
///
/// The engine cannot re-resolve it from here (the restart happens deep inside the grid, against a
/// credential the run config captured by value), so the honest move is to refuse the combination
/// rather than publish a run whose second half authenticated with a dead token. Returns the refusal
/// to print, or `None` when there is nothing to refuse.
fn stale_minted_auth_refusal(minted: Option<&str>, harness_restarts_it: bool) -> Option<String> {
    if minted.is_none() || !harness_restarts_it {
        return None;
    }
    Some(
        "this gateway minted its own credential at boot, and the harness owns its lifetime: the \
         memory phase restarts it mid-run and replays `commands`, which would mint a DIFFERENT \
         credential while every later request kept using this one. Refusing to measure rather than \
         publish a run whose second half authenticated with a stale token. Fix by re-resolving \
         .minted-auth after each restart (run.rs `restart_to_rest`), or by giving the gateway a \
         credential it accepts across boots."
            .to_string(),
    )
}

/// The loud end-of-run stop failure, or `None` if the gateway really is gone.
///
/// The final `stop_and_wait` used to be discarded with `let _`. A gateway that outlives the stop
/// budget keeps the port and the cores the NEXT gateway needs, so the failure surfaces one gateway
/// later as that gateway "never becoming ready" - the run that caused it having already reported
/// success.
fn end_of_run_stop_failure(
    identity: &str,
    stop: &Result<(), otb_engine::supervise::SuperviseError>,
) -> Option<String> {
    let err = stop.as_ref().err()?;
    Some(format!(
        "{identity} survived the stop budget ({err}); it still holds its port and cores, and the \
         NEXT gateway launched on this box will fail to boot because of it. Kill it before running \
         anything else here."
    ))
}

/// How `otb run` is called. One string, because the two places that print it had drifted apart.
const RUN_USAGE: &str = "usage: otb run <gateway dir> <mock ip:port> [results_dir] [sweep_s]\n\
     \x20 the gateway's own address comes from its definition; OTB_GATEWAY_ADDR overrides it";

/// Extract an optional `--flag <val>` or `--flag=<val>` from `args`, returning the value (if
/// present) and the remaining positional arguments unchanged. Refuses a bare `--flag` with no value.
fn extract_flag(args: &[String], flag: &str) -> Result<(Option<String>, Vec<String>), String> {
    let prefix = format!("{flag}=");
    let mut found: Option<String> = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            let Some(val) = args.get(i + 1) else {
                return Err(format!("{flag} requires a value"));
            };
            found = Some(val.clone());
            i += 2;
        } else if let Some(val) = args[i].strip_prefix(&prefix) {
            if val.is_empty() {
                return Err(format!("{flag} requires a non-empty value"));
            }
            found = Some(val.to_string());
            i += 1;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    Ok((found, rest))
}

fn usage_text() -> String {
    format!(
        "otb {}\n\n\
         \x20 run <gateway dir> <mock ip:port> [results_dir] [sweep_s] [--suite <id>]\n\
         \x20                                         launch a gateway, measure it, write the snapshot, stop it\n\
         \x20 validate [gateway dir ...] [--suite <id>]\n\
         \x20                                         report everything wrong with a gateway's setup (default: gateways/*)\n\
         \x20 cleanup <run_scope>                     remove every container the run with that OTB_RUN_ID left behind\n\
         \x20 smoke <gateway ip:port> <mock ip:port> [model] [--suite <id>]\n\
         \x20                                         measure a small grid on a gateway that is already running\n\
         \x20 loadgen <ip:port> <path> <concurrency> <duration_s> [body] [--driver <name>]\n\
         \x20                                         drive one load window and print its stats line\n\
         \x20 engine-commit                           the instrument commit this binary was built from (-dirty/-unverified when not clean)\n\
         \x20 build-commit                            the git HEAD of the tree this binary was built from\n\
         \x20 version\n\n\
         These read samples on stdin as \"<t_s> <mib>\" per line, matching the shell's series files:\n\n\
         \x20 plateau-check <trend_pct> <range_pct>   prints 1 for steady, 0 otherwise (mirrors plateau_check)\n\
         \x20 growth-rate                             prints MiB/min to 3dp, or nothing (mirrors plateau_growth_rate)\n\
         \x20 window <window_s>                       prints the trailing window (mirrors plateau_window)\n",
        env!("CARGO_PKG_VERSION")
    )
}

fn usage() -> ExitCode {
    eprintln!("{}", usage_text());
    ExitCode::from(2)
}

/// A usage error with its reason, on stderr, exit 2.
fn usage_error(why: &str) -> ExitCode {
    eprintln!("{why}");
    ExitCode::from(2)
}

/// The stdin series. Malformed LINES are skipped (the shell's own contract); a stdin that could not
/// be read at all is an error, never an empty series that prints a verdict about nothing with exit
/// status 0.
fn read_samples() -> Result<Vec<Sample>, String> {
    let mut buf = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
        return Err(format!("could not read the series from stdin: {e}"));
    }
    Ok(buf
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let t = it.next()?.parse::<f64>().ok()?;
            let v = it.next()?.parse::<f64>().ok()?;
            Some(Sample { t_s: t, mib: v })
        })
        .collect())
}

/// Real ISO-8601, colons and all - `measured_at`'s own contract (snapshot.rs's `write_snapshot`
/// derives the filesystem-safe historical filename by replacing ':' with '-' on exactly this
/// shape; its test fixtures were always written this way). A colon-less stamp here is not a
/// cosmetic difference: `Date.parse` in the site generator returns NaN on it, so every
/// `measured_at` this produced silently failed to parse and rendered as null on the board.
fn utc_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    stamp_at(secs)
}

/// `secs` since the Unix epoch as a UTC date and time.
fn stamp_at(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (h, m, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days, so the stamp is a real date rather than an epoch count.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if mth <= 2 { y + 1 } else { y };
    format!("{year:04}-{mth:02}-{d:02}T{h:02}:{m:02}:{sec:02}Z")
}

/// The id every container this invocation creates is scoped to. `OTB_RUN_ID` when the orchestrator
/// set one (run-on-ec2.sh already has a `RUN_ID` it tags its boxes with), otherwise this process's
/// pid, which is all two runs sharing a box need in order to stop naming each other's containers.
fn run_scope() -> String {
    std::env::var("OTB_RUN_ID")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| std::process::id().to_string())
}

/// A positional argument: absent or empty takes `default`, present must parse.
///
/// A malformed argument used to fall back to the default in silence, so `otb loadgen ... abc` ran a
/// c=1 window and printed a normal stats line, and `otb run ... results abc` swept with 6-second
/// windows - each published as the run that was asked for. Empty is treated as absent because the
/// orchestrator exports unset settings as empty strings.
fn arg_or<T: std::str::FromStr>(args: &[String], i: usize, default: T) -> Result<T, String> {
    parse_or(args.get(i).map(String::as_str), default).map_err(|raw| {
        format!(
            "argument {i} ({raw:?}) is not a valid {}",
            std::any::type_name::<T>()
        )
    })
}

/// The shared rule behind `arg_or` and the `OTB_*` environment settings: `None` or blank is the
/// default, anything else must parse. `Err` carries the raw text that did not.
fn parse_or<T: std::str::FromStr>(raw: Option<&str>, default: T) -> Result<T, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(default),
        Some(v) => v.parse().map_err(|_| v.to_string()),
    }
}

/// An optional setting. Blank is unset: the orchestrator exports unset settings as empty strings.
fn non_blank(raw: Option<String>) -> Option<String> {
    raw.filter(|v| !v.trim().is_empty())
}

/// The window length a run sweeps with. A fraction is refused rather than cut off, or 1.9 would
/// publish 1-second windows as the run that was asked for.
fn whole_seconds(s: f64) -> Result<u64, String> {
    if s.is_finite() && s >= 1.0 && s.fract() == 0.0 {
        Ok(s as u64)
    } else {
        Err(format!(
            "sweep_s {s} is not a usable window length (whole seconds, at least 1)"
        ))
    }
}

/// The gateway's own directory, from an argument naming it or its definition.json, made absolute:
/// `{GW_DIR}` is documented as absolute, and a relative one stops resolving in a process that changes
/// directory. One that cannot be resolved is used as given, and said so.
fn gateway_dir(arg: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(arg);
    let dir = if p.is_dir() {
        p
    } else {
        p.parent().unwrap_or(p)
    };
    // A bare file name has the parent "", which means here but does not canonicalize.
    let dir = if dir.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        dir
    };
    std::fs::canonicalize(dir).unwrap_or_else(|e| {
        eprintln!(
            "cannot resolve {} to an absolute path ({e}); using it as given",
            dir.display()
        );
        dir.to_path_buf()
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // The load generator, as a subcommand of the same binary. One artifact to cross-compile and
        // ship, one version stamp, and the stats line is a shared struct rather than a text format
        // parsed by hand on both sides of a process boundary.
        Some("loadgen") => {
            let (driver_raw, args) = match extract_flag(&args, "--driver") {
                Ok(v) => v,
                Err(why) => return usage_error(&format!("otb loadgen: {why}")),
            };
            let (proto_ver, args) = match extract_flag(&args, "--protocol-version") {
                Ok(v) => v,
                Err(why) => return usage_error(&format!("otb loadgen: {why}")),
            };
            let driver: otb_engine::protocols::LoadDriver =
                match driver_raw.as_deref().unwrap_or("http-stateless").parse() {
                    Ok(d) => d,
                    Err(why) => return usage_error(&format!("otb loadgen: {why}")),
                };
            let addr = match args.get(1).and_then(|a| a.parse().ok()) {
                Some(a) => a,
                None => {
                    eprintln!(
                        "usage: otb loadgen [--driver <name>] <ip:port> <path> <concurrency> <duration_s> [body]"
                    );
                    return ExitCode::from(2);
                }
            };
            let path = args.get(2).cloned().unwrap_or_else(|| "/".into());
            let (conc, dur): (u32, u64) = match (arg_or(&args, 3, 1), arg_or(&args, 4, 5)) {
                (Ok(c), Ok(d)) => (c, d),
                (Err(e), _) | (_, Err(e)) => {
                    return usage_error(&format!(
                        "otb loadgen: {e}\nusage: otb loadgen [--driver <name>] <ip:port> <path> <concurrency> <duration_s> [body]"
                    ))
                }
            };
            let body = args.get(5).cloned().unwrap_or_else(|| "{}".into());
            let headers = match otb_engine::loadgen::decode_headers(
                std::env::var(otb_engine::loadgen::HEADERS_ENV)
                    .ok()
                    .as_deref(),
            ) {
                Ok(h) => h,
                Err(why) => {
                    eprintln!("loadgen: {why}");
                    return ExitCode::FAILURE;
                }
            };
            if headers.is_empty() {
                eprintln!(
                    "loadgen: {} is unset or empty, so this window sends no credential; every request \
                     will fail against a gateway that requires one",
                    otb_engine::loadgen::HEADERS_ENV
                );
            }
            let cfg = GenConfig {
                addr,
                path,
                body,
                headers,
                concurrency: conc,
                duration: Duration::from_secs(dur),
                ttft_ms: 0,
            };
            let (stats, failures) =
                gen::run_driver_with_evidence(&cfg, driver, proto_ver.as_deref());
            println!(
                "{}{}",
                stats.stats_line(),
                gen::failure_samples_field(&failures)
            );
            ExitCode::SUCCESS
        }
        // End to end: probe the grid on a live gateway and sweep what it serves.
        Some("smoke") => {
            use otb_engine::ingress::Dialect;
            use otb_engine::run::{run_grid, RunConfig};
            let (suite_flag, args) = match extract_flag(&args, "--suite") {
                Ok(v) => v,
                Err(why) => return usage_error(&format!("otb smoke: {why}")),
            };
            let suite_id = suite_flag.unwrap_or_else(|| "llm".to_string());
            let driver = match otb_engine::protocols::driver_for_suite(&suite_id) {
                Ok(d) => d,
                Err(why) => return usage_error(&format!("otb smoke: {why}")),
            };
            let gw = args.get(1).and_then(|a| a.parse().ok());
            let mk = args.get(2).and_then(|a| a.parse().ok());
            let (Some(gateway_addr), Some(mock_addr)) = (gw, mk) else {
                eprintln!(
                    "usage: otb smoke [--suite <id>] <gateway ip:port> <mock ip:port> [model]"
                );
                return ExitCode::from(2);
            };
            if suite_id != "llm" {
                let verify_ttl_ms = std::env::var("OTB_MCP_VERIFY_TTL_MS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                let ctx = otb_engine::protocols::ProbeCtx {
                    gateway_addr,
                    mock_addr,
                    auth: "dummy",
                    path: "",
                    headers: &[],
                    timeout: Duration::from_secs(10),
                    verify_ttl_ms,
                };
                for ing in driver.ingress_ids() {
                    for eg in driver.egress_ids() {
                        let cell = otb_engine::cell::CellId::new(*ing, *eg);
                        let res = driver.probe_cell(&ctx, &cell);
                        println!(
                            "{:<32} {:<12} rugpull_blocked={:?}",
                            cell,
                            format!("{:?}", res.outcome.served)
                                .chars()
                                .take(11)
                                .collect::<String>(),
                            res.mcp_rugpull_blocked
                        );
                    }
                }
                return ExitCode::SUCCESS;
            }
            let cfg = RunConfig {
                gateway_addr,
                mock_addr,
                // `smoke` takes no manifest, so there is nothing to vary the egress column by.
                egress_models: Default::default(),
                model: args.get(3).cloned().unwrap_or_else(|| "gpt-4o-mini".into()),
                auth: "dummy".into(),
                dialects: vec![Dialect::Openai, Dialect::Anthropic, Dialect::Gemini],
                sweep_duration_s: 2,
                probe_timeout: Duration::from_secs(10),
                load_cores: non_blank(std::env::var("LOADCORES").ok()),
                // `smoke` drives an ALREADY-RUNNING gateway that this process did not pin, so there
                // is no core list it can honestly claim. Empty means the cost window reports
                // utilisation as absent rather than measuring some other process's cores and
                // labelling the result this gateway's.
                gw_cores: String::new(),
                // `smoke` drives an already-running gateway and takes no manifest, so it has no
                // declared identity to measure memory against. An empty match resolves to nothing -
                // enforced in `supervise::select_matches`, because the `pgrep -f ""` this used to be
                // matched EVERY process on the box and could publish init's tree as the gateway's
                // RSS - and the memory group reports an absence naming it, which is the honest answer.
                static_headers: Vec::new(),
                egress_headers: Default::default(),
                runtime: otb_engine::manifest::Runtime::Native {
                    proc_match: String::new(),
                },
                companion_runtimes: Vec::new(),
                // `smoke` runs against a target someone else started, so the harness does not own
                // its lifetime and must never restart it.
                // `smoke` drives a target at whatever path the dialect defines; it takes no manifest.
                declared_path: String::new(),
                cell_paths: Default::default(),
                // `smoke` takes no manifest, so there is no declared capability grid to consult:
                // every cell is probed, exactly as before this field existed.
                matrix: Vec::new(),
                matrix_note: String::new(),
                inbound_note: String::new(),
                untestable_cells: Vec::new(),
                untestable_note: String::new(),
                relaunch: None,
                relaunch_companions: Vec::new(),
                relaunch_commands: Vec::new(),
                relaunch_launcher: Default::default(),
            };
            println!("mock healthy: {}", otb_engine::run::mock_healthy(&cfg));
            for r in run_grid(&cfg, 4, 64) {
                // Print every metric the engine took, not a hand-picked one: the smoke's job is to
                // show what the engine actually produced, and a curated line would hide a group that
                // silently returned nothing.
                let perf = match &r.metrics {
                    Some(m) => m
                        .iter()
                        .map(|(name, value)| match value.copied() {
                            Some(v) => format!("{name}={v:.0}"),
                            None => format!("{name}=n/a({:?})", value.reason()),
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                    None => "not measured".into(),
                };
                println!(
                    "{:<28} {:<12} {}",
                    r.outcome.id.to_string(),
                    format!("{:?}", r.outcome.served)
                        .chars()
                        .take(11)
                        .collect::<String>(),
                    perf
                );
            }
            ExitCode::SUCCESS
        }
        // The whole suite for one gateway: probe the grid, sweep what is served, judge each peak
        // against the rig at the same operating point, and write the snapshot.
        Some("run") => {
            use otb_engine::manifest::Manifest;
            use otb_engine::suite::{run_suite, SuiteConfig};
            let (suite_flag, args) = match extract_flag(&args, "--suite") {
                Ok(v) => v,
                Err(why) => return usage_error(&format!("otb run: {why}")),
            };
            let suite_id = suite_flag.unwrap_or_else(|| "llm".to_string());
            if let Err(why) = otb_engine::protocols::driver_for_suite(&suite_id) {
                return usage_error(&format!("otb run: {why}"));
            }
            let Some(manifest_path) = args.get(1) else {
                return usage_error(RUN_USAGE);
            };
            let dir = gateway_dir(manifest_path);
            let mut manifest: Manifest = match Manifest::load_for_suite(&dir, &suite_id) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            };
            manifest.scope_to_run(&run_scope());
            if suite_id == "llm" {
                if let Err(e) = manifest.validate() {
                    eprintln!("manifest {manifest_path} is incomplete: {e}");
                    return ExitCode::FAILURE;
                }
            } else {
                let probs = manifest.problems_for_suite(&dir, &suite_id);
                if !probs.is_empty() {
                    for p in &probs {
                        eprintln!("manifest {manifest_path} ({suite_id}): {p}");
                    }
                    return ExitCode::FAILURE;
                }
            }
            // THE CONFIG-NECESSITY GATE, at the only point where refusing still costs nothing.
            //
            // The board's fairness rule is that every gateway config is the bare minimum required to
            // run. A manifest that fails that has not earned a number, and finding out after the run
            // means the box-hours are already spent and the tempting fix is to publish anyway.
            //
            // Defaults are empty for now: there is no per-gateway source of "what this ships with out
            // of the box" in the tree yet, so the restated-default rule cannot fire. The structural
            // rules - an unusable key, a duplicate claim - do fire, and this is where they belong.
            let findings =
                otb_engine::config_lint::lint(&manifest, &otb_engine::config_lint::Defaults::new());
            for f in &findings {
                eprintln!("config lint: {}", f.message);
            }
            if otb_engine::config_lint::blocks(&findings) {
                eprintln!("manifest {manifest_path} does not meet the config-necessity standard; refusing to measure it");
                return ExitCode::FAILURE;
            }
            // The gateway's port is DECLARED in its definition, so the caller does not repeat it.
            // A caller-supplied port is a second spelling of one fact, and the run would drive
            // whatever answered on it - which is how a measurement ends up attributed to the wrong
            // gateway. An explicit address is still accepted for driving something already running.
            let Some(mk) = args
                .get(2)
                .and_then(|a| a.parse::<std::net::SocketAddr>().ok())
            else {
                return usage_error(RUN_USAGE);
            };
            let gw: std::net::SocketAddr = match std::env::var("OTB_GATEWAY_ADDR") {
                Ok(a) => match a.parse() {
                    Ok(a) => a,
                    Err(e) => {
                        eprintln!("OTB_GATEWAY_ADDR={a:?} is not an address: {e}");
                        return ExitCode::FAILURE;
                    }
                },
                Err(_) => match format!("127.0.0.1:{}", manifest.port).parse() {
                    Ok(a) => a,
                    Err(e) => {
                        eprintln!(
                            "{} declares port {} which is not usable: {e}",
                            manifest.name, manifest.port
                        );
                        return ExitCode::FAILURE;
                    }
                },
            };
            let results_dir = args.get(3).cloned().unwrap_or_else(|| {
                if suite_id == "llm" {
                    "results/snapshots".into()
                } else {
                    format!("results/snapshots/{suite_id}")
                }
            });
            if let Err(e) = std::fs::create_dir_all(&results_dir) {
                eprintln!("cannot create {results_dir}: {e}");
                return ExitCode::FAILURE;
            }
            // The grid and the search range are overridable, not only for convenience: the full
            // default run is 48 cells (8 ingress x 6 egress) x a peak search x a pinned child per rung,
            // and an end-to-end run that cannot be shrunk cannot be tested. Passing nothing here gets the same
            // defaults a field run uses.
            let raw_dialects = std::env::var("OTB_DIALECTS").ok();
            let dialects = match otb_engine::ingress::dialects_from(raw_dialects.as_deref()) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::from(2);
                }
            };
            // A cell scope is refused here, before the gateway launches, rather than discovered by
            // the grid walk after the box-hours are spent.
            match otb_engine::ingress::cells_from(
                std::env::var("OTB_CELLS").ok().as_deref(),
                &dialects,
            ) {
                Ok(None) => {}
                Ok(Some(cells)) => eprintln!(
                    "[scope] OTB_CELLS: walking {} cell(s) only: {}",
                    cells.len(),
                    cells.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::from(2);
                }
            }
            // A SEARCH RANGE OR WINDOW THAT DOES NOT PARSE IS REFUSED, never replaced by the
            // default in silence: a run that swept a range nobody asked for is published as the
            // run that was asked for. Blank still means the default (the orchestrator exports
            // unset settings as empty strings).
            let env_u32 = |k: &str, d: u32| -> Result<u32, String> {
                parse_or(std::env::var(k).ok().as_deref(), d)
                    .map_err(|raw| format!("{k}={raw:?} is not a whole number"))
            };
            let (min_conc, max_conc) = match (
                env_u32("OTB_MIN_CONC", 1),
                env_u32("OTB_MAX_CONC", otb_engine::run::host_connection_ceiling()),
            ) {
                (Ok(lo), Ok(hi)) => (lo, hi),
                (Err(e), _) | (_, Err(e)) => return usage_error(&e),
            };
            let sweep_duration_s = match arg_or::<f64>(&args, 4, 6.0).and_then(whole_seconds) {
                Ok(s) => s,
                Err(e) => return usage_error(&e),
            };
            let gw_dir = dir.clone();
            let gw_cores = std::env::var("OTB_GW_CORES").unwrap_or_else(|_| "0-3".into());

            // RENDER THE CONFIG BEFORE LAUNCHING. Most of the containers mount a file the harness
            // writes and every source build points at one; launching before it exists produces a
            // gateway that starts and dies, which reads as the gateway being broken.
            match manifest.render_configs(&gw_cores, mk.port(), &gw_dir) {
                Ok(written) => {
                    for (path, _) in &written {
                        println!("rendered {}", path.display());
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            }

            let mut cfg = SuiteConfig {
                manifest,
                gw_dir: gw_dir.clone(),
                gw_cores: gw_cores.clone(),
                mock_addr: mk,
                results_dir: results_dir.into(),
                dialects,
                sweep_duration_s,
                load_cores: non_blank(std::env::var("LOADCORES").ok()),
                // THE CEILING IS READ FROM THE HOST, not chosen as a constant, and a run that sets
                // neither OTB_MIN_CONC nor OTB_MAX_CONC gets all of it: a narrow default silently
                // clips a fast gateway's peak.
                //
                // The real bound is physical: a TCP connection needs a unique (src ip, src port,
                // dst ip, dst port), and every window here drives ONE destination, so simultaneous
                // connections cannot exceed this host's ephemeral source ports. On a default Linux
                // that is about 28,000, and asking past it raises EADDRNOTAVAIL: the rig running
                // out, not the gateway refusing.
                //
                // So the engine reads `/proc/sys/net/ipv4/ip_local_port_range` and caps itself at
                // what the host can actually do. The orchestrator widens that range before a run
                // (run-on-ec2.sh), and because the ceiling is derived rather than declared, widening
                // it is the only thing anyone has to change - there is no second number to move.
                min_conc,
                max_conc,
                measured_at: utc_stamp(),
                arch: std::env::var("BENCH_ARCH").unwrap_or_else(|_| "unknown".into()),
                // Same path as arch: the orchestrator knows the box shape, the box does not.
                hardware: std::env::var("BENCH_HARDWARE")
                    .ok()
                    .filter(|v| !v.trim().is_empty()),
                // WHICH COMMIT PRODUCED THIS RUN. run-on-ec2.sh resolves it before the box exists
                // and exports it, because the box cannot work it out for itself: its clone is a
                // detached checkout and this binary arrived as a release download, so neither the
                // tree nor the executable knows the revision it came from.
                //
                // An unset or empty variable is None, not the empty string: a snapshot must be able
                // to say "this run cannot be traced" rather than claim a commit named "".
                // WHICH MOCK TOOK THE READINGS. rig.sh on the box fetched and hashed it; these are
                // passed through rather than re-derived, because the engine never sees the fetch.
                // Absent env means an absent block, never a fabricated one.
                rig_mock: std::env::var("OTB_RIG_MOCK_SHA256")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(|sha| otb_engine::record::BinaryProvenance {
                        origin: std::env::var("OTB_RIG_MOCK_ORIGIN")
                            .ok()
                            .filter(|v| !v.is_empty()),
                        sha256: Some(sha),
                        asset_updated_at: std::env::var("OTB_RIG_MOCK_UPDATED_AT")
                            .ok()
                            .filter(|v| !v.is_empty()),
                    }),
                rig_release_url: std::env::var("OTB_RIG_URL").ok().filter(|v| !v.is_empty()),
                engine_stamp: std::env::var("BENCH_ENGINE_COMMIT")
                    .ok()
                    .filter(|c| !c.is_empty())
                    .map(|commit| otb_engine::record::EngineStamp {
                        commit,
                        // Anything that is not exactly "0" is treated as dirty. A run from a
                        // modified tree is not identified by its commit, and the safe default for
                        // an unreadable flag is to mark it unreproducible rather than to claim it.
                        dirty: std::env::var("BENCH_ENGINE_DIRTY").as_deref() != Ok("0"),
                    }),
            };
            // LAUNCH IT, if the manifest says how.
            //
            // A manifest that declares no launch describes a gateway someone else is running, which
            // is what every run did until now and is what the smoke against an already-up target
            // still does. Declaring a launch means the harness owns the gateway's lifetime: it starts
            // it, measures it, and stops it, so a run cannot silently measure a container left over
            // from a previous one.
            // The box resolver while the gateway runs (engine v1.2, `egress.rs`). Held to the end of
            // the run; dropping it on any return path below puts the box's own resolver back.
            let mut isolation: Option<otb_engine::egress::Isolation> = None;
            // Started companion containers, held in an RAII guard so every early return or error
            // stops them in reverse order. Stopped explicitly AFTER the gateway at end of run.
            let mut companions_guard = otb_engine::launch::CompanionGuard::default();
            // CORE-DISJOINTNESS GUARD: the gateway and its companions MUST run strictly inside
            // `gw_cores` and never overlap `LOADCORES`.
            if let Some(load_cores) = &cfg.load_cores {
                let gw_set = otb_engine::procsample::parse_cores(&gw_cores);
                let load_set = otb_engine::procsample::parse_cores(load_cores);
                let overlap: Vec<u32> = gw_set
                    .iter()
                    .copied()
                    .filter(|c| load_set.contains(c))
                    .collect();
                if !overlap.is_empty() {
                    eprintln!(
                        "refusing to launch {}: OTB_GW_CORES ({gw_cores:?}) overlaps LOADCORES \
                         ({load_cores:?}) on cores {overlap:?}",
                        cfg.manifest.name
                    );
                    return ExitCode::FAILURE;
                }
            }
            let companion_specs =
                match cfg
                    .manifest
                    .companion_specs(&gw_cores, cfg.mock_addr.port(), &gw_dir)
                {
                    Ok(specs) => specs,
                    Err(e) => {
                        eprintln!("manifest {manifest_path} companions cannot be launched: {e}");
                        return ExitCode::FAILURE;
                    }
                };
            let launched = match cfg.manifest.launch_spec(
                &gw_cores,
                cfg.mock_addr.port(),
                &gw_dir,
                Duration::from_secs(60),
                Duration::from_secs(2),
            ) {
                None => None,
                Some(Err(e)) => {
                    eprintln!("manifest {manifest_path} cannot be launched: {e}");
                    return ExitCode::FAILURE;
                }
                Some(Ok(mut spec)) => {
                    let mut launcher = otb_engine::launch::RealLauncher::default();
                    // SETUP ON THE REAL INTERNET, THEN THE CATCH-ALL DNS. Every companion image,
                    // the gateway image, and any source build happen first and once; only then
                    // does every name resolve to the mock and the run CA become trusted, before
                    // companions and the gateway start.
                    if let Err(e) = otb_engine::egress::setup_with_internet_and_companions(
                        &mut launcher,
                        &mut spec,
                        &companion_specs,
                    ) {
                        eprintln!("{} never became ready: {e}", spec.runtime.identity());
                        return ExitCode::FAILURE;
                    }
                    // The build has run, so which declared binary it produced is known only now.
                    cfg.manifest.refresh_binary(&mut spec, &gw_dir);
                    match otb_engine::egress::isolate(cfg.mock_addr, &gw_dir) {
                        Ok(iso) => isolation = iso,
                        Err(e) => {
                            eprintln!(
                                "egress: refusing to launch {}: {e}",
                                spec.runtime.identity()
                            );
                            return ExitCode::FAILURE;
                        }
                    }
                    // START COMPANIONS BEFORE THE GATEWAY, pinned strictly to `gw_cores`, waiting
                    // on every companion's healthcheck before the gateway boots.
                    if !companion_specs.is_empty() {
                        match otb_engine::launch::CompanionGuard::start(&companion_specs) {
                            Ok(guard) => {
                                for c in guard.specs() {
                                    println!(
                                        "companion {} ({}) healthy on cores {}",
                                        c.name,
                                        c.runtime.identity(),
                                        c.cores
                                    );
                                }
                                companions_guard = guard;
                            }
                            Err(e) => {
                                eprintln!(
                                    "{}: companion startup failed: {e}",
                                    spec.runtime.identity()
                                );
                                return ExitCode::FAILURE;
                            }
                        }
                    }
                    match otb_engine::launch::launch_default(&mut launcher, &spec) {
                        Ok(l) => {
                            println!(
                                "launched {} in {} attempt(s)",
                                spec.runtime.identity(),
                                l.attempts
                            );
                            // COMMANDS, in order, now that it is up and before anything is measured.
                            //
                            // A gateway with no config file is configured through its own admin API
                            // after it boots, so this is the only point at which that can happen: it
                            // needs the process answering, and it must be finished before a probe
                            // decides what the gateway does or does not serve.
                            //
                            // A failure here stops the run. A half-configured gateway is worse than
                            // one that never started: it answers probes, and publishes a verdict for
                            // an upstream that was never wired up.
                            // IN THE GATEWAY'S OWN DIRECTORY, not wherever otb was invoked from: a
                            // line transcribed from a gateway's docs writes and reads relative paths
                            // (`> .minted-auth` is the one that already matters), and only this
                            // directory is where anything looks for them. Declared once here so the
                            // memory phase's replay of the same commands lands in the same place.
                            otb_engine::launch::set_commands_dir(gw_dir.clone());
                            let mut cmd_env = vec![
                                ("OTB_GW_CONTAINER".to_string(), spec.runtime.identity()),
                                ("OTB_GW_PORT".to_string(), spec.port.to_string()),
                                (
                                    "OTB_MOCK_PORT".to_string(),
                                    cfg.mock_addr.port().to_string(),
                                ),
                                ("OTB_GW_AUTH".to_string(), cfg.manifest.auth.clone()),
                            ];
                            for (decl, cspec) in
                                cfg.manifest.companions.iter().zip(companion_specs.iter())
                            {
                                cmd_env.push((decl.container_env_var(), cspec.runtime.identity()));
                            }
                            otb_engine::launch::set_commands_env(cmd_env);
                            for line in &cfg.manifest.commands {
                                match otb_engine::launch::run_line(line, Duration::from_secs(120)) {
                                    Ok(()) => println!("setup: {line}"),
                                    Err(why) => {
                                        eprintln!("setup command failed: {line}: {why}");
                                        let _ = otb_engine::supervise::stop_and_wait(
                                            &spec.runtime,
                                            spec.port,
                                            Duration::from_secs(15),
                                        );
                                        let _ = companions_guard.stop_all();
                                        return ExitCode::FAILURE;
                                    }
                                }
                            }
                            // A GATEWAY WITH NO CONFIG FILE MAY MINT ITS OWN CREDENTIAL RATHER THAN
                            // LET ONE BE DECLARED. One entrant's admin API generates a random token
                            // server-side and discards any client-supplied one, so no `commands`
                            // line can make the manifest's static `auth` valid by asking for it by
                            // name. `run_line` spawns a fresh `/bin/sh -c` per line (launch.rs), so
                            // an `export` in one command is invisible to the next and to this
                            // process - the only thing that survives across those separate
                            // invocations is a file. See `resolve_minted_auth`.
                            let minted = match resolve_minted_auth(&gw_dir) {
                                Ok(minted) => minted,
                                Err(why) => {
                                    eprintln!("{}: {why}", cfg.manifest.name);
                                    let _ = otb_engine::supervise::stop_and_wait(
                                        &spec.runtime,
                                        spec.port,
                                        Duration::from_secs(15),
                                    );
                                    let _ = companions_guard.stop_all();
                                    return ExitCode::FAILURE;
                                }
                            };
                            // The harness owning the lifetime is exactly the condition under which
                            // the memory phase restarts the gateway, so a per-boot credential would
                            // go stale mid-run. Refused here, before a single measurement, rather
                            // than published as the gateway failing every cell after the restart.
                            if let Some(why) = stale_minted_auth_refusal(minted.as_deref(), true) {
                                eprintln!("{}: {why}", cfg.manifest.name);
                                let _ = otb_engine::supervise::stop_and_wait(
                                    &spec.runtime,
                                    spec.port,
                                    Duration::from_secs(15),
                                );
                                let _ = companions_guard.stop_all();
                                return ExitCode::FAILURE;
                            }
                            if let Some(minted) = minted {
                                println!(
                                    "setup: using minted auth from {}",
                                    gw_dir.join(".minted-auth").display()
                                );
                                cfg.manifest.auth = minted;
                            }
                            Some(spec)
                        }
                        Err(e) => {
                            // The gateway never came up. Publishing a grid of absences against a
                            // gateway that was never running would read as the gateway failing, so
                            // this stops rather than measuring nothing and calling it a result.
                            eprintln!("{} never became ready: {e}", spec.runtime.identity());
                            let _ = companions_guard.stop_all();
                            return ExitCode::FAILURE;
                        }
                    }
                }
            };

            let outcome = run_suite(&cfg, gw);

            // Stop what we started, whatever happened: gateway FIRST, then companions in reverse
            // order. A container left running holds ports and cores the NEXT gateway needs.
            let mut stop_failed = false;
            if let Some(spec) = &launched {
                let stop = otb_engine::supervise::stop_and_wait(
                    &spec.runtime,
                    spec.port,
                    Duration::from_secs(15),
                );
                if let Some(why) = end_of_run_stop_failure(&spec.runtime.identity(), &stop) {
                    eprintln!("{why}");
                    stop_failed = true;
                }
            }
            for (name, why) in companions_guard.stop_all() {
                eprintln!(
                    "companion {name:?} survived the stop budget ({why}); it may still hold ports \
                     or cores on this box"
                );
                stop_failed = true;
            }
            // The box's own resolver back, now that the gateway and companions are gone.
            if let Some(mut iso) = isolation.take() {
                match iso.restore() {
                    Ok(()) => eprintln!("egress: /etc/resolv.conf restored"),
                    Err(e) => eprintln!("egress: could not restore /etc/resolv.conf: {e}"),
                }
            }

            match outcome {
                Ok(paths) => {
                    println!("wrote {}", paths.current.display());
                    println!("wrote {}", paths.historical.display());
                    // The snapshot is written and honest; the BOX is not clean. A zero exit here
                    // would tell the orchestrator it may launch the next gateway on this box.
                    if stop_failed {
                        return ExitCode::FAILURE;
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("snapshot not written: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        // Check a gateway's setup without running anything, and say everything that is wrong.
        Some("validate") => {
            use otb_engine::manifest::Manifest;
            let (suite_flag, args) = match extract_flag(&args, "--suite") {
                Ok(v) => v,
                Err(why) => return usage_error(&format!("otb validate: {why}")),
            };
            let suite_id = suite_flag.unwrap_or_else(|| "llm".to_string());
            if let Err(why) = otb_engine::protocols::driver_for_suite(&suite_id) {
                return usage_error(&format!("otb validate: {why}"));
            }
            let targets: Vec<std::path::PathBuf> = if args.len() > 1 {
                args[1..].iter().map(std::path::PathBuf::from).collect()
            } else {
                let entries = match std::fs::read_dir("gateways") {
                    Ok(entries) => entries,
                    Err(e) => {
                        eprintln!("cannot list gateways/: {e}");
                        return ExitCode::FAILURE;
                    }
                };
                let mut all = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(e) if Manifest::has_suite(&e.path(), &suite_id) => all.push(e.path()),
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("cannot list gateways/: {e}");
                            return ExitCode::FAILURE;
                        }
                    }
                }
                all.sort();
                all
            };
            if targets.is_empty() {
                eprintln!(
                    "no gateways found for suite {suite_id}. usage: otb validate [--suite <id>] [gateways/<name> ...]"
                );
                return ExitCode::from(2);
            }

            let mut bad = 0usize;
            for dir in &targets {
                let name = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match Manifest::load_for_suite(dir, &suite_id) {
                    Err(e) => {
                        println!("{name}: FAIL");
                        println!("  {e}");
                        bad += 1;
                    }
                    Ok(m) => {
                        let problems = m.problems_for_suite(dir, &suite_id);
                        if problems.is_empty() {
                            println!("{name}: ok");
                        } else {
                            println!("{name}: {} problem(s)", problems.len());
                            for p in &problems {
                                println!("  {p}");
                            }
                            bad += 1;
                        }
                    }
                }
            }
            println!();
            println!(
                "{} of {} gateways are ready to run",
                targets.len() - bad,
                targets.len()
            );
            if bad == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Some("cleanup") => {
            let Some(scope) = args.get(1) else {
                eprintln!("usage: otb cleanup <run_scope>");
                return ExitCode::from(2);
            };
            match otb_engine::launch::cleanup_run_containers(scope) {
                Ok(removed) => {
                    for name in removed {
                        println!("removed {name}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("cleanup failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        /* THE COMMIT THIS BINARY WAS BUILT FROM, read back out of the binary itself.

        The boxes do not build the engine, they download it, and the commit recorded in every
        artifact came from an environment variable the orchestrator set from its own checkout.
        That stamp said what the operator INTENDED to run. On 2026-08-03 a snapshot was stamped
        0ce7a907 and measured by a binary containing no line of it - the fixes were on a branch,
        the release only rebuilds on a push to main, and the boxes fetched the previous artifact.

        So the run asks the binary, and refuses to measure when the answer disagrees with the
        commit it is about to stamp. Empty output means the build could not establish its own
        commit, which the caller must treat as unverifiable rather than as a match. A local build
        of modified engine/mock sources answers `<sha>-dirty` (`-unverified` when the tree's state
        could not be read), so it can never match the clean commit a run pins. */
        Some("engine-commit") => {
            println!("{}", env!("OTB_ENGINE_COMMIT"));
            ExitCode::SUCCESS
        }
        // THE TREE THE BINARY WAS BUILT FROM, as git saw it - independent of OTB_BUILD_COMMIT, so a
        // release whose declared commit and actual checkout disagree can be told apart.
        Some("build-commit") => {
            println!("{}", env!("OTB_SOURCE_COMMIT"));
            ExitCode::SUCCESS
        }
        // The shell is handed an ALREADY-WINDOWED file, so window over everything here to match.
        Some("plateau-check") => {
            let (samples, trend, range) =
                match (read_samples(), arg_or(&args, 1, 1.0), arg_or(&args, 2, 2.0)) {
                    (Ok(s), Ok(t), Ok(r)) => (s, t, r),
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return usage_error(&e),
                };
            let steady = stats::plateau_check(&samples, f64::INFINITY, trend, range).is_steady();
            println!("{}", u8::from(steady));
            ExitCode::SUCCESS
        }
        // %.3f matches plateau_growth_rate's own printf, so a diff compares numbers rather than
        // float formatting. An unmeasurable rate prints nothing, exactly as the shell's awk exits.
        Some("growth-rate") => {
            let samples = match read_samples() {
                Ok(s) => s,
                Err(e) => return usage_error(&e),
            };
            if let Some(r) = stats::growth_rate(&samples).copied() {
                println!("{r:.3}");
            }
            ExitCode::SUCCESS
        }
        Some("window") => {
            let (samples, window_s) = match (read_samples(), arg_or(&args, 1, 60.0)) {
                (Ok(s), Ok(w)) => (s, w),
                (Err(e), _) | (_, Err(e)) => return usage_error(&e),
            };
            for s in stats::window(&samples, window_s) {
                println!("{} {}", s.t_s, s.mib);
            }
            ExitCode::SUCCESS
        }
        _ => usage(),
    }
}

#[cfg(test)]
mod utc_stamp_tests {
    use super::{stamp_at, utc_stamp};

    // THE CASE THAT WAS BROKEN: a stamp with dashes where the time portion's colons belong parses
    // as NaN in the site generator's Date.parse, so every gateway silently rendered measured_at as
    // null. A real ISO-8601 shape is the whole contract this function exists to uphold.
    #[test]
    fn the_stamp_is_real_iso_8601_with_colons_in_the_time_portion() {
        let s = utc_stamp();
        assert!(
            regex_free_iso_shape(&s),
            "utc_stamp() produced {s:?}, which is not YYYY-MM-DDTHH:MM:SSZ"
        );
    }

    // The date arithmetic is written by hand, so its values are checked, not only its shape: the
    // epoch, both sides of a year boundary, a leap day, and the leap day of a century that has one.
    #[test]
    fn known_instants_get_their_real_calendar_date() {
        for (secs, want) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_704_067_199, "2023-12-31T23:59:59Z"),
            (1_704_067_200, "2024-01-01T00:00:00Z"),
            (1_709_210_096, "2024-02-29T12:34:56Z"),
            (1_709_251_200, "2024-03-01T00:00:00Z"),
        ] {
            assert_eq!(stamp_at(secs), want, "{secs}");
        }
    }

    // No regex crate in this binary's dependencies - a tiny hand check is clearer than pulling one
    // in for a single call site.
    fn regex_free_iso_shape(s: &str) -> bool {
        let bytes = s.as_bytes();
        bytes.len() == 20
            && bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[10] == b'T'
            && bytes[13] == b':'
            && bytes[16] == b':'
            && bytes[19] == b'Z'
            && bytes
                .iter()
                .enumerate()
                .all(|(i, b)| matches!(i, 4 | 7 | 10 | 13 | 16 | 19) || b.is_ascii_digit())
    }
}

#[cfg(test)]
mod end_of_run_tests {
    use super::{end_of_run_stop_failure, stale_minted_auth_refusal};
    use otb_engine::supervise::SuperviseError;
    use std::time::Duration;

    // THE DEFECT: the final stop's result was dropped with `let _`, so a gateway that outlived the
    // 15s budget kept the port and the cores, and the only report of it was the NEXT gateway on the
    // box failing to boot - attributed to that gateway rather than to this one.
    #[test]
    fn a_gateway_that_survives_the_stop_budget_is_reported_loudly() {
        let stop = Err(SuperviseError::StillHeld {
            port: 8080,
            waited: Duration::from_secs(16),
        });
        let said =
            end_of_run_stop_failure("gw-bench-4242", &stop).expect("a survivor is a failure");
        assert!(
            said.contains("gw-bench-4242"),
            "the message must name what is still running: {said}"
        );
        assert!(
            said.contains("8080"),
            "and the port it is still holding: {said}"
        );
        assert!(
            said.contains("NEXT gateway"),
            "and what it will break next: {said}"
        );
    }

    #[test]
    fn a_gateway_that_actually_stopped_reports_nothing() {
        assert_eq!(end_of_run_stop_failure("gw-bench-4242", &Ok(())), None);
    }

    // THE DEFECT: minted auth is resolved once, after the initial launch, and the memory phase then
    // restarts the gateway and replays `commands`. A gateway that mints per boot would hand out a new
    // credential there while every later request kept using the first one, and the whole second half
    // of the grid would read as the gateway refusing its own traffic.
    #[test]
    fn a_minting_gateway_the_harness_restarts_is_refused_before_it_is_measured() {
        let why = stale_minted_auth_refusal(Some("sk-minted-1"), true)
            .expect("this combination cannot be measured honestly");
        assert!(
            why.contains("stale"),
            "the refusal must name the defect: {why}"
        );
    }

    #[test]
    fn a_gateway_that_mints_nothing_is_measured_as_before() {
        assert_eq!(stale_minted_auth_refusal(None, true), None);
    }

    // Someone else's gateway, someone else's lifetime: nothing here restarts it, so the credential it
    // minted at ITS boot stays valid for the whole run.
    #[test]
    fn a_minting_gateway_the_harness_never_restarts_is_fine() {
        assert_eq!(stale_minted_auth_refusal(Some("sk-minted-1"), false), None);
    }
}

#[cfg(test)]
mod minted_auth_tests {
    use super::resolve_minted_auth;

    // A tiny throwaway directory per test, so tests can run concurrently without treading on each
    // other's `.minted-auth`. Not `tempfile`: this crate takes no dev-dependency for one file.
    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "otb-minted-auth-test-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // THE CASE THIS EXISTS FOR: a gateway whose real credential can only be known after it boots
    // gets that credential into the probe, not the manifest's placeholder.
    #[test]
    fn a_minted_file_overrides_the_declared_auth() {
        let dir = scratch_dir("present");
        std::fs::write(dir.join(".minted-auth"), "sk-real-key-123\n").unwrap();
        assert_eq!(
            resolve_minted_auth(&dir),
            Ok(Some("sk-real-key-123".to_string()))
        );
    }

    // TWELVE OF THIRTEEN ENTRANTS: no file, so the declared `auth` stands untouched.
    #[test]
    fn no_file_means_no_override() {
        let dir = scratch_dir("absent");
        assert_eq!(resolve_minted_auth(&dir), Ok(None));
    }

    // A command that ran but wrote nothing useful (a failed mint that still touched the file, an
    // empty redirect) must not silently authenticate with an empty bearer token - that is a
    // different, worse failure mode than "kept the placeholder".
    #[test]
    fn a_whitespace_only_file_means_no_override() {
        let dir = scratch_dir("blank");
        std::fs::write(dir.join(".minted-auth"), "   \n\t\n").unwrap();
        assert_eq!(resolve_minted_auth(&dir), Ok(None));
    }

    #[test]
    fn surrounding_whitespace_is_trimmed() {
        let dir = scratch_dir("padded");
        std::fs::write(dir.join(".minted-auth"), "  sk-abc  \n").unwrap();
        assert_eq!(resolve_minted_auth(&dir), Ok(Some("sk-abc".to_string())));
    }

    // SOMETHING WAS MINTED AND WE COULD NOT READ IT. That is not "nothing was minted": folding it
    // into the absent case skipped the stale-credential refusal and authenticated with the
    // placeholder. A directory where the file should be is unreadable as a file on every platform.
    #[test]
    fn an_unreadable_minted_file_is_an_error_not_an_absence() {
        let dir = scratch_dir("unreadable");
        let _ = std::fs::remove_dir_all(dir.join(".minted-auth"));
        std::fs::create_dir_all(dir.join(".minted-auth")).unwrap();
        let got = resolve_minted_auth(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let err = got.expect_err("an unreadable credential must not read as no credential");
        assert!(
            err.contains(".minted-auth"),
            "the error names the file: {err}"
        );
    }
}

#[cfg(test)]
mod arg_tests {
    use super::{arg_or, gateway_dir, non_blank, parse_or, usage_text, whole_seconds, RUN_USAGE};

    // A MALFORMED ARGUMENT IS REFUSED, NOT REPLACED BY THE DEFAULT. `otb loadgen ... abc` used to
    // run a c=1 window and print an ordinary stats line, published as the concurrency asked for.
    #[test]
    fn a_present_but_malformed_argument_is_an_error() {
        let args: Vec<String> = ["loadgen", "127.0.0.1:1", "/", "abc"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = arg_or::<u32>(&args, 3, 1).expect_err("abc is not a concurrency");
        assert!(
            err.contains("abc"),
            "the refusal quotes what was passed: {err}"
        );
        assert_eq!(
            arg_or::<u64>(&args, 4, 5),
            Ok(5),
            "an absent argument takes the default"
        );
    }

    // EMPTY IS ABSENT. run-on-ec2.sh exports an unset override as an empty string, so treating ""
    // as malformed would refuse every field run that did not narrow its range.
    #[test]
    fn an_empty_or_unset_setting_takes_the_default_and_garbage_does_not() {
        assert_eq!(parse_or::<u32>(None, 7), Ok(7));
        assert_eq!(parse_or::<u32>(Some(""), 7), Ok(7));
        assert_eq!(parse_or::<u32>(Some("  "), 7), Ok(7));
        assert_eq!(parse_or::<u32>(Some("1024"), 7), Ok(1024));
        assert_eq!(parse_or::<u32>(Some("1o24"), 7), Err("1o24".to_string()));
        assert_eq!(parse_or::<u32>(Some("-1"), 7), Err("-1".to_string()));
    }

    // `LOADCORES=` must run unpinned like an unset one: `taskset -c ""` fails every load window.
    #[test]
    fn a_blank_optional_setting_is_unset() {
        assert_eq!(non_blank(None), None);
        assert_eq!(non_blank(Some(String::new())), None);
        assert_eq!(non_blank(Some("  ".to_string())), None);
        assert_eq!(non_blank(Some("4-9".to_string())), Some("4-9".to_string()));
    }

    #[test]
    fn a_window_length_that_is_not_whole_seconds_is_refused_not_cut_off() {
        assert_eq!(whole_seconds(6.0), Ok(6));
        assert_eq!(whole_seconds(1.0), Ok(1));
        for bad in [1.9, 0.5, 0.0, -2.0, f64::NAN, f64::INFINITY] {
            assert!(whole_seconds(bad).is_err(), "{bad}");
        }
    }

    // `{GW_DIR}` IS DOCUMENTED AS ABSOLUTE, and a run is usually given a relative directory. Tests
    // run in the package root, so these paths exist.
    #[test]
    fn the_gateway_directory_is_absolute_however_it_was_named() {
        let here = std::fs::canonicalize(".").expect("the working directory");
        assert_eq!(gateway_dir("src"), here.join("src"));
        assert_eq!(gateway_dir("src/lib.rs"), here.join("src"));
        assert_eq!(gateway_dir("Cargo.toml"), here);
        assert_eq!(
            gateway_dir("no-such-gateway/definition.json"),
            std::path::Path::new("no-such-gateway"),
            "left as given, so the load names the path the operator typed"
        );
    }

    #[test]
    fn the_usage_text_lists_every_subcommand_and_run_as_it_is_parsed() {
        let text = usage_text();
        for cmd in [
            "run",
            "validate",
            "cleanup",
            "smoke",
            "loadgen",
            "engine-commit",
            "build-commit",
            "version",
            "plateau-check",
            "growth-rate",
            "window",
        ] {
            assert!(
                text.lines()
                    .any(|l| l.starts_with("  ") && l.split_whitespace().next() == Some(cmd)),
                "{cmd} is missing from: {text}"
            );
        }
        let run = "run <gateway dir> <mock ip:port> [results_dir] [sweep_s]";
        assert!(text.contains(run), "{text}");
        assert!(RUN_USAGE.contains(run), "{RUN_USAGE}");
    }

    #[test]
    fn extract_flag_handles_separate_and_equals_forms_without_shifting_positionals() {
        let raw = vec![
            "run".into(),
            "--suite".into(),
            "mcp".into(),
            "gateways/busbar".into(),
            "127.0.0.1:8000".into(),
        ];
        let (val, rest) = super::extract_flag(&raw, "--suite").unwrap();
        assert_eq!(val.as_deref(), Some("mcp"));
        assert_eq!(rest, vec!["run", "gateways/busbar", "127.0.0.1:8000"]);

        let eq = vec!["validate".into(), "--suite=mcp".into()];
        let (val2, rest2) = super::extract_flag(&eq, "--suite").unwrap();
        assert_eq!(val2.as_deref(), Some("mcp"));
        assert_eq!(rest2, vec!["validate"]);

        let bare = vec!["run".into(), "--suite".into()];
        assert!(super::extract_flag(&bare, "--suite").is_err());
    }
}
