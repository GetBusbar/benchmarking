// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// A gateway manifest, as DATA.
//
// Identity is declared ONCE, not spelled out separately per reader: a manifest that named its
// container or process pattern once per hook (once for RSS, once for HWM, once for stop) could drift
// so RSS reads one process while HWM reads that process and every descendant, publishing two
// different populations side by side for the same gateway - a gateway that forks workers would have
// its peak inflated relative to its idle by whatever its children weighed. Every reader deriving
// from one declaration removes that class of bug rather than merely guarding against it.

use serde::{Deserialize, Serialize};

/// How the gateway runs, and therefore how its process tree is found. This is the single declaration
/// every memory reader and the stop path derive from.
/* AN UNKNOWN KEY IS A SILENT NO-OP, AND THAT COSTS A RUN.
`Runtime::Docker` has no `image` field - the image lives on `launch` - but serde ignored unknown
keys, so a `runtime.image` written into a manifest parsed cleanly, was read by nothing, and
changed nothing. On 2026-08-02 that produced a box running getbusbar/busbar:1.4.1 for 25 minutes
under the gateway key `busbar-150`, which would have published 1.4.1's numbers in a row labelled
1.5.0 and shown two columns of the same binary as if they were a version comparison. Nothing in
the harness objected, because from serde's point of view nothing was wrong.

A manifest field nobody reads is either a typo or a stale key, and both should fail at load where
the fix is cheap - not at publish, where the evidence is a box that no longer exists. */
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Runtime {
    /// A container. The root pid comes from the container runtime, and the tree walk starts there.
    Docker {
        /// The name as the manifest declares it, stable across runs.
        container: String,
        /// THE RUN THAT OWNS THIS CONTAINER, appended to the declared name to form the real one.
        ///
        /// A container's `--name` used to be the declared name alone, which is the same string on
        /// every run of that gateway on that box. Two overlapping runs then name ONE container: the
        /// second run's `docker run` collides, and its retry loop's `stop()` is `docker rm -f` on
        /// that shared name, which deletes the FIRST run's container in the middle of its
        /// measurement. Scoping the name means a run can only ever remove its own.
        ///
        /// Not in any manifest and never serialized back into one: it is assigned per invocation
        /// (`Runtime::scoped_to_run`), the same way run-on-ec2.sh tags the boxes it launched with
        /// `run=$RUN_ID` so its teardown filters to its own and leaves a peer run's alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_scope: Option<String>,
    },
    /// A process started directly on the box, located by a match against its command line.
    Native { proc_match: String },
}

impl Runtime {
    /// The one identity string, whatever the kind. Readers take this rather than being handed a name
    /// per call site, which is what makes a mismatch between them unrepresentable. For a container
    /// this is the RUN-SCOPED name: the name that was created, that gets measured, and that gets
    /// removed, all three from here.
    pub fn identity(&self) -> String {
        match self {
            Runtime::Docker {
                container,
                run_scope: Some(scope),
            } => format!("{container}-{scope}"),
            Runtime::Docker { container, .. } => container.clone(),
            Runtime::Native { proc_match } => proc_match.clone(),
        }
    }

    /// The identity as the MANIFEST spells it, without a run scope. For validation messages and for
    /// the `otb.gateway` label, where the stable name is the useful one; never for naming, finding or
    /// removing a container, which must all go through `identity`.
    pub fn declared_identity(&self) -> &str {
        match self {
            Runtime::Docker { container, .. } => container,
            Runtime::Native { proc_match } => proc_match,
        }
    }

    /// Which run owns this identity, if it has been scoped to one.
    pub fn run_scope(&self) -> Option<&str> {
        match self {
            Runtime::Docker { run_scope, .. } => run_scope.as_deref(),
            Runtime::Native { .. } => None,
        }
    }

    /// Bind this identity to one run, so concurrent runs on a shared host cannot name (and therefore
    /// cannot remove) each other's containers.
    ///
    /// A NATIVE identity is returned UNCHANGED, and that is not an oversight: `proc_match` matches a
    /// command line the gateway itself produces, and no run id appears in it. The isolation a native
    /// gateway needs comes from the port it binds, which two overlapping runs cannot share anyway.
    pub fn scoped_to_run(&self, run_id: &str) -> Runtime {
        match self {
            Runtime::Docker { container, .. } => Runtime::Docker {
                container: container.clone(),
                run_scope: sanitize_run_scope(run_id),
            },
            Runtime::Native { .. } => self.clone(),
        }
    }

    pub fn is_docker(&self) -> bool {
        matches!(self, Runtime::Docker { .. })
    }
}

/// A run id reduced to what a container name accepts (`[a-zA-Z0-9_.-]`), because the scope is
/// concatenated into `--name` and a rejected name is a launch that never happens. `None` for a scope
/// that survives as nothing, so an unusable id leaves the name unscoped rather than trailing a bare
/// separator.
pub(crate) fn sanitize_run_scope(run_id: &str) -> Option<String> {
    let cleaned: String = run_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .collect();
    let cleaned = cleaned.trim_matches(['.', '-', '_']).to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Command-line fragments too generic to name one process. Matching is a SUBSTRING against every
/// full command line on the box (`supervise::select_matches`), so a `proc_match` like `sh` or `node`
/// selects a crowd, and whichever member of that crowd the stop path signals or the memory reader
/// sums is a coin toss the artifact reports as the gateway's.
const GENERIC_PROC_MATCHES: [&str; 14] = [
    "sh", "bash", "python", "python3", "node", "java", "docker", "server", "proxy", "gateway",
    "main", "app", "run", "start",
];

/// The shortest a `proc_match` may be. Four characters of a command line is not an identity; every
/// entrant in the field declares a path or a full binary name, which is what this asks for.
const MIN_PROC_MATCH_LEN: usize = 8;

/// Why a declared `proc_match` cannot be trusted to name exactly one process, or `None` if it can.
///
/// Checked at manifest level rather than only at match time because a generic pattern's damage is
/// silent: the wrong process is stopped, or a bystander's memory is published as the gateway's, and
/// both read as a plausible number rather than as an error.
pub fn proc_match_problem(proc_match: &str) -> Option<String> {
    let m = proc_match.trim();
    if m.is_empty() {
        return Some("proc_match is empty, so nothing identifies the process".to_string());
    }
    if m.len() < MIN_PROC_MATCH_LEN {
        return Some(format!(
            "proc_match {m:?} is only {} characters; a substring that short matches command lines that have nothing to do with this gateway. Declare the binary path the gateway actually runs as (e.g. \"target/release/<binary>\")",
            m.len()
        ));
    }
    if GENERIC_PROC_MATCHES
        .iter()
        .any(|g| g.eq_ignore_ascii_case(m))
    {
        return Some(format!(
            "proc_match {m:?} is a generic command name: it matches processes that are not this gateway"
        ));
    }
    // The engine's own binary. A pattern that appears in the harness's argv makes the harness a
    // candidate for its own stop signal, and makes `is_alive` read the engine's command line as
    // proof the gateway is still up.
    if m.contains("otb") {
        return Some(format!(
            "proc_match {m:?} contains the engine's own binary name, so it can match the harness's command line rather than the gateway's"
        ));
    }
    None
}

/// Why a config setting exists. The board's fairness rule is that every gateway config is the bare
/// minimum required to run, so each setting must name which necessity it satisfies. As shell this
/// was a free-text block a lint grepped; as an enum the build cannot express a setting with no
/// reason, and "we turned a feature on" has no variant to hide in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigReason {
    /// Needed to boot the gateway at all.
    RequiredToBoot,
    /// Points an upstream at the test mock instead of a real provider.
    UpstreamToMock,
    /// Exposes an ingress path the matrix exercises.
    ExposesIngress,
    /// Binds the port or the cores the rig requires.
    RigBinding,
}

/// One declared config setting, with the necessity that justifies it.
// deny_unknown_fields: same rule as `Manifest`/`Runtime` - a key nobody reads must fail at load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigSetting {
    pub key: String,
    pub reason: ConfigReason,
    /// Free text for a human, never load bearing.
    #[serde(default)]
    pub note: String,
}

// Same rule as `Runtime` above, for the same reason: a key the schema does not define is a defect,
// and one that parses is a defect nobody sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Directory name. The gateway's identity on the board.
    pub name: String,
    pub display: String,
    pub lang: String,
    /// The project's OWN self-description, never our editorial.
    pub class: String,
    pub repo: String,
    pub port: u16,
    pub path: String,
    pub model: String,
    /// THE MODEL NAME THAT SELECTS EACH EGRESS COLUMN, keyed by egress dialect.
    ///
    /// The grid's two axes are driven by two different things. Ingress is the WIRE SHAPE, and the
    /// engine owns that entirely: the path and the body come from `Dialect`. Egress is the UPSTREAM,
    /// and most gateways choose it from the model name in the request, so a cell that does not vary
    /// the model does not vary the egress at all - it sends a byte-identical request to the diagonal
    /// and gets the same upstream, while the artifact labels it a translation. Six columns collapse
    /// into one measurement published six times.
    ///
    /// The engine always asks for the egress's model (`model_for`); this map is only how each
    /// gateway spells it, because the spelling is not ours to choose. Some gateways route on a name
    /// we configure and can be given any label; others infer the provider FROM the name by their own
    /// convention, so the value has to be that convention's spelling or the gateway routes somewhere
    /// else. Absent for an egress means `model` - correct for a gateway with one upstream, and for
    /// the openai column whose canonical name usually IS `model`.
    ///
    /// Values admit the same placeholders as everything else; read them through `egress_models_for`.
    #[serde(default)]
    pub egress_models: std::collections::BTreeMap<String, String>,
    pub auth: String,
    #[serde(default)]
    pub headers: Vec<String>,
    pub runtime: Runtime,
    /// Egress dialects the manifest configures. NOT a capability claim: `matrix` is, and it decides
    /// which cells are probed. This only says which upstreams are wired.
    #[serde(default)]
    pub egress: Vec<String>,
    /// THE DECLARED 6x6 CAPABILITY GRID: which (ingress, egress) pairings this gateway is expected
    /// to serve at all, researched against its own source/docs rather than guessed. Six rows
    /// (ingress) of six characters (egress), axis order `["openai", "openai-responses",
    /// "anthropic", "gemini", "cohere", "bedrock"]` both ways - the same order `Dialect::all()`
    /// walks. `load` appends one more row per inbound-only dialect (`Dialect::INBOUND_ONLY`) from the
    /// gateway's `inbound.json`, so a loaded grid has eight. `'1'` = declared capable, `'0'` =
    /// declared not. Empty (the default) means undeclared: every cell is probed with no cell skipped
    /// on this basis.
    ///
    /// A `'0'` cell is NEVER PROBED AT ALL, published `not_configurable` directly. Probing it anyway
    /// and trusting the returned status would be the exact defect this field exists to prevent: a
    /// gateway's own global auth gate or rate limiter can answer a request for a pairing it never
    /// claims to support with a real HTTP status (401, 429, ...) that has nothing to do with that
    /// specific pairing, because it fires before routing ever gets a chance to say "no such route".
    /// Grading that status as a probed failure would publish the gateway's own front-door behaviour
    /// as a genuine capability defect on a translation it never offered. A `'1'` cell, or any cell
    /// when this field is empty, is probed. A `'1'` cell's rejection is `Failed` even for 404/501;
    /// those statuses cannot erase researched support. Undeclared cells keep the status-only
    /// classification (see `probe::persistent_transient_verdict`).
    #[serde(default)]
    pub matrix: Vec<String>,
    /// The cited, source-referenced reasoning behind `matrix`'s `'0'` cells, shown to a reader
    /// instead of a bare grey square.
    #[serde(default)]
    pub matrix_note: String,
    /// The same reasoning for the inbound-only rows, from the `inbound.json` sidecar (see `load`).
    #[serde(default, skip)]
    pub inbound_note: String,
    /// Cells the RIG cannot pose at all, distinct from a declared incapability: the gateway serves
    /// this pairing in production, but the harness's own mock cannot stand in for the real upstream
    /// (e.g. a channel that signs requests straight to a fixed real hostname with no override).
    /// `"<ingress>/<egress>"` per entry. Also never probed; published `untestable`, not graded either
    /// way.
    #[serde(default)]
    pub untestable: Vec<String>,
    #[serde(default)]
    pub untestable_note: String,
    /// A PER-CELL INGRESS PATH, for the cells that have one. Keyed `"<ingress>>egress"`.
    ///
    /// Some gateways expose a route that skips translation when the client's dialect already matches
    /// the upstream's, and route it differently otherwise. Where that is what an operator would
    /// actually call, measuring the other route measures work the gateway would not have done.
    ///
    /// Absent for a cell means the gateway's declared `path`, which means the dialect's standard
    /// path.
    ///
    /// Whatever is used is RECORDED in the cell it produced, because a number taken on a
    /// provider-pinned route and a number taken on the unified route are different measurements and
    /// the board must not present them as the same one.
    #[serde(default)]
    pub cell_paths: std::collections::BTreeMap<String, String>,
    /// COMMANDS RUN AFTER THE GATEWAY IS UP, one per line, from a file named `commands`.
    ///
    /// Discovered by filename like `env` and `headers.json`, never declared, so every gateway is
    /// described the same way and a reader can see the whole deployment by listing the directory.
    ///
    /// This exists for one shape of gateway: the kind with no config file at all, which stores its
    /// configuration in a database and is configured through its own admin API after it boots. There
    /// is no file to drop for those, so the only honest way to deploy one the way its operators do
    /// is to make the same calls its documentation tells you to make. Almost every gateway has no
    /// `commands` file and needs none.
    ///
    /// Lines are run in order, each through a shell, after the gateway answers as ready and before
    /// anything is measured. A line that fails fails the run: a gateway configured halfway is worse
    /// than one that never started, because it will answer probes and publish numbers for an
    /// upstream that was never wired up.
    #[serde(default, skip)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub config: Vec<ConfigSetting>,
    /// Headers that select the EGRESS, keyed by dialect.
    ///
    /// Some gateways route by config; others route only by a request header, and for those the
    /// header IS the egress column. Without a per-column home every column would be driven
    /// identically, every one would answer 200, and the board would publish four to six identical
    /// columns as though they were different upstream dialects - a wrong number rather than a
    /// missing one, and the kind that looks entirely plausible.
    ///
    /// Values admit the same closed set as everything else, because one gateway's routing header
    /// carries the rig-assigned mock port.
    #[serde(default)]
    pub egress_headers: std::collections::BTreeMap<String, Vec<String>>,
    /// Values this gateway's own templates refer to, beyond the closed set the harness supplies.
    ///
    /// A manifest declares its model name, its upstream URL, its bedrock path ONCE here, and every
    /// template that needs it refers to it by name. That is the point: the shell had these as
    /// variables read by several places each, and one of them - a model spelled in a route URI and
    /// again in a probe path - is documented as having cost thirty-six cells when the two drifted.
    ///
    /// Values may themselves refer to the closed set, so `"url": "http://127.0.0.1:{MOCK_PORT}"`
    /// resolves at render time rather than being frozen at whatever port a previous run used.
    #[serde(default)]
    pub constants: std::collections::BTreeMap<String, String>,
    /// Config files the harness renders and the gateway reads.
    ///
    /// A TEMPLATE FILE in the gateway's own directory, not a string in this manifest and not Rust. A
    /// gateway's name may not appear outside its own directory, and at least one config must contain
    /// it as a top-level key. As a file beside the gateway it is also readable, and diffable against
    /// what the gateway actually booted with.
    #[serde(default)]
    pub config_files: Vec<ConfigFile>,
    /// How to START this gateway. `None` for a manifest that only describes a gateway someone else
    /// is running - which is every manifest today, because nothing in the tree could launch one.
    #[serde(default)]
    pub launch: Option<LaunchDecl>,
    /// Third-party companion containers (e.g. database, cache) started in order BEFORE the gateway
    /// and stopped in reverse order AFTER it. Every companion is pinned strictly to the gateway's
    /// own CPU core set (`--cpuset-cpus <gw_cores>`): the gateway and everything it brings along
    /// share one core budget, and companions can never declare cores of their own.
    #[serde(default)]
    pub companions: Vec<CompanionDecl>,
    /// Optional per-suite configuration overrides (`suites.mcp`, future `suites.a2a`, ...).
    /// Top-level fields remain the implicit `llm` suite for zero breaking changes.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub suites: std::collections::BTreeMap<String, SuiteManifest>,
    /// The run every container this manifest starts belongs to. Set by `scope_to_run`, never declared.
    /// Kept here as well as on `runtime` because a native runtime carries no scope, while its
    /// companions are containers all the same.
    #[serde(default, skip)]
    pub run_scope: Option<String>,
}

/// Suite-scoped overrides for non-LLM benchmark suites (e.g. `mcp`, future `a2a`).
/// Loaded either inline from `definition.json` (`suites.<id>`) or from a sidecar
/// `gateways/<gw>/suites/<id>.json` so older frozen LLM binaries stay 100% unaffected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuiteManifest {
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub auth: Option<String>,
    #[serde(default)]
    pub headers: Vec<String>,
    #[serde(default)]
    pub config_files: Vec<ConfigFile>,
    #[serde(default)]
    pub mounts: Vec<MountDecl>,
    #[serde(default)]
    pub ingress: Vec<String>,
    #[serde(default)]
    pub egress: Vec<String>,
    #[serde(default)]
    pub matrix: Vec<String>,
    #[serde(default)]
    pub matrix_note: String,
    #[serde(default)]
    pub tls_mode: Option<String>,
    #[serde(default)]
    pub constants: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub config: Vec<ConfigSetting>,
    #[serde(default)]
    pub verify_ttl_ms: Option<u64>,
    #[serde(default)]
    pub note: String,
}

/// How the harness waits for a companion container to become healthy before starting the next
/// companion or the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompanionHealthcheck {
    /// Run a command inside the companion container via `docker exec <container> <cmd...>`.
    Exec {
        cmd: Vec<String>,
        #[serde(default = "default_health_interval_s")]
        interval_s: u64,
        #[serde(default = "default_health_timeout_s")]
        timeout_s: u64,
        #[serde(default = "default_health_retries")]
        retries: u32,
    },
    /// Poll TCP connect on `127.0.0.1:<port>` until held.
    Tcp {
        port: u16,
        #[serde(default = "default_health_interval_s")]
        interval_s: u64,
        #[serde(default = "default_health_retries")]
        retries: u32,
    },
    /// Poll Docker's built-in container health status (`{{.State.Health.Status}}`).
    DockerHealth {
        #[serde(default = "default_health_interval_s")]
        interval_s: u64,
        #[serde(default = "default_health_retries")]
        retries: u32,
    },
}

fn default_health_interval_s() -> u64 {
    1
}

fn default_health_timeout_s() -> u64 {
    5
}

fn default_health_retries() -> u32 {
    60
}

/// One companion container required by a gateway. Deliberately carries NO `cores` field: the
/// harness always pins companions to the gateway's own `gw_cores`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionDecl {
    /// Short stable identifier within this gateway (`[a-z0-9-]`, unique in `companions`).
    pub name: String,
    /// Base Docker container name (run-scoped identically to the gateway container).
    pub container: String,
    /// Digest-pinned OCI image reference (`name:tag@sha256:<64 hex digits>`); `validate` refuses a bare
    /// tag, which could name a different companion on every run.
    pub image: String,
    /// Optional TCP port this companion listens on (checked free before spawn, released on stop).
    /// Required, and the same port, when the healthcheck is `tcp`.
    #[serde(default)]
    pub port: Option<u16>,
    /// Environment variables handed to the companion container, in declaration order.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Arguments appended after the image.
    #[serde(default)]
    pub args: Vec<String>,
    /// Optional bind mounts relative to the gateway directory.
    #[serde(default)]
    pub mounts: Vec<MountDecl>,
    /// Readiness healthcheck polled before the next companion or the gateway launches.
    pub healthcheck: CompanionHealthcheck,
}

impl CompanionDecl {
    /// The run-scoped `Runtime::Docker` identity for this companion, sharing the gateway's run
    /// scope so concurrent runs on one host cannot collide.
    pub fn runtime(&self, run_scope: Option<&str>) -> Runtime {
        Runtime::Docker {
            container: self.container.clone(),
            run_scope: run_scope.map(str::to_string),
        }
    }

    /// Environment variable name exported to post-boot `commands` carrying this companion's
    /// run-scoped container name (e.g. `"postgres"` -> `"OTB_COMPANION_POSTGRES_CONTAINER"`).
    pub fn container_env_var(&self) -> String {
        let norm: String = self
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        format!("OTB_COMPANION_{norm}_CONTAINER")
    }
}

/// One config file: a template beside the gateway, and where the rendered result goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    /// Template path, relative to the gateway's own directory.
    pub template: String,
    /// Rendered output, relative to the same directory. This is what a mount points at.
    pub output: String,
}

/// A file the gateway reads, rendered by the harness and handed to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountDecl {
    /// Path on the box, relative to the gateway's own directory.
    pub host_path: String,
    /// Where the gateway expects to find it.
    pub container_path: String,
    #[serde(default = "default_true")]
    pub read_only: bool,
}

fn default_true() -> bool {
    true
}

/// Whether a path is a file this box can execute.
///
/// Used to pick among declared binary candidates. On a non-unix host the mode bits are unavailable,
/// so existence is the best available answer; the field runs on Linux and the distinction only
/// matters there.
fn is_executable(p: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// The first declared binary candidate that exists and is executable, or the first declared when none
/// does: before the build has run there is nothing on disk, and the launch must then fail on that
/// path with its own evidence.
fn resolve_binary(candidates: &[String], gw_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    candidates
        .iter()
        .map(|b| gw_dir.join(b))
        .find(|p| is_executable(p))
        .or_else(|| candidates.first().map(|b| gw_dir.join(b)))
}

/// How many cores a cpuset list covers: "0-3" is four, and so is "0-1,4-5".
///
/// Read by the same parser as the core-overlap guard and the utilisation figure, so all of them
/// describe one pin. A list naming no core counts as one: claiming more parallelism than the pin
/// allows is the direction that corrupts a measurement.
fn core_count(cores: &str) -> usize {
    crate::procsample::parse_cores(cores).len().max(1)
}

/// Whether `name` is an egress column, spelled as the engine looks it up.
fn is_egress_column(name: &str) -> bool {
    crate::ingress::Dialect::ALL
        .iter()
        .any(|d| d.as_str() == name)
}

/// Whether `cell` names a cell of the grid: an ingress and an egress dialect joined by `sep`.
fn names_a_cell(cell: &str, sep: char) -> bool {
    cell.split_once(sep).is_some_and(|(ingress, egress)| {
        crate::ingress::Dialect::INGRESS
            .iter()
            .any(|d| d.as_str() == ingress)
            && is_egress_column(egress)
    })
}

/// Whether an image reference pins its content: `...@sha256:<64 lowercase hex digits>`.
fn is_digest_pinned(image: &str) -> bool {
    image.split_once("@sha256:").is_some_and(|(name, digest)| {
        !name.is_empty()
            && digest.len() == 64
            && digest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Everything needed to start one gateway, as DATA.
/// deny_unknown_fields for the reason `Runtime` carries it: `launch` is where image, env, args and
/// mounts live, so a typo'd or misplaced key here is exactly the silent no-op that once measured the
/// wrong binary under another version's label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LaunchDecl {
    /// An image, an env block, some mounts and a port. Most entrants.
    Docker {
        image: String,
        /// Environment handed to the container, in declaration order.
        #[serde(default)]
        env: Vec<(String, String)>,
        /// Arguments after the image, for an entrypoint that takes them.
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        mounts: Vec<MountDecl>,
    },
    /// A process run directly on the box, usually from a binary its `build` script produces.
    Native {
        /// A script in the gateway's own directory that produces the binary, run once before the
        /// first launch and never between egress columns. It installs a toolchain, so it must not be
        /// running during the measurement window: the shell ordered the build before the memory
        /// baseline for exactly that reason.
        #[serde(default)]
        build: Option<String>,
        /// Candidate paths to the built binary, first one that exists and is executable wins.
        ///
        /// A LIST because one entrant's crate does not emit a stable output name and the shell had to
        /// `find` across three of them. Declaring the candidates keeps that as data a reader can see,
        /// rather than a search whose result nothing records.
        binary: Vec<String>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
        /// Names REMOVED from the child environment before it starts.
        ///
        /// NOT hygiene. One entrant's config loader claims every variable sharing its prefix and
        /// feeds it to a deny-unknown-fields deserializer, so the harness's own documented override
        /// variables kill config load before the port binds. The binary is backgrounded, so the
        /// launch still returns success and the only symptom is "port not listening" on every
        /// attempt of every column.
        ///
        /// `std::process::Command` inherits the parent environment, and an env block can only ADD, so
        /// without this the class is unrepresentable.
        #[serde(default)]
        env_unset: Vec<String>,
    },
}

/// Why a gateway could not be read from its directory. Every variant names the file: "manifest load
/// failed" with no path is the same as no message when a gateway has four of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestLoadError {
    Unreadable {
        path: std::path::PathBuf,
        why: String,
    },
    Malformed {
        path: std::path::PathBuf,
        why: String,
    },
}

impl std::fmt::Display for ManifestLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestLoadError::Unreadable { path, why } => {
                write!(f, "cannot read {}: {why}", path.display())
            }
            ManifestLoadError::Malformed { path, why } => {
                write!(f, "{} is not valid: {why}", path.display())
            }
        }
    }
}

impl std::error::Error for ManifestLoadError {}

/// Parse a sidecar env file: `KEY=value` sets, a leading `-` REMOVES.
///
/// Removal is not a convenience. One entrant's config loader claims every variable sharing its
/// prefix and feeds it to a deny-unknown-fields deserializer, so the harness's own override
/// variables kill config load before the port binds - and the process is backgrounded, so the launch
/// reports success and the only symptom is a port that never listens. An env block that can only ADD
/// cannot express it.
///
/// Deliberately parsed, never executed: nothing in the measurement path runs untrusted config.
///
/// A LINE THAT IS NEITHER IS REFUSED, naming it. It used to be skipped, and a shell-style line was
/// taken literally (`export FOO=bar` set a variable named "export FOO"): either way the gateway ran
/// without a variable its env file declares, which surfaces as a gateway that boots wrong rather
/// than as a setup error. Values are taken verbatim (quotes included), as `docker --env-file` does.
fn parse_env(raw: &str) -> Result<EnvSidecar, String> {
    let mut set = Vec::new();
    let mut unset = Vec::new();
    for (i, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // No '=' either: "-NAME=value" would remove a variable literally called "NAME=value".
        let name_ok =
            |n: &str| !n.is_empty() && !n.contains(|c: char| c.is_whitespace() || c == '=');
        if let Some(name) = line.strip_prefix('-') {
            let name = name.trim();
            if !name_ok(name) {
                return Err(format!(
                    "line {}: {line:?} does not name one variable to remove",
                    i + 1
                ));
            }
            unset.push(name.to_string());
        } else if let Some((k, v)) = line.split_once('=').filter(|(k, _)| name_ok(k.trim())) {
            set.push((k.trim().to_string(), v.trim().to_string()));
        } else {
            return Err(format!(
                "line {}: {line:?} is neither NAME=value nor -NAME, so it would set nothing",
                i + 1
            ));
        }
    }
    Ok((set, unset))
}

/// A parsed env sidecar: the variables it sets, and the names it removes.
type EnvSidecar = (Vec<(String, String)>, Vec<String>);

/// Why a config could not be rendered. Every variant names the file, because "config render failed"
/// with no path is the same as no message at all when a gateway has more than one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigRenderError {
    Unreadable {
        path: std::path::PathBuf,
        why: String,
    },
    Unwritable {
        path: std::path::PathBuf,
        why: String,
    },
    Placeholder {
        path: std::path::PathBuf,
        why: String,
    },
}

impl std::fmt::Display for ConfigRenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigRenderError::Unreadable { path, why } => {
                write!(f, "cannot read config template {}: {why}", path.display())
            }
            ConfigRenderError::Unwritable { path, why } => {
                write!(f, "cannot write rendered config {}: {why}", path.display())
            }
            ConfigRenderError::Placeholder { path, why } => {
                write!(f, "config template {}: {why}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigRenderError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    Empty(&'static str),
    BadPort,
    /// A field still carrying a shell variable that was never expanded. These manifests were
    /// EXTRACTED from shell, where one gateway writes `GW_MODEL="$SOME_MODEL"` - one indirection away
    /// from the literal it resolves to. Extract the wrong side of that and the field holds the
    /// reference instead of a model name. Non-empty, so every existing check passes it.
    UnexpandedVariable {
        field: &'static str,
        raw: String,
    },
    /// A config setting with no stated necessity cannot be lint-checked, so it cannot ship.
    ConfigWithoutReason(String),
    /// A launch declaration refers to something the harness does not supply. Loud rather than passed
    /// through: a `{TYPO}` reaching a container as a literal is a misconfiguration that boots and
    /// measures fine, and publishes a number taken under the wrong settings.
    UnknownPlaceholder {
        name: String,
        raw: String,
    },
    /// A declared constant refers to itself, directly or through a ring of others.
    ConstantCycle {
        name: String,
    },
    /// A native `proc_match` too generic to name one process. Refused at load rather than at match
    /// time: by then the wrong process has already been signalled or measured, and the result looks
    /// like a number rather than like a fault.
    IndistinctProcMatch(String),
    /// A declared `matrix` that is not one row per ingress dialect of one '0'/'1' per egress.
    BadMatrix(String),
    /// A header line with no colon, which cannot be sent as "Name: value".
    HeaderWithoutColon(String),
    /// A companion container declaration that is malformed, colliding, or missing a healthcheck.
    InvalidCompanion(String),
}

/// How deep a constant may refer to other constants before it is treated as a cycle. One real chain
/// exists (a path built from a model name); anything much deeper is a mistake, not a design.
const MAX_CONSTANT_DEPTH: usize = 8;

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::Empty(field) => write!(f, "{field} must not be empty"),
            ManifestError::BadPort => write!(f, "port must be non-zero"),
            ManifestError::ConfigWithoutReason(k) => {
                write!(f, "config setting {k:?} has no key to attach a reason to")
            }
            ManifestError::IndistinctProcMatch(why) => write!(f, "{why}"),
            ManifestError::BadMatrix(why) => write!(f, "matrix {why}"),
            ManifestError::HeaderWithoutColon(line) => write!(
                f,
                "header {line:?} has no colon, so it cannot be sent - write it as it appears on the \
                 wire, \"Name: value\""
            ),
            ManifestError::InvalidCompanion(why) => write!(f, "companion {why}"),
            ManifestError::ConstantCycle { name } => {
                write!(f, "constant {name:?} refers to itself, directly or through a ring of others")
            }
            // Deliberately does NOT say where: this same error is raised for a launch declaration,
            // a config template and a header value, and the caller knows which of those it was
            // reading. Naming the wrong one is worse than naming none.
            ManifestError::UnknownPlaceholder { name, raw } => {
                let shown: String = raw.chars().take(60).collect();
                write!(
                    f,
                    "refers to {{{name}}}, which the harness does not supply. Use one of MOCK_PORT, GW_PORT, GW_MODEL, GW_AUTH, GW_DIR, CORES, NCORE, or declare it in `constants`. For a literal brace write {{{{ }}}}. In: {shown:?}"
                )
            }
            ManifestError::UnexpandedVariable { field, raw } => write!(
                f,
                "{field} still holds an unexpanded shell variable ({raw:?}): the extraction took the reference, not the value"
            ),
        }
    }
}

/// PARALLELISM, SET BY THE HARNESS FOR EVERY GATEWAY, FROM THE CORES IT PINNED.
///
/// The harness decides how many cores a gateway gets. It follows that the harness, not the gateway,
/// must tell the gateway's runtime how many it got, and must tell every gateway the same way.
///
/// Pinning alone is not enough, and the gap is silent. A cpuset restricts which cores a process may
/// run on; it does not change what a runtime THINKS is available. Some runtimes ask the kernel for
/// their affinity and get the right answer; others read the machine's online CPU count and size
/// their thread pools for a sixteen core box while confined to four. That gateway then runs with
/// four times the threads it should have, contends with itself, and publishes a number that
/// describes a configuration no operator would deploy.
///
/// Set centrally rather than left to each gateway's own env block: a per-gateway setting is easy to
/// drop silently, since a missing one still lets the gateway boot with nothing to signal the mistake.
///
/// The list is deliberately runtime-standard names only. A gateway whose runtime has its own knob
/// declares it in its own env with `{NCORE}`, because naming one entrant's variable in shared code
/// would be per-gateway logic in the one place that must not have any.
fn pinned_parallelism(ncore: usize) -> Vec<(String, String)> {
    let n = ncore.to_string();
    [
        // Go: honours affinity already, set anyway so the value is explicit and identical everywhere.
        "GOMAXPROCS",
        // Node/libuv worker pool.
        "UV_THREADPOOL_SIZE",
        // Rust rayon.
        "RAYON_NUM_THREADS",
        // OpenMP, which numeric python stacks size their pools from.
        "OMP_NUM_THREADS",
    ]
    .iter()
    .map(|k| ((*k).to_string(), n.clone()))
    .collect()
}

/// Why a declared `matrix` is not the documented grid, or `None` if it is (or is undeclared).
///
/// Empty means undeclared. Otherwise it must be one row per `Dialect::ALL` ingress, or one per
/// `Dialect::INGRESS` once the inbound-only rows are in, each exactly one '0'/'1' per egress:
/// `matrix_declared_capable` reads every other byte as a declared '0', and a short row as undeclared,
/// so a malformed grid would silently skip or probe the wrong cells.
fn matrix_shape_problem(matrix: &[String]) -> Option<String> {
    let n = crate::ingress::Dialect::ALL.len();
    if matrix.is_empty() {
        return None;
    }
    let full = crate::ingress::Dialect::INGRESS.len();
    if matrix.len() != n && matrix.len() != full {
        return Some(format!(
            "has {} rows; it must have {n} (one per provider dialect), or {full} with the inbound-only rows",
            matrix.len()
        ));
    }
    for (i, row) in matrix.iter().enumerate() {
        if row.len() != n || !row.bytes().all(|b| b == b'0' || b == b'1') {
            return Some(format!(
                "row {i} is {row:?}; every row must be exactly {n} characters of '0' or '1'"
            ));
        }
    }
    None
}

/// This cell's declared capability, from a manifest's `matrix` (rows in `Dialect::INGRESS` order,
/// each of six `'0'`/`'1'` chars in `Dialect::ALL` order). `None` means undeclared (probe normally - backward
/// compatible with a manifest that sets no `matrix` at all); `Some(bool)` is the declared answer,
/// and a `Some(false)` cell must never be probed - see `Manifest::matrix`'s own doc for why.
pub fn matrix_declared_capable(matrix: &[String], ingress: &str, egress: &str) -> Option<bool> {
    let ing_i = crate::ingress::Dialect::INGRESS
        .iter()
        .position(|d| d.as_str() == ingress)?;
    let eg_i = crate::ingress::Dialect::ALL
        .iter()
        .position(|d| d.as_str() == egress)?;
    let row = matrix.get(ing_i)?;
    row.as_bytes().get(eg_i).map(|b| *b == b'1')
}

/// Whether this cell is one the RIG cannot pose at all (distinct from a declared incapability).
pub fn is_untestable_cell(untestable: &[String], ingress: &str, egress: &str) -> bool {
    untestable
        .iter()
        .any(|pair| pair.as_str() == format!("{ingress}/{egress}"))
}

/// The `inbound.json` sidecar: which upstreams this gateway answers an inbound-only dialect from.
///
/// A file of its own, like `headers.json`, rather than two more rows in definition.json: the frozen
/// engine in ENGINE_PIN refuses a grid that is not six rows and ignores a sidecar it does not know, so
/// the same tree validates under both it and this engine.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct InboundDeclaration {
    /// One entry per `Dialect::INBOUND_ONLY` name, each a row in the same format as `matrix`'s.
    matrix: std::collections::BTreeMap<String, String>,
    /// The cited reasoning, shown to a reader on the `'0'` cells.
    note: String,
}

impl InboundDeclaration {
    /// The rows in `Dialect::INBOUND_ONLY` order. Every inbound-only dialect must be named, and
    /// nothing else may be: a missing one would shift the rows, a misspelled one would be ignored.
    fn rows(&self) -> Result<Vec<String>, String> {
        let names = crate::ingress::Dialect::INBOUND_ONLY.map(|d| d.as_str());
        if let Some(extra) = self.matrix.keys().find(|k| !names.contains(&k.as_str())) {
            return Err(format!(
                "matrix names {extra:?}, which is not one of {}",
                names.join(", ")
            ));
        }
        names
            .iter()
            .map(|n| {
                self.matrix
                    .get(*n)
                    .cloned()
                    .ok_or_else(|| format!("matrix has no row for {n}"))
            })
            .collect()
    }
}

impl Manifest {
    pub fn declared_capable(&self, ingress: &str, egress: &str) -> Option<bool> {
        matrix_declared_capable(&self.matrix, ingress, egress)
    }

    pub fn is_untestable_cell(&self, ingress: &str, egress: &str) -> bool {
        is_untestable_cell(&self.untestable, ingress, egress)
    }

    /// Bind every container this manifest starts, the gateway's and its companions', to one run.
    pub fn scope_to_run(&mut self, run_id: &str) {
        self.runtime = self.runtime.scoped_to_run(run_id);
        self.run_scope = sanitize_run_scope(run_id);
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        for (v, field) in [
            (&self.name, "name"),
            (&self.display, "display"),
            (&self.repo, "repo"),
            (&self.path, "path"),
            (&self.model, "model"),
        ] {
            if v.trim().is_empty() {
                return Err(ManifestError::Empty(field));
            }
        }

        // An extraction artefact, not a typo, and the reason it needs its own check: a field holding
        // an unexpanded reference is non-empty, so every check above passes it, and it survives all
        // the way to the wire. A model name that is really a shell reference is sent as the request body's model,
        // the gateway rejects it against the model its own route declares, and `probe.rs` classifies
        // any status from a healthy rig as `NotConfigured` - "the gateway answered, deterministically,
        // that this pairing does not light up". The board then publishes OUR extraction bug as that
        // gateway's own capability denial. No legitimate value of any of these fields contains `$`.
        for (v, field) in [
            (&self.name, "name"),
            (&self.display, "display"),
            (&self.repo, "repo"),
            (&self.path, "path"),
            (&self.model, "model"),
            (&self.auth, "auth"),
            (&self.lang, "lang"),
            (&self.class, "class"),
        ] {
            if v.contains('$') {
                return Err(ManifestError::UnexpandedVariable {
                    field,
                    raw: v.clone(),
                });
            }
        }
        // The same wire, the same rationale: per-egress headers (headers.json), per-cell paths and
        // per-egress model names reach the gateway exactly as `headers` do.
        for (h, field) in self
            .headers
            .iter()
            .map(|h| (h, "headers"))
            .chain(
                self.egress_headers
                    .values()
                    .flatten()
                    .map(|h| (h, "egress_headers")),
            )
            .chain(self.cell_paths.values().map(|p| (p, "cell_paths")))
            .chain(self.egress_models.values().map(|m| (m, "egress_models")))
        {
            if h.contains('$') {
                return Err(ManifestError::UnexpandedVariable {
                    field,
                    raw: h.clone(),
                });
            }
        }
        if self.runtime.declared_identity().contains('$') {
            return Err(ManifestError::UnexpandedVariable {
                field: "runtime identity",
                raw: self.runtime.declared_identity().to_string(),
            });
        }
        if self.runtime.declared_identity().trim().is_empty() {
            return Err(ManifestError::Empty("runtime identity"));
        }
        // A NATIVE IDENTITY MUST BE DISTINCTIVE, checked here rather than trusted at match time. The
        // stop path signals, and the memory reader sums, whatever command lines contain this string;
        // a generic one selects a bystander and publishes its memory - or kills it - under this
        // gateway's name.
        if let Runtime::Native { proc_match } = &self.runtime {
            if let Some(why) = proc_match_problem(proc_match) {
                return Err(ManifestError::IndistinctProcMatch(why));
            }
        }
        if self.port == 0 {
            return Err(ManifestError::BadPort);
        }
        for c in &self.config {
            if c.key.trim().is_empty() {
                return Err(ManifestError::ConfigWithoutReason(c.key.clone()));
            }
        }
        if let Some(why) = matrix_shape_problem(&self.matrix) {
            return Err(ManifestError::BadMatrix(why));
        }
        self.validate_companions()?;
        Ok(())
    }

    fn validate_companions(&self) -> Result<(), ManifestError> {
        let mut names = std::collections::BTreeSet::new();
        let mut containers = std::collections::BTreeSet::new();
        let mut ports = std::collections::BTreeSet::new();
        if self.runtime.is_docker() {
            containers.insert(self.runtime.declared_identity().to_string());
        }
        ports.insert(self.port);

        for c in &self.companions {
            let name = c.name.trim();
            if name.is_empty() {
                return Err(ManifestError::InvalidCompanion(
                    "name must not be empty".to_string(),
                ));
            }
            if !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            {
                return Err(ManifestError::InvalidCompanion(format!(
                    "{name:?} must use lowercase ASCII letters, digits, or hyphens"
                )));
            }
            if !names.insert(name.to_string()) {
                return Err(ManifestError::InvalidCompanion(format!(
                    "duplicate companion name {name:?}"
                )));
            }
            let container = c.container.trim();
            if container.is_empty() {
                return Err(ManifestError::InvalidCompanion(format!(
                    "{name:?} container must not be empty"
                )));
            }
            if container.contains('$') {
                return Err(ManifestError::UnexpandedVariable {
                    field: "companion container",
                    raw: c.container.clone(),
                });
            }
            if !containers.insert(container.to_string()) {
                return Err(ManifestError::InvalidCompanion(format!(
                    "{name:?} container {container:?} collides with the gateway or another companion"
                )));
            }
            if c.image.trim().is_empty() {
                return Err(ManifestError::InvalidCompanion(format!(
                    "{name:?} image must not be empty"
                )));
            }
            if c.image.contains('$') {
                return Err(ManifestError::UnexpandedVariable {
                    field: "companion image",
                    raw: c.image.clone(),
                });
            }
            if !is_digest_pinned(&c.image) {
                return Err(ManifestError::InvalidCompanion(format!(
                    "{name:?} image {:?} is not pinned by digest: write name:tag@sha256:<64 hex \
                     digits>, so every run measures the same companion",
                    c.image
                )));
            }
            if let Some(p) = c.port {
                if p == 0 {
                    return Err(ManifestError::InvalidCompanion(format!(
                        "{name:?} port must be non-zero"
                    )));
                }
                if !ports.insert(p) {
                    return Err(ManifestError::InvalidCompanion(format!(
                        "{name:?} port {p} collides with the gateway or another companion"
                    )));
                }
            }
            match &c.healthcheck {
                CompanionHealthcheck::Exec {
                    cmd,
                    interval_s,
                    timeout_s,
                    retries,
                } => {
                    if cmd.is_empty() || cmd.first().is_none_or(|x| x.trim().is_empty()) {
                        return Err(ManifestError::InvalidCompanion(format!(
                            "{name:?} exec healthcheck cmd must not be empty"
                        )));
                    }
                    if *interval_s == 0 || *timeout_s == 0 || *retries == 0 {
                        return Err(ManifestError::InvalidCompanion(format!(
                            "{name:?} healthcheck interval_s, timeout_s, and retries must be >= 1"
                        )));
                    }
                }
                CompanionHealthcheck::Tcp {
                    port,
                    interval_s,
                    retries,
                } => {
                    if *port == 0 {
                        return Err(ManifestError::InvalidCompanion(format!(
                            "{name:?} tcp healthcheck port must be non-zero"
                        )));
                    }
                    // Only a declared port is checked free before the container starts, and the probe
                    // cannot tell this companion's listener from one that was already there.
                    if c.port != Some(*port) {
                        return Err(ManifestError::InvalidCompanion(format!(
                            "{name:?} tcp healthcheck port {port} must also be the companion's \
                             declared port"
                        )));
                    }
                    if *interval_s == 0 || *retries == 0 {
                        return Err(ManifestError::InvalidCompanion(format!(
                            "{name:?} healthcheck interval_s and retries must be >= 1"
                        )));
                    }
                }
                CompanionHealthcheck::DockerHealth {
                    interval_s,
                    retries,
                } => {
                    if *interval_s == 0 || *retries == 0 {
                        return Err(ManifestError::InvalidCompanion(format!(
                            "{name:?} healthcheck interval_s and retries must be >= 1"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Values a launch declaration may refer to, resolved at launch time.
    ///
    /// A CLOSED SET, and small. `GOMAXPROCS={NCORE}` is why this exists at all: two manifests set the
    /// Go runtime's thread count from the size of the pinned core range, and a literal there would
    /// mean the gateway runs at the host's core count inside a four-core cpuset - which is the
    /// comparability basis of every number on the board, not a detail. An unknown placeholder is an
    /// error rather than being passed through, because a `{TYPO}` reaching a container as a literal
    /// is a misconfiguration that boots and measures fine.
    fn substitute(
        &self,
        template: &str,
        cores: &str,
        mock_port: u16,
        gw_dir: &std::path::Path,
    ) -> Result<String, ManifestError> {
        self.substitute_at(template, cores, mock_port, gw_dir, 0)
    }

    fn substitute_at(
        &self,
        template: &str,
        cores: &str,
        mock_port: u16,
        gw_dir: &std::path::Path,
        depth: usize,
    ) -> Result<String, ManifestError> {
        let ncore = core_count(cores);
        let mut out = String::with_capacity(template.len());
        let mut rest = template;
        while let Some(at) = rest.find(['{', '}']) {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];

            // A DOUBLED BRACE IS A LITERAL ONE, either way round. Config formats use braces of their
            // own - one template is JSON and is nothing but braces, another documents a URL shape as
            // `{api_base}` in a comment - so both halves have to be escapable: handling only `{{`
            // would render a YAML `error_map: {}` as `{}}`, invalid YAML the gateway refuses to boot.
            if let Some(after) = tail.strip_prefix("{{") {
                out.push('{');
                rest = after;
                continue;
            }
            if let Some(after) = tail.strip_prefix("}}") {
                out.push('}');
                rest = after;
                continue;
            }
            // A lone closing brace is content: nothing opened it.
            if let Some(after) = tail.strip_prefix('}') {
                out.push('}');
                rest = after;
                continue;
            }

            let Some(close) = tail.find('}') else {
                // An unmatched opening brace is content too, not a truncated placeholder.
                out.push_str(tail);
                return Ok(out);
            };
            let name = &tail[1..close];
            let value = match name {
                "NCORE" => ncore.to_string(),
                "CORES" => cores.to_string(),
                "GW_PORT" => self.port.to_string(),
                "MOCK_PORT" => mock_port.to_string(),
                "GW_AUTH" => self.auth.clone(),
                "GW_DIR" => gw_dir.to_string_lossy().into_owned(),
                "GW_MODEL" => self.model.clone(),
                // A manifest's own declared constant, resolved recursively because one of them is
                // genuinely written in terms of another: a bedrock path built from a bedrock model
                // name. The depth bound is what makes that safe - a constant that refers to itself,
                // directly or in a ring, stops with a named error instead of a stack overflow.
                name if self.constants.contains_key(name) => {
                    if depth >= MAX_CONSTANT_DEPTH {
                        return Err(ManifestError::ConstantCycle {
                            name: name.to_string(),
                        });
                    }
                    let raw = self.constants.get(name).cloned().unwrap_or_default();
                    self.substitute_at(&raw, cores, mock_port, gw_dir, depth + 1)?
                }
                other => {
                    return Err(ManifestError::UnknownPlaceholder {
                        name: other.to_string(),
                        raw: template.to_string(),
                    })
                }
            };
            out.push_str(&value);
            rest = &tail[close + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// The launch this manifest describes, ready to hand to `launch::launch`.
    ///
    /// `None` when the manifest declares no launch: the harness is then driving a gateway someone
    /// else started, which is what every run did until now.
    ///
    /// The container's `--name` is NOT taken from here. It comes from `runtime.identity()`, the same
    /// string the memory readers and the stop path use, so the thing that gets started, the thing
    /// that gets measured and the thing that gets stopped cannot be three different containers.
    ///
    /// `gw_dir` resolves the mounts: a manifest declares its config files relative to its own
    /// directory, because an absolute path in a manifest is a path that only works on one machine.
    pub fn launch_spec(
        &self,
        cores: &str,
        mock_port: u16,
        gw_dir: &std::path::Path,
        ready_budget: std::time::Duration,
        boot_backoff: std::time::Duration,
    ) -> Option<Result<crate::launch::LaunchSpec, ManifestError>> {
        let decl = self.launch.as_ref()?;
        let subst = |v: &str| self.substitute(v, cores, mock_port, gw_dir);
        let subst_all = |xs: &[String]| -> Result<Vec<String>, ManifestError> {
            xs.iter().map(|x| subst(x)).collect()
        };
        let subst_env = |xs: &[(String, String)]| -> Result<Vec<(String, String)>, ManifestError> {
            xs.iter().map(|(k, v)| Ok((k.clone(), subst(v)?))).collect()
        };

        // THE BUILD STEP, wired to the pre-launch seam that already exists: a declared `build`
        // script must actually run before launch, or a source-built entrant's launcher is told to
        // run a binary nothing ever produced, and it never becomes ready.
        //
        // Run ONCE, before the first attempt, which is where the shell put it and for the same
        // reason: it installs a toolchain and compiles, and that must not happen inside a
        // measurement window.
        let pre_launch = match decl {
            LaunchDecl::Native {
                build: Some(script),
                ..
            } => Some(crate::launch::PreLaunchStep {
                command: gw_dir.join(script).to_string_lossy().into_owned(),
                args: Vec::new(),
                // A release build of a gateway from source, on a cold box that may also be
                // installing a toolchain. Generous on purpose: the failure this bound exists to
                // catch is a hang, and a build that is merely slow is not a hang.
                timeout: std::time::Duration::from_secs(30 * 60),
            }),
            _ => None,
        };

        let kind = match decl {
            LaunchDecl::Docker {
                image,
                env,
                args,
                mounts,
            } => {
                let env = match subst_env(env) {
                    Ok(e) => e,
                    Err(e) => return Some(Err(e)),
                };
                let args = match subst_all(args) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                crate::launch::LaunchKind::Docker {
                    image: image.clone(),
                    // THE HARNESS WINS. The gateway's own env goes first and the pinning values
                    // last, because a later assignment overrides an earlier one and no entrant may
                    // opt out of the core limit it is being measured under.
                    env: env
                        .into_iter()
                        .chain(pinned_parallelism(core_count(cores)))
                        .collect(),
                    // Every entrant uses host networking: the gateway binds the port it declares and
                    // the harness drives that port. A published mapping would put a NAT hop inside
                    // every measured request.
                    port: crate::launch::PortMapping::Host,
                    mounts: mounts
                        .iter()
                        .map(|m| crate::launch::Mount {
                            // ABSOLUTE. A container runtime reads a relative source as a named
                            // VOLUME, not a path, and refuses it: "includes invalid characters for a
                            // local volume name". Canonicalize where possible so the path is also
                            // free of `..` and symlinks; fall back to joining if the file is not
                            // there yet, so the failure is the launch reporting a missing config
                            // rather than this silently producing a relative path again.
                            host_path: {
                                let p = gw_dir.join(&m.host_path);
                                std::fs::canonicalize(&p)
                                    .unwrap_or_else(|_| {
                                        std::env::current_dir().map(|c| c.join(&p)).unwrap_or(p)
                                    })
                                    .to_string_lossy()
                                    .into_owned()
                            },
                            container_path: m.container_path.clone(),
                            read_only: m.read_only,
                        })
                        .collect(),
                    command: args,
                }
            }
            LaunchDecl::Native {
                build,
                binary,
                args,
                env,
                env_unset,
            } => {
                let Some(bin) = resolve_binary(binary, gw_dir) else {
                    return Some(Err(ManifestError::Empty("launch binary")));
                };
                let env = match subst_env(env) {
                    Ok(e) => e,
                    Err(e) => return Some(Err(e)),
                };
                let args = match subst_all(args) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                let _ = build; // consumed by the pre-launch step above
                crate::launch::LaunchKind::Native {
                    binary: bin.to_string_lossy().into_owned(),
                    args,
                    // Same precedence as the container path: the harness states the core limit last.
                    env: env
                        .into_iter()
                        .chain(pinned_parallelism(core_count(cores)))
                        .collect(),
                    env_unset: env_unset.clone(),
                }
            }
        };

        Some(Ok(crate::launch::LaunchSpec {
            runtime: self.runtime.clone(),
            kind,
            cores: cores.to_string(),
            port: self.port,
            ready_budget,
            boot_backoff,
            pre_launch,
        }))
    }

    /// Pick the native binary again, for a spec built before its build script had run: nothing was on
    /// disk then, so `launch_spec` could only name the first candidate. A container has nothing to pick.
    pub fn refresh_binary(&self, spec: &mut crate::launch::LaunchSpec, gw_dir: &std::path::Path) {
        if let (
            Some(LaunchDecl::Native {
                binary: candidates, ..
            }),
            crate::launch::LaunchKind::Native { binary, .. },
        ) = (&self.launch, &mut spec.kind)
        {
            if let Some(found) = resolve_binary(candidates, gw_dir) {
                *binary = found.to_string_lossy().into_owned();
            }
        }
    }

    /// Run-scoped `Runtime::Docker` identities for every declared companion, sharing the gateway's
    /// run scope. Used by memory and CPU readers so the whole gateway + companion stack is measured
    /// together.
    pub fn companion_runtimes(&self) -> Vec<Runtime> {
        let scope = self.run_scope.as_deref();
        self.companions.iter().map(|c| c.runtime(scope)).collect()
    }

    /// Build launchable `CompanionSpec`s for every declared companion, pinned STRICTLY to `cores`
    /// (the gateway's own core set, identical to `launch_spec`) and sharing the gateway's run scope.
    pub fn companion_specs(
        &self,
        cores: &str,
        mock_port: u16,
        gw_dir: &std::path::Path,
    ) -> Result<Vec<crate::launch::CompanionSpec>, ManifestError> {
        let subst = |v: &str| self.substitute(v, cores, mock_port, gw_dir);
        let subst_all = |xs: &[String]| -> Result<Vec<String>, ManifestError> {
            xs.iter().map(|x| subst(x)).collect()
        };
        let subst_env = |xs: &[(String, String)]| -> Result<Vec<(String, String)>, ManifestError> {
            xs.iter().map(|(k, v)| Ok((k.clone(), subst(v)?))).collect()
        };
        let scope = self.run_scope.as_deref();
        let gw_id = self.runtime.declared_identity().to_string();
        let mut out = Vec::with_capacity(self.companions.len());
        for c in &self.companions {
            let env = subst_env(&c.env)?;
            let command = subst_all(&c.args)?;
            let healthcheck = match &c.healthcheck {
                CompanionHealthcheck::Exec {
                    cmd,
                    interval_s,
                    timeout_s,
                    retries,
                } => crate::launch::CompanionHealthcheckSpec::Exec {
                    cmd: subst_all(cmd)?,
                    interval: std::time::Duration::from_secs(*interval_s),
                    timeout: std::time::Duration::from_secs(*timeout_s),
                    retries: *retries,
                },
                CompanionHealthcheck::Tcp {
                    port,
                    interval_s,
                    retries,
                } => crate::launch::CompanionHealthcheckSpec::Tcp {
                    port: *port,
                    interval: std::time::Duration::from_secs(*interval_s),
                    retries: *retries,
                },
                CompanionHealthcheck::DockerHealth {
                    interval_s,
                    retries,
                } => crate::launch::CompanionHealthcheckSpec::DockerHealth {
                    interval: std::time::Duration::from_secs(*interval_s),
                    retries: *retries,
                },
            };
            let mounts = c
                .mounts
                .iter()
                .map(|m| crate::launch::Mount {
                    host_path: {
                        let p = gw_dir.join(&m.host_path);
                        std::fs::canonicalize(&p)
                            .unwrap_or_else(|_| {
                                std::env::current_dir().map(|cur| cur.join(&p)).unwrap_or(p)
                            })
                            .to_string_lossy()
                            .into_owned()
                    },
                    container_path: m.container_path.clone(),
                    read_only: m.read_only,
                })
                .collect();
            out.push(crate::launch::CompanionSpec {
                name: c.name.clone(),
                gateway_identity: gw_id.clone(),
                runtime: c.runtime(scope),
                image: c.image.clone(),
                cores: cores.to_string(),
                port: c.port,
                env: env
                    .into_iter()
                    .chain(pinned_parallelism(core_count(cores)))
                    .collect(),
                mounts,
                command,
                healthcheck,
            });
        }
        Ok(out)
    }

    /// Everything wrong with this gateway's setup, in one pass.
    ///
    /// ALL of it, not the first thing found. Someone adding a gateway wants the list, not a game of
    /// fix-one-rerun. Every finding names the file and says what to do.
    ///
    /// These are the mistakes that otherwise surface as a container that starts and immediately dies,
    /// which reads as the gateway being broken rather than as the setup being wrong.
    pub fn problems(&self, gw_dir: &std::path::Path) -> Vec<String> {
        let mut out = Vec::new();

        if let Err(e) = self.validate() {
            out.push(format!("definition.json: {e}"));
        }

        // A CELL PATH THAT CANNOT SUBSTITUTE MEASURES THE WRONG ROUTE. `cell_paths_for` drops it and
        // the cell silently falls back to the dialect's default path - a different wire than the
        // manifest declared, published under the cell's name. Caught here for the same reason the
        // header and template checks are: before the box-hours are spent.
        for (k, v) in &self.cell_paths {
            if let Err(e) = self.substitute(v, "0-3", 8000, gw_dir) {
                out.push(format!(
                    "cell_paths[{k}]: {v:?} cannot be substituted ({e}), so this cell would measure \
                     the dialect's default route instead of the declared one"
                ));
            }
        }

        // These are looked up by exact string, so an entry naming no real cell or column is read by
        // nothing, and the cell is measured as if it had never been declared.
        for cell in self.cell_paths.keys().filter(|c| !names_a_cell(c, '>')) {
            out.push(format!(
                "cell_paths has an entry for {cell:?}, which names no cell this benchmark drives: \
                 write \"ingress>egress\", for example \"openai>anthropic\""
            ));
        }
        for cell in self.untestable.iter().filter(|c| !names_a_cell(c, '/')) {
            out.push(format!(
                "untestable lists {cell:?}, which names no cell this benchmark drives: write \
                 \"ingress/egress\", for example \"openai/anthropic\""
            ));
        }
        for (field, column) in self
            .egress_models
            .keys()
            .map(|c| ("egress_models", c))
            .chain(self.egress.iter().map(|c| ("egress", c)))
            .filter(|(_, c)| !is_egress_column(c))
        {
            out.push(format!(
                "{field} names {column:?}, which is not an upstream dialect this benchmark speaks"
            ));
        }

        // A model name the run would refuse, found here before the box-hours are spent.
        for (column, model) in &self.egress_models {
            if let Err(e) = self.substitute(model, "0-3", 8000, gw_dir) {
                out.push(format!("egress_models[{column}]: {e}"));
            }
        }

        // A header the run would refuse, found here before the box-hours are spent. Resolved first, as
        // `headers_for` does, because a constant may supply the colon.
        for (label, line) in
            self.headers
                .iter()
                .map(|l| ("headers".to_string(), l))
                .chain(self.egress_headers.iter().flat_map(|(eg, ls)| {
                    ls.iter().map(move |l| (format!("egress_headers[{eg}]"), l))
                }))
        {
            match self.substitute(line, "0-3", 8000, gw_dir) {
                Err(e) => out.push(format!("{label}: {e}")),
                Ok(resolved) if !resolved.contains(':') => out.push(format!(
                    "{label}: header {line:?} has no colon, so the run would refuse it - write it as \
                     it appears on the wire, \"Name: value\""
                )),
                Ok(_) => {}
            }
        }

        // The gateway's own environment and arguments, substituted as `launch_spec` will.
        if let Some(LaunchDecl::Docker { env, args, .. } | LaunchDecl::Native { env, args, .. }) =
            &self.launch
        {
            for (k, v) in env {
                if let Err(e) = self.substitute(v, "0-3", 8000, gw_dir) {
                    out.push(format!("launch env {k}: {e}"));
                }
            }
            for arg in args {
                if let Err(e) = self.substitute(arg, "0-3", 8000, gw_dir) {
                    out.push(format!("launch arg {arg:?}: {e}"));
                }
            }
        }

        // A BUILD SCRIPT THAT IS DECLARED BUT NOT THERE.
        //
        // `validate` checks config templates, not this: a declared build script that does not exist
        // would point the launcher at a binary nothing had built, surfacing on a bench box as
        // `never became ready` instead of here, in a second.
        if let Some(crate::manifest::LaunchDecl::Native {
            build: Some(script),
            ..
        }) = &self.launch
        {
            let path = gw_dir.join(script);
            if !path.is_file() {
                out.push(format!(
                    "definition.json declares build script {script:?}, but {} does not exist, so the binary it is supposed to produce never will either",
                    path.display()
                ));
            } else if !is_executable(&path) {
                out.push(format!(
                    "build script {} is not executable, so the launcher cannot run it",
                    path.display()
                ));
            }
        }

        // A template that is declared but not there.
        for f in &self.config_files {
            let t = gw_dir.join(&f.template);
            if !t.is_file() {
                out.push(format!(
                    "definition.json declares config template {:?}, but {} does not exist",
                    f.template,
                    t.display()
                ));
                continue;
            }
            // A CONFIG TEMPLATE IS DATA, AND MUST NOT ASK FOR A COMMAND TO BE RUN.
            //
            // A gateway is a directory of data: static config files, an env block, headers. Nothing
            // executes to produce a config. Templates carried over from the retired shell manifests
            // still contained `$(...)`, which that shell expanded by calling a function; the engine
            // substitutes `{PLACEHOLDER}` and nothing else, so it wrote the text out verbatim and
            // the gateway got a config file with a shell fragment where a provider block belonged.
            //
            // It failed silently in the worst possible way. The gateway booted, bound its port,
            // answered every probe 404, and published as an entrant that serves nothing at all.
            // A placeholder the harness cannot supply. Caught here rather than at launch, where it
            // becomes a gateway booting with a literal `{MOCK_PORT}` in an upstream URL.
            // A TEMPLATE WE COULD NOT READ IS NOT A TEMPLATE THAT PASSED.
            //
            // This was `if let Ok(raw) = ...` with no else arm, so a template that exists (the
            // `is_file` check above passed) but cannot be read - a permissions bit, a transient EIO,
            // an NFS hiccup on CI - skipped BOTH checks below and pushed nothing. `otb validate`
            // reports a gateway as ok when `problems()` comes back empty, so the gate that exists
            // precisely to catch a config with a literal `{MOCK_PORT}` in an upstream URL would pass
            // it, with nothing distinguishing "checked and clean" from "never actually checked".
            // That is the same silent-failure shape the comment above calls the worst possible way to
            // fail, reproduced in the guard against it.
            let raw = match std::fs::read_to_string(&t) {
                Ok(raw) => Some(raw),
                Err(e) => {
                    out.push(format!(
                        "{}: exists but could not be read ({e}), so neither the shell-substitution \
                         nor the placeholder check could run on it. An unchecked template is not a \
                         clean one",
                        f.template
                    ));
                    None
                }
            };
            if let Some(raw) = raw {
                if let Some(bad) = raw.lines().find(|l| l.contains("$(")) {
                    out.push(format!(
                        "{}: contains a shell command substitution, which nothing will expand: {:?}. A config template is data; write the literal value or use a {{PLACEHOLDER}}",
                        f.template,
                        bad.trim()
                    ));
                }
                if let Err(e) = self.substitute(&raw, "0-3", 8000, gw_dir) {
                    out.push(format!("{}: {e}", f.template));
                }
            }
        }

        // A mount pointing at a file nothing renders. This is the one that costs the most to
        // diagnose in the wild: the container starts, finds no config, and exits, and the only
        // symptom is a port that never listens.
        if let Some(LaunchDecl::Docker { mounts, .. }) = &self.launch {
            for m in mounts {
                let rendered = self.config_files.iter().any(|f| f.output == m.host_path);
                let on_disk = gw_dir.join(&m.host_path).exists();
                if !rendered && !on_disk {
                    out.push(format!(
                        "launch mounts {:?}, but no config_files entry renders it and no such file exists. Either add a config_files entry whose output is {:?}, or check the path",
                        m.host_path, m.host_path
                    ));
                }
            }
        }

        // Companion containers: validate mounts and placeholder substitution before box-hours are
        // spent.
        for c in &self.companions {
            for m in &c.mounts {
                let rendered = self.config_files.iter().any(|f| f.output == m.host_path);
                let on_disk = gw_dir.join(&m.host_path).exists();
                if !rendered && !on_disk {
                    out.push(format!(
                        "companion {:?} mounts {:?}, but no config_files entry renders it and no such file exists",
                        c.name, m.host_path
                    ));
                }
            }
            for (k, v) in &c.env {
                if let Err(e) = self.substitute(v, "0-3", 8000, gw_dir) {
                    out.push(format!("companion {:?} env {k}: {e}", c.name));
                }
            }
            for arg in &c.args {
                if let Err(e) = self.substitute(arg, "0-3", 8000, gw_dir) {
                    out.push(format!("companion {:?} arg {arg:?}: {e}", c.name));
                }
            }
            if let CompanionHealthcheck::Exec { cmd, .. } = &c.healthcheck {
                for part in cmd {
                    if let Err(e) = self.substitute(part, "0-3", 8000, gw_dir) {
                        out.push(format!(
                            "companion {:?} healthcheck cmd {part:?}: {e}",
                            c.name
                        ));
                    }
                }
            }
        }

        // A native entrant with no binary to run.
        if let Some(LaunchDecl::Native { binary, .. }) = &self.launch {
            if binary.is_empty() {
                out.push(
                    "launch declares no binary candidates, so there is nothing to start"
                        .to_string(),
                );
            }
        }

        // An egress column declaring headers that the run will never walk.
        for column in self.egress_headers.keys() {
            if !is_egress_column(column) {
                out.push(format!(
                    "egress_headers (definition.json or headers.json) has an entry for {column:?}, which is not an upstream dialect this benchmark speaks"
                ));
            }
        }

        // The config-necessity standard, reported the same way as everything else rather than as a
        // separate tool a maintainer has to know to run.
        // Only BLOCKING findings are problems: `otb run` proceeds past a warning (it prints it), so
        // `otb validate` - which run-on-ec2.sh runs first - must not refuse what the run would accept.
        for f in crate::config_lint::lint(self, &Default::default()) {
            if f.severity == crate::config_lint::Severity::Block {
                out.push(format!("definition.json: {}", f.message));
            }
        }

        out
    }

    /// Whether `dir` declares a configuration for `suite_id` (always true for `"llm"`).
    pub fn has_suite(dir: &std::path::Path, suite_id: &str) -> bool {
        if suite_id.is_empty() || suite_id == "llm" {
            return dir.join("definition.json").is_file();
        }
        if dir
            .join("suites")
            .join(format!("{suite_id}.json"))
            .is_file()
        {
            return true;
        }
        Self::load(dir)
            .map(|m| m.suites.contains_key(suite_id))
            .unwrap_or(false)
    }

    /// Load a gateway manifest specialized for `suite_id`.
    /// For `"llm"` this is identical to `Manifest::load(dir)`.
    /// For other suites (e.g. `"mcp"`), reads either `suites.<id>` inside `definition.json` or the
    /// sidecar `gateways/<gw>/suites/<id>.json` and overlays it onto the gateway's shared identity,
    /// runtime, and pinned `launch` image/build so every suite benchmarks the exact same binary.
    pub fn load_for_suite(
        dir: &std::path::Path,
        suite_id: &str,
    ) -> Result<Manifest, ManifestLoadError> {
        let mut base = Self::load(dir)?;
        if suite_id.is_empty() || suite_id == "llm" {
            return Ok(base);
        }
        let sidecar = dir.join("suites").join(format!("{suite_id}.json"));
        let suite_cfg = if let Some(inline) = base.suites.get(suite_id).cloned() {
            inline
        } else if sidecar.is_file() {
            let text =
                std::fs::read_to_string(&sidecar).map_err(|e| ManifestLoadError::Unreadable {
                    path: sidecar.clone(),
                    why: e.to_string(),
                })?;
            serde_json::from_str::<SuiteManifest>(&text).map_err(|e| {
                ManifestLoadError::Malformed {
                    path: sidecar.clone(),
                    why: e.to_string(),
                }
            })?
        } else {
            return Err(ManifestLoadError::Unreadable {
                path: sidecar,
                why: format!(
                    "gateway {:?} has no suites.{suite_id} block in definition.json and no suites/{suite_id}.json sidecar",
                    base.name
                ),
            });
        };

        if let Some(port) = suite_cfg.port {
            base.port = port;
        }
        if let Some(path) = suite_cfg.path {
            base.path = path;
        }
        if let Some(auth) = suite_cfg.auth {
            base.auth = auth;
        }
        if !suite_cfg.headers.is_empty() {
            base.headers = suite_cfg.headers;
        }
        if !suite_cfg.config_files.is_empty() {
            base.config_files = suite_cfg.config_files;
        }
        if !suite_cfg.mounts.is_empty() {
            if let Some(LaunchDecl::Docker { mounts, .. }) = &mut base.launch {
                *mounts = suite_cfg.mounts;
            }
        }
        if !suite_cfg.egress.is_empty() {
            base.egress = suite_cfg.egress;
        }
        if !suite_cfg.matrix.is_empty() {
            base.matrix = suite_cfg.matrix;
        }
        if !suite_cfg.matrix_note.is_empty() {
            base.matrix_note = suite_cfg.matrix_note;
        }
        for (k, v) in suite_cfg.constants {
            base.constants.insert(k, v);
        }
        if !suite_cfg.config.is_empty() {
            base.config = suite_cfg.config;
        }
        Ok(base)
    }

    /// Validate a gateway manifest for `suite_id` (including suite-specific matrix dimensions and
    /// config template rendering).
    pub fn problems_for_suite(&self, gw_dir: &std::path::Path, suite_id: &str) -> Vec<String> {
        if suite_id.is_empty() || suite_id == "llm" {
            return self.problems(gw_dir);
        }
        let mut out = Vec::new();
        let driver = match crate::protocols::driver_for_suite(suite_id) {
            Ok(d) => d,
            Err(e) => {
                out.push(e);
                return out;
            }
        };
        if self.port == 0 {
            out.push("port must be non-zero".to_string());
        }
        if self.path.trim().is_empty() {
            out.push("path must not be empty".to_string());
        }
        let rows = driver.ingress_ids().len();
        let cols = driver.egress_ids().len();
        if !self.matrix.is_empty() {
            if self.matrix.len() != rows {
                out.push(format!(
                    "suite {suite_id} matrix has {} row(s), expected {rows}",
                    self.matrix.len()
                ));
            }
            for (i, row) in self.matrix.iter().enumerate() {
                if row.len() != cols || !row.bytes().all(|b| b == b'0' || b == b'1') {
                    out.push(format!(
                        "suite {suite_id} matrix row {i} ({row:?}) must be {cols} '0'/'1' characters"
                    ));
                }
            }
        }
        for eg in &self.egress {
            if !driver.egress_ids().contains(&eg.as_str()) {
                out.push(format!(
                    "suite {suite_id} egress {eg:?} is not a declared egress axis ({:?})",
                    driver.egress_ids()
                ));
            }
        }
        for f in &self.config_files {
            let tpl = gw_dir.join(&f.template);
            if !tpl.is_file() {
                out.push(format!(
                    "suite {suite_id} config template {} is missing",
                    f.template
                ));
            }
        }
        out
    }

    /// Read a gateway from its own directory: the definition, plus whatever sidecars it has.
    ///
    /// ONE FILE IS UNIFORM AND THE REST ARE THE GATEWAY'S OWN. `definition.json` has the same shape
    /// for every entrant, so a reader comparing two gateways is comparing like with like. Everything
    /// that differs - the env its process needs, the headers that select its upstreams, the config it
    /// boots on - sits beside it in the form that thing naturally takes.
    ///
    /// Every sidecar is optional. Some entrants are configured entirely by env or headers and have no
    /// config file at all.
    pub fn load(dir: &std::path::Path) -> Result<Manifest, ManifestLoadError> {
        let def_path = dir.join("definition.json");
        let text =
            std::fs::read_to_string(&def_path).map_err(|e| ManifestLoadError::Unreadable {
                path: def_path.clone(),
                why: e.to_string(),
            })?;
        let mut m: Manifest =
            serde_json::from_str(&text).map_err(|e| ManifestLoadError::Malformed {
                path: def_path.clone(),
                why: e.to_string(),
            })?;

        let env_path = dir.join("env");
        if env_path.is_file() {
            let raw =
                std::fs::read_to_string(&env_path).map_err(|e| ManifestLoadError::Unreadable {
                    path: env_path.clone(),
                    why: e.to_string(),
                })?;
            parse_env(&raw)
                .and_then(|(env, unset)| m.apply_env(env, unset))
                .map_err(|why| ManifestLoadError::Malformed {
                    path: env_path.clone(),
                    why,
                })?;
        }

        // One command per line. Blank lines and `#` comments are skipped so the file can explain
        // itself, which matters more here than anywhere else: these are the only place the harness
        // does something to a gateway rather than handing it a file.
        let commands_path = dir.join("commands");
        if commands_path.is_file() {
            let raw = std::fs::read_to_string(&commands_path).map_err(|e| {
                ManifestLoadError::Unreadable {
                    path: commands_path.clone(),
                    why: e.to_string(),
                }
            })?;
            m.commands = raw
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_string)
                .collect();
        }

        let headers_path = dir.join("headers.json");
        if headers_path.is_file() {
            let raw = std::fs::read_to_string(&headers_path).map_err(|e| {
                ManifestLoadError::Unreadable {
                    path: headers_path.clone(),
                    why: e.to_string(),
                }
            })?;
            let malformed = |why: String| ManifestLoadError::Malformed {
                path: headers_path.clone(),
                why,
            };
            let from_file: std::collections::BTreeMap<String, Vec<String>> =
                serde_json::from_str(&raw).map_err(|e| malformed(e.to_string()))?;
            // Refused like a doubly declared env: one of the two would be dropped without a word.
            if !m.egress_headers.is_empty() && !from_file.is_empty() {
                return Err(malformed(
                    "both definition.json (egress_headers) and headers.json declare the headers \
                     that select an upstream; declare them in one place"
                        .to_string(),
                ));
            }
            if !from_file.is_empty() {
                m.egress_headers = from_file;
            }
        }

        let inbound_path = dir.join("inbound.json");
        if inbound_path.is_file() {
            let malformed = |why: String| ManifestLoadError::Malformed {
                path: inbound_path.clone(),
                why,
            };
            let raw = std::fs::read_to_string(&inbound_path).map_err(|e| {
                ManifestLoadError::Unreadable {
                    path: inbound_path.clone(),
                    why: e.to_string(),
                }
            })?;
            let inbound: InboundDeclaration =
                serde_json::from_str(&raw).map_err(|e| malformed(e.to_string()))?;
            // The rows are positional, so they can only follow a complete six-row grid.
            if m.matrix.len() != crate::ingress::Dialect::ALL.len() {
                return Err(malformed(format!(
                    "extends definition.json's matrix, which has {} rows instead of {}",
                    m.matrix.len(),
                    crate::ingress::Dialect::ALL.len()
                )));
            }
            m.matrix.extend(inbound.rows().map_err(malformed)?);
            m.inbound_note = inbound.note;
        }
        Ok(m)
    }

    /// Manifest headers that name something the RIG already sends on every request of some dialect.
    ///
    /// Ledger RIG-12's remainder. `run::headers_for` composes the dialect's own credential headers
    /// (`Dialect::auth_headers`) and then adds the manifest's `headers` and `egress_headers`. Nothing
    /// stops a manifest declaring one of the dialect's own, and one does today: `x-api-key` and
    /// `anthropic-version`, both of which the anthropic dialect sends. With both copies on one
    /// request, HTTP does not define which a server honours: some take the first, some the last, some
    /// join them with a comma and fail the parse. Nothing errors. The gateway authenticates as
    /// SOMEBODY and publishes a clean number for a request whose credential we cannot state.
    ///
    /// PRECEDENCE, NOT REFUSAL, and that live manifest is why. Refusing at load would trade a
    /// measurement for no measurement at all, on a gateway whose duplicates are byte-identical to the
    /// headers they duplicate. So the wire is made unambiguous instead (`run::headers_for` drops the
    /// manifest's copy and keeps the dialect's), and the collision is DISCLOSED here: `otb run` prints
    /// it, naming the gateway and the header. `otb validate` does not, because it is not a setup
    /// mistake that breaks a launch.
    ///
    /// The rig's copy wins because the credential is the harness's to assert: `cfg.auth` is the
    /// token this run holds (one gateway mints it at launch), and the header shape is what a real
    /// client of that dialect sends. A manifest that could override it could have the gateway
    /// measured under an identity the harness cannot name, which is the same defect one level up.
    ///
    /// The name list is DERIVED from `Dialect::auth_headers` via `rig_owned_header_names`, over
    /// every dialect, so it cannot go stale when a dialect changes how it authenticates. Every
    /// dialect's, not just the ones this gateway declares: `egress` names upstreams, and a header in
    /// `headers` is sent on every ingress dialect the gateway is probed in.
    pub fn rig_owned_headers_declared(&self) -> Vec<String> {
        let owned: std::collections::BTreeSet<String> = crate::ingress::Dialect::INGRESS
            .iter()
            .flat_map(|d| d.rig_owned_header_names())
            .collect();
        let declared = self.headers.iter().map(|l| ("headers", l)).chain(
            self.egress_headers
                .iter()
                .flat_map(|(col, lines)| lines.iter().map(move |l| (col.as_str(), l))),
        );
        let mut out = Vec::new();
        for (where_, line) in declared {
            let Some((name, _)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            if owned.contains(&name) {
                out.push(format!(
                    "declares the header {name:?} (in {where_}), which the harness already sends itself \
                     on every request of the dialects that use it. Only the harness's own copy goes on \
                     the wire (`run::headers_for` drops this one), because two same-named headers on one \
                     request is a credential or route no reader of the board could name. Remove it from \
                     the manifest"
                ));
            }
        }
        out
    }

    /// Put a sidecar's env onto whichever launch kind this manifest declares.
    ///
    /// REFUSED, rather than silently dropped or overwritten, when the env file cannot land anywhere:
    /// variables with no launch to receive them, `-NAME` removals on a container (which inherits
    /// nothing from the harness), or an environment declared both in definition.json and in the env
    /// file (the file used to replace the definition's block wholesale, without a word).
    fn apply_env(&mut self, env: Vec<(String, String)>, unset: Vec<String>) -> Result<(), String> {
        match self.launch.as_mut() {
            None if env.is_empty() && unset.is_empty() => Ok(()),
            None => Err(
                "the env file declares variables but definition.json declares no launch, so \
                 nothing would receive them"
                    .to_string(),
            ),
            Some(LaunchDecl::Docker { env: e, .. }) => {
                if !unset.is_empty() {
                    return Err(format!(
                        "-NAME removals ({}) apply only to a native launch: a container does not \
                         inherit the harness environment, so there is nothing to remove",
                        unset.join(", ")
                    ));
                }
                if !e.is_empty() && !env.is_empty() {
                    return Err(
                        "both definition.json (launch.env) and the env file declare the \
                         environment; declare it in one place"
                            .to_string(),
                    );
                }
                if !env.is_empty() {
                    *e = env;
                }
                Ok(())
            }
            Some(LaunchDecl::Native {
                env: e,
                env_unset: u,
                ..
            }) => {
                if (!e.is_empty() && !env.is_empty()) || (!u.is_empty() && !unset.is_empty()) {
                    return Err(
                        "both definition.json (launch.env/env_unset) and the env file declare \
                         the environment; declare it in one place"
                            .to_string(),
                    );
                }
                if !env.is_empty() {
                    *e = env;
                }
                if !unset.is_empty() {
                    *u = unset;
                }
                Ok(())
            }
        }
    }

    /// `cell_paths` with its placeholders resolved, the same way `headers_for` resolves theirs.
    ///
    /// A per-cell path is exactly where a placeholder earns its keep. Bedrock's standard path embeds
    /// the model, and a gateway's Bedrock model id is never its OpenAI one, so the cell's real route
    /// is built from a constant the manifest already declares for its config template. Cloning these
    /// raw would send a literal `{NAME}` to the gateway, which answers 404, and a 404 on a declared
    /// pairing is published as the gateway not serving it - a red it did not earn, caused by us.
    ///
    /// Resolving here rather than pinning the expanded string in `cell_paths` keeps ONE source for
    /// the value: pinning it would go stale silently the day the constant changes, reintroducing the
    /// same unearned red with nothing to signal it.
    ///
    /// A key that cannot be resolved is dropped rather than sent half-substituted, so `path_for`
    /// falls back to the dialect's standard path - a wrong-but-honest probe of a real endpoint,
    /// never a request for a path built out of our own template syntax.
    pub fn cell_paths_for(
        &self,
        cores: &str,
        mock_port: u16,
        gw_dir: &std::path::Path,
    ) -> std::collections::BTreeMap<String, String> {
        self.cell_paths
            .iter()
            .filter_map(|(k, v)| {
                match self.substitute(v, cores, mock_port, gw_dir) {
                    Ok(path) => Some((k.clone(), path)),
                    // A CELL PATH THAT WOULD NOT SUBSTITUTE USED TO VANISH HERE.
                    //
                    // `.ok()?` dropped it silently, so a cell_path carrying a placeholder the harness
                    // cannot supply left no entry and no word - and the cell then measured the
                    // DIALECT'S DEFAULT path instead. A different route than the manifest declared,
                    // published under the cell's name, which is the one thing this field exists to
                    // prevent.
                    Err(e) => {
                        eprintln!(
                            "manifest: cell path for {k:?} could not be substituted ({e}), so this \
                             cell would fall back to the dialect's default route rather than the one \
                             its manifest declares"
                        );
                        None
                    }
                }
            })
            .collect()
    }

    /// `egress_models` with its placeholders resolved, the same way `headers_for` resolves theirs.
    ///
    /// An error, never the raw value: a literal `{NAME}` in the request body is a model the gateway
    /// truthfully rejects, and the whole column would be published as its failure.
    pub fn egress_models_for(
        &self,
        cores: &str,
        mock_port: u16,
        gw_dir: &std::path::Path,
    ) -> Result<std::collections::BTreeMap<String, String>, ManifestError> {
        self.egress_models
            .iter()
            .map(|(column, model)| {
                let resolved = self.substitute(model, cores, mock_port, gw_dir)?;
                Ok((column.clone(), resolved))
            })
            .collect()
    }

    /// The headers to send for one egress column: the manifest's always-on headers, then the ones
    /// that select this column.
    ///
    /// `authorization` is added by the caller, not here, because it is the same for every column and
    /// one gateway mints it at launch rather than declaring it.
    pub fn headers_for(
        &self,
        egress: &str,
        cores: &str,
        mock_port: u16,
        gw_dir: &std::path::Path,
    ) -> Result<Vec<(String, String)>, ManifestError> {
        let mut out = Vec::new();
        let lines = self
            .headers
            .iter()
            .chain(self.egress_headers.get(egress).into_iter().flatten());
        for line in lines {
            let resolved = self.substitute(line, cores, mock_port, gw_dir)?;
            // A manifest writes headers the way they appear on the wire, "Name: value", because that
            // is how they are read in the gateway's own docs and how they were declared in shell.
            // A line without a colon used to be dropped without a word, measuring the gateway
            // without a header its own manifest declared; it is refused instead.
            let Some((name, value)) = resolved.split_once(':') else {
                return Err(ManifestError::HeaderWithoutColon(line.clone()));
            };
            out.push((name.trim().to_string(), value.trim().to_string()));
        }
        Ok(out)
    }

    /// Render every declared config file into the gateway's directory.
    ///
    /// Returns the paths written, so a caller can publish them as the artifact's config record: the
    /// bytes a gateway booted with belong in the same artifact as the numbers they produced, which is
    /// what stops a chart being read against a config that was overwritten later.
    ///
    /// A template that refers to something the harness does not supply is an ERROR, not a passthrough.
    /// A gateway booting with a literal `{MOCK_PORT}` in its upstream URL fails in a way that looks
    /// like the gateway being broken.
    pub fn render_configs(
        &self,
        cores: &str,
        mock_port: u16,
        gw_dir: &std::path::Path,
    ) -> Result<Vec<(std::path::PathBuf, String)>, ConfigRenderError> {
        let mut written = Vec::new();
        for file in &self.config_files {
            let template_path = gw_dir.join(&file.template);
            let raw = std::fs::read_to_string(&template_path).map_err(|e| {
                ConfigRenderError::Unreadable {
                    path: template_path.clone(),
                    why: e.to_string(),
                }
            })?;
            let body = self
                .substitute(&raw, cores, mock_port, gw_dir)
                .map_err(|e| ConfigRenderError::Placeholder {
                    path: template_path.clone(),
                    why: e.to_string(),
                })?;
            let out_path = gw_dir.join(&file.output);
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| ConfigRenderError::Unwritable {
                    path: out_path.clone(),
                    why: e.to_string(),
                })?;
            }
            std::fs::write(&out_path, &body).map_err(|e| ConfigRenderError::Unwritable {
                path: out_path.clone(),
                why: e.to_string(),
            })?;
            written.push((out_path, body));
        }
        Ok(written)
    }

    /// The URL the harness drives this gateway on.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, self.path)
    }
}

/// A minimal, valid `Manifest` for tests across this crate (config_lint.rs, suite.rs, and this
/// module's own tests all built their own copy of this same field list; one adding a field meant
/// three edits agreeing by hand). Callers override only the fields their test cares about with
/// struct-update syntax (`Manifest { egress: vec![...], ..test_fixture() }`), so a new field is one
/// edit here, not one per call site.
#[cfg(test)]
pub(crate) fn test_fixture() -> Manifest {
    Manifest {
        name: "gw".into(),
        display: "GW".into(),
        lang: "Rust".into(),
        class: "AI gateway".into(),
        repo: "https://example.invalid/gw".into(),
        port: 8080,
        path: "/v1/chat/completions".into(),
        model: "m".into(),
        egress_models: Default::default(),
        auth: "dummy".into(),
        headers: vec![],
        runtime: Runtime::Docker {
            container: "gw-bench".into(),
            run_scope: None,
        },
        egress: vec!["openai".into()],
        matrix: vec![],
        matrix_note: String::new(),
        inbound_note: String::new(),
        untestable: vec![],
        untestable_note: String::new(),
        commands: vec![],
        cell_paths: Default::default(),
        config: vec![],
        launch: None,
        companions: vec![],
        suites: Default::default(),
        run_scope: None,
        config_files: vec![],
        constants: Default::default(),
        egress_headers: Default::default(),
    }
}

/// The identity the memory and CPU readers look `runtime` up by.
#[cfg(test)]
fn identity_a_reader_asks_for(runtime: &Runtime) -> String {
    use crate::rss::{root_pid_from, PidLookup, PidSource};

    struct Recorder(std::cell::RefCell<Vec<String>>);
    impl PidSource for Recorder {
        fn docker_pid(&self, container: &str) -> Option<u32> {
            self.0.borrow_mut().push(container.to_string());
            Some(4242)
        }
        fn matching_pid(&self, pattern: &str) -> PidLookup {
            self.0.borrow_mut().push(pattern.to_string());
            PidLookup::Found(4242)
        }
    }

    let asked = Recorder(std::cell::RefCell::new(Vec::new()));
    assert_eq!(
        root_pid_from(&asked, runtime),
        crate::Measurement::Measured(4242)
    );
    let asked = asked.0.into_inner();
    assert_eq!(asked.len(), 1, "one identity, asked for once: {asked:?}");
    asked.concat()
}

/// The value following `flag` in an argument list.
#[cfg(test)]
fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

#[cfg(test)]
mod tests {
    // The run refuses a header with no colon (`headers_for`), so `otb validate` has to report it first.
    #[test]
    fn a_header_line_without_a_colon_is_a_validate_problem() {
        let dir = std::env::temp_dir();
        let mut m = test_fixture();
        m.headers = vec!["x-api-key bench-token".to_string()];
        let found = m.problems(&dir);
        assert!(
            found
                .iter()
                .any(|p| p.contains("no colon") && p.contains("x-api-key")),
            "a colonless header must be reported, got: {found:?}"
        );

        // The wire-shaped form is fine, and so is a value that itself contains a colon (a URL).
        m.headers = vec![
            "x-api-key: bench-token".to_string(),
            "x-base-url: http://127.0.0.1:8000".to_string(),
        ];
        let found = m.problems(&dir);
        assert!(
            !found.iter().any(|p| p.contains("no colon")),
            "a properly formed header must not be reported, got: {found:?}"
        );

        // Judged after substitution, as the run judges it: here the colon comes from a constant.
        m.constants.insert("ROUTE".into(), "x-route: a".into());
        m.headers = vec!["{ROUTE}".to_string()];
        let found = m.problems(&dir);
        assert!(
            found.is_empty(),
            "a header the run accepts must not be reported, got: {found:?}"
        );
    }

    // A PLACEHOLDER THE LAUNCH WOULD REFUSE IS A VALIDATE PROBLEM, wherever it is declared: found on
    // the box instead, it costs the box.
    #[test]
    fn an_unknown_placeholder_in_env_args_headers_or_models_is_a_validate_problem() {
        let dir = std::env::temp_dir();
        let env = || vec![("K".to_string(), "{TYPO_ENV}".to_string())];
        let args = || vec!["--port={TYPO_ARG}".to_string()];
        for (label, launch) in [
            (
                "docker",
                LaunchDecl::Docker {
                    image: "x:1".into(),
                    env: env(),
                    args: args(),
                    mounts: vec![],
                },
            ),
            (
                "native",
                LaunchDecl::Native {
                    build: None,
                    binary: vec!["gw".into()],
                    args: args(),
                    env: env(),
                    env_unset: vec![],
                },
            ),
        ] {
            let m = Manifest {
                launch: Some(launch),
                headers: vec!["x-a: {TYPO_HEADER}".into()],
                egress_headers: [("openai".to_string(), vec!["x-b: {TYPO_COLUMN}".to_string()])]
                    .into_iter()
                    .collect(),
                egress_models: [("openai".to_string(), "{TYPO_MODEL}".to_string())]
                    .into_iter()
                    .collect(),
                ..docker_manifest()
            };
            let found = m.problems(&dir);
            for typo in [
                "TYPO_ENV",
                "TYPO_ARG",
                "TYPO_HEADER",
                "TYPO_COLUMN",
                "TYPO_MODEL",
            ] {
                assert_eq!(
                    found.iter().filter(|p| p.contains(typo)).count(),
                    1,
                    "{label}: {typo} must be reported once, got: {found:?}"
                );
            }
        }

        // The supplied names pass, or every real gateway would fail.
        let m = Manifest {
            launch: Some(LaunchDecl::Docker {
                image: "x:1".into(),
                env: vec![("N".into(), "{NCORE}".into())],
                args: vec!["{GW_DIR}/c.yaml".into(), "{GW_PORT}".into()],
                mounts: vec![],
            }),
            headers: vec!["x-key: {GW_AUTH}".into()],
            ..docker_manifest()
        };
        assert_eq!(m.problems(&dir), Vec::<String>::new());
    }

    // A KEY THAT NAMES NO CELL IS READ BY NOTHING: the cell is measured on the default route, or the
    // untestable one is probed and charged to the gateway, and the two fields use different separators.
    #[test]
    fn a_cell_or_column_name_that_matches_nothing_is_a_validate_problem() {
        let dir = std::env::temp_dir();
        let path = |cell: &str| Manifest {
            cell_paths: [(cell.to_string(), "/v1/x".to_string())]
                .into_iter()
                .collect(),
            ..docker_manifest()
        };
        let untestable = |cell: &str| Manifest {
            untestable: vec![cell.to_string()],
            ..docker_manifest()
        };
        let model = |column: &str| Manifest {
            egress_models: [(column.to_string(), "m".to_string())]
                .into_iter()
                .collect(),
            ..docker_manifest()
        };
        let egress = |column: &str| Manifest {
            egress: vec![column.to_string()],
            ..docker_manifest()
        };
        let headers = |column: &str| Manifest {
            egress_headers: [(column.to_string(), vec!["x-a: b".to_string()])]
                .into_iter()
                .collect(),
            ..docker_manifest()
        };
        for (field, m) in [
            ("cell_paths", path("openai/openai")),
            ("cell_paths", path("opnai>openai")),
            ("cell_paths", path("openai>ag-ui")),
            ("cell_paths", path("openai")),
            ("untestable", untestable("openai>bedrock")),
            ("untestable", untestable("openai/bedrok")),
            ("egress_models", model("opnai")),
            ("egress_models", model("ag-ui")),
            ("egress ", egress("opnai")),
            ("egress_headers", headers("ui-message-stream")),
        ] {
            let found = m.problems(&dir);
            assert_eq!(found.len(), 1, "{field}: {found:?}");
            assert!(found[0].starts_with(field), "{field}: {found:?}");
        }
        for m in [
            path("ag-ui>openai"),
            path("openai-responses>openai-responses"),
            untestable("ui-message-stream/bedrock"),
            model("openai-responses"),
            egress("bedrock"),
            headers("gemini"),
        ] {
            assert_eq!(m.problems(&dir), Vec::<String>::new());
        }
    }

    // ONE PIN, ONE CORE COUNT. taskset, `--cpuset-cpus` and the utilisation figure all read the full list
    // syntax, so `{NCORE}` and the thread counts must too: "0,1,2,3" used to pin four cores and tell the
    // gateway it had one.
    #[test]
    fn every_core_list_the_pin_accepts_is_counted_in_full() {
        let mut m = docker_manifest();
        m.launch = Some(LaunchDecl::Docker {
            image: "gw:1".into(),
            env: vec![("WORKERS".into(), "{NCORE}".into())],
            args: vec![],
            mounts: vec![],
        });
        for (cores, want) in [
            ("0-3", "4"),
            ("0,1,2,3", "4"),
            ("0-1,4-5", "4"),
            ("4-5,8", "3"),
            ("2", "1"),
            ("", "1"),
            ("not-a-list", "1"),
        ] {
            let spec = m
                .launch_spec(
                    cores,
                    8000,
                    std::path::Path::new("."),
                    Duration::from_secs(1),
                    Duration::from_secs(1),
                )
                .expect("this manifest declares a launch")
                .expect("and it resolves");
            let crate::launch::LaunchKind::Docker { env, .. } = &spec.kind else {
                panic!("a docker manifest launches a container: {spec:?}");
            };
            for name in ["WORKERS", "GOMAXPROCS", "RAYON_NUM_THREADS"] {
                assert_eq!(
                    env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()),
                    Some(want),
                    "{name} on cores {cores:?}"
                );
            }
        }
    }

    // THE BUILD DECIDES WHICH CANDIDATE EXISTS, and the spec is made before it runs. Without a second
    // look the launch kept the first name and reported the gateway as never ready.
    #[cfg(unix)]
    #[test]
    fn a_binary_the_build_produced_replaces_the_candidate_picked_before_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("otb-refresh-binary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let m = Manifest {
            runtime: Runtime::Native {
                proc_match: "target/release/gw".into(),
            },
            launch: Some(LaunchDecl::Native {
                build: Some("build.sh".into()),
                binary: vec!["first".into(), "second".into()],
                args: vec![],
                env: vec![],
                env_unset: vec![],
            }),
            ..docker_manifest()
        };
        let mut spec = m
            .launch_spec(
                "0-3",
                8000,
                &dir,
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .expect("this manifest declares a launch")
            .expect("and it resolves");
        let picked = |spec: &crate::launch::LaunchSpec| match &spec.kind {
            crate::launch::LaunchKind::Native { binary, .. } => binary.clone(),
            other => panic!("a native manifest launches a binary: {other:?}"),
        };
        let before = picked(&spec);

        let built = dir.join("second");
        std::fs::write(&built, "").expect("the build's output");
        std::fs::set_permissions(&built, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
        m.refresh_binary(&mut spec, &dir);
        let after = picked(&spec);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(before.ends_with("/first"), "{before}");
        assert!(after.ends_with("/second"), "{after}");
    }

    // TWO PLACES DECLARING THE HEADERS THAT PICK AN UPSTREAM ARE REFUSED: headers.json used to replace
    // the definition's wholesale, and the column it dropped was driven without its routing header.
    #[test]
    fn egress_headers_declared_twice_fail_the_load() {
        let dir = std::env::temp_dir().join(format!("otb-headers-twice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let write = |m: &Manifest, headers: &str| {
            std::fs::write(
                dir.join("definition.json"),
                serde_json::to_string(m).expect("serializes"),
            )
            .expect("write the definition");
            std::fs::write(dir.join("headers.json"), headers).expect("write headers.json");
        };
        let declared = Manifest {
            egress_headers: [("openai".to_string(), vec!["x-a: b".to_string()])]
                .into_iter()
                .collect(),
            ..docker_manifest()
        };
        write(&declared, r#"{"gemini":["x-a: c"]}"#);
        let both = Manifest::load(&dir);
        write(&declared, "{}");
        let definition_only = Manifest::load(&dir);
        write(&docker_manifest(), r#"{"gemini":["x-a: c"]}"#);
        let sidecar_only = Manifest::load(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            matches!(&both, Err(ManifestLoadError::Malformed { path, .. }) if path.ends_with("headers.json")),
            "{both:?}"
        );
        assert_eq!(
            definition_only.expect("one declaration").egress_headers,
            declared.egress_headers
        );
        assert!(sidecar_only
            .expect("one declaration")
            .egress_headers
            .contains_key("gemini"));
    }

    use super::*;
    use std::time::Duration;

    fn docker_manifest() -> Manifest {
        test_fixture()
    }

    // THE UNEARNED RED THIS PREVENTS. A cell path built from a declared constant reached the probe
    // as the literal `{NAME}` while the gateway's config template rendered the real route, so the
    // probe asked for a path made of our own template syntax, got a truthful 404, and the board
    // published a declared-capable pairing as one the gateway does not serve. Nesting is exercised
    // because the real case is a path constant that refers to a model constant.
    #[test]
    fn a_cell_path_resolves_its_placeholders_before_it_ever_reaches_a_probe() {
        let mut m = docker_manifest();
        m.constants
            .insert("BEDROCK_MODEL".into(), "vendor.model-v1:0".into());
        m.constants.insert(
            "MATRIX_PATH_BEDROCK".into(),
            "/model/{BEDROCK_MODEL}/converse".into(),
        );
        m.cell_paths
            .insert("bedrock>bedrock".into(), "{MATRIX_PATH_BEDROCK}".into());

        let got = m.cell_paths_for("0-3", 8000, std::path::Path::new("."));
        assert_eq!(
            got.get("bedrock>bedrock").map(String::as_str),
            Some("/model/vendor.model-v1:0/converse"),
            "a nested constant must be fully resolved, never passed through as template syntax"
        );
    }

    // THE SAME UNEARNED RED IN THE REQUEST BODY. A model name written as the constant it is declared in
    // went out as the literal `{NAME}`, the gateway answered 400, and the column was published as
    // failing. A name that cannot resolve has to stop the run rather than reach the wire.
    #[test]
    fn an_egress_model_resolves_its_constant_or_refuses() {
        let dir = std::path::Path::new(".");
        let mut m = docker_manifest();
        m.constants
            .insert("BEDROCK_MODEL".into(), "vendor.model-v1:0".into());
        m.egress_models
            .insert("bedrock".into(), "{BEDROCK_MODEL}".into());
        m.egress_models.insert("openai".into(), "plain".into());
        let got = m
            .egress_models_for("0-3", 8000, dir)
            .expect("a declared constant resolves");
        assert_eq!(
            got.get("bedrock").map(String::as_str),
            Some("vendor.model-v1:0")
        );
        assert_eq!(got.get("openai").map(String::as_str), Some("plain"));

        m.egress_models
            .insert("gemini".into(), "{NO_SUCH_CONSTANT}".into());
        assert!(matches!(
            m.egress_models_for("0-3", 8000, dir),
            Err(ManifestError::UnknownPlaceholder { ref name, .. }) if name == "NO_SUCH_CONSTANT"
        ));
    }

    // An unresolvable key is DROPPED, so `path_for` falls back to the dialect's standard path: a
    // wrong-but-honest probe of a real endpoint beats asking a gateway for `{TYPO}`.
    #[test]
    fn an_unresolvable_cell_path_is_dropped_rather_than_sent_half_substituted() {
        let mut m = docker_manifest();
        m.cell_paths.insert(
            "bedrock>bedrock".into(),
            "/model/{NO_SUCH_CONSTANT}/converse".into(),
        );
        assert!(m
            .cell_paths_for("0-3", 8000, std::path::Path::new("."))
            .is_empty());
    }

    // Axis order is `Dialect::ALL` both ways: row 0 = openai ingress, col 0 = openai egress.
    #[test]
    fn matrix_reads_row_ingress_col_egress_in_dialect_order() {
        let matrix = vec![
            "100000".to_string(), // openai ingress: only openai egress capable
            "000000".to_string(),
            "001000".to_string(), // anthropic ingress: only anthropic egress capable
            "000000".to_string(),
            "000000".to_string(),
            "000000".to_string(),
        ];
        assert_eq!(
            matrix_declared_capable(&matrix, "openai", "openai"),
            Some(true)
        );
        assert_eq!(
            matrix_declared_capable(&matrix, "openai", "anthropic"),
            Some(false)
        );
        assert_eq!(
            matrix_declared_capable(&matrix, "anthropic", "anthropic"),
            Some(true)
        );
        assert_eq!(
            matrix_declared_capable(&matrix, "gemini", "openai"),
            Some(false)
        );
    }

    // The rows after the sixth are the inbound-only dialects', and a six-row grid leaves them undeclared
    // rather than reading some other row for them.
    #[test]
    fn the_inbound_only_rows_follow_the_six_and_are_never_a_column() {
        let mut matrix = vec!["111111".to_string(); 6];
        assert_eq!(matrix_declared_capable(&matrix, "ag-ui", "openai"), None);
        matrix.push("100000".to_string());
        matrix.push("000001".to_string());
        assert_eq!(matrix_shape_problem(&matrix), None);
        for (ing, eg, want) in [
            ("ag-ui", "openai", Some(true)),
            ("ag-ui", "bedrock", Some(false)),
            ("ui-message-stream", "bedrock", Some(true)),
            ("ui-message-stream", "openai", Some(false)),
            ("bedrock", "openai", Some(true)),
            ("openai", "ag-ui", None),
        ] {
            assert_eq!(
                matrix_declared_capable(&matrix, ing, eg),
                want,
                "{ing}>{eg}"
            );
        }
        matrix.pop();
        assert!(matrix_shape_problem(&matrix).is_some_and(|w| w.contains("7 rows")));
    }

    #[test]
    fn an_inbound_declaration_must_name_both_dialects_and_nothing_else() {
        let rows = |json: &str| {
            serde_json::from_str::<InboundDeclaration>(json)
                .map_err(|e| e.to_string())
                .and_then(|d| d.rows())
        };
        assert_eq!(
            rows(r#"{"matrix":{"ui-message-stream":"000001","ag-ui":"100000"},"note":"n"}"#),
            Ok(vec!["100000".to_string(), "000001".to_string()])
        );
        for (json, needle) in [
            (
                r#"{"matrix":{"ag-ui":"100000"},"note":"n"}"#,
                "ui-message-stream",
            ),
            (
                r#"{"matrix":{"ag-ui":"1","ui-message-stream":"1","agui":"1"},"note":"n"}"#,
                "agui",
            ),
            (
                r#"{"matrix":{"ag-ui":"1","ui-message-stream":"1"}}"#,
                "note",
            ),
            (
                r#"{"matrix":{"ag-ui":"1","ui-message-stream":"1"},"note":"n","x":1}"#,
                "x",
            ),
        ] {
            let e = rows(json).expect_err("must be refused");
            assert!(e.contains(needle), "{json}: {e}");
        }
    }

    // Empty matrix means undeclared: every cell probes normally, unchanged from before this field
    // existed - a gateway that has not been researched yet must not be silently treated as
    // incapable of everything.
    #[test]
    fn an_empty_matrix_means_undeclared_not_incapable() {
        assert_eq!(matrix_declared_capable(&[], "openai", "openai"), None);
    }

    #[test]
    fn a_dialect_name_the_matrix_does_not_recognise_is_also_undeclared() {
        let matrix = vec!["1".repeat(6); 6];
        assert_eq!(
            matrix_declared_capable(&matrix, "not-a-real-dialect", "openai"),
            None
        );
    }

    #[test]
    fn untestable_cells_match_the_exact_ingress_egress_pair_only() {
        let untestable = vec!["openai/bedrock".to_string()];
        assert!(is_untestable_cell(&untestable, "openai", "bedrock"));
        assert!(
            !is_untestable_cell(&untestable, "bedrock", "openai"),
            "direction matters"
        );
        assert!(!is_untestable_cell(&untestable, "openai", "anthropic"));
    }

    // THE WHOLE POINT. The container that is started and the container the readers measure are named
    // from ONE declaration, run scope included, for the gateway and for each companion.
    #[test]
    fn every_reader_derives_from_one_identity() {
        let mut m = docker_manifest();
        m.launch = Some(LaunchDecl::Docker {
            image: "gw:1".into(),
            env: vec![],
            args: vec![],
            mounts: vec![],
        });
        m.scope_to_run("run-7");
        let spec = m
            .launch_spec(
                "0-3",
                8000,
                std::path::Path::new("."),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .expect("this manifest declares a launch")
            .expect("and it resolves");
        let started = crate::launch::build_invocation(&spec);
        assert_eq!(
            arg_after(&started.args, "--name"),
            Some("gw-bench-run-7"),
            "{:?}",
            started.args
        );
        assert_eq!(identity_a_reader_asks_for(&m.runtime), "gw-bench-run-7");
    }

    #[test]
    fn a_native_runtime_carries_a_process_match_not_a_container() {
        let m = Manifest {
            runtime: Runtime::Native {
                proc_match: "target/release/gw".into(),
            },
            ..docker_manifest()
        };
        assert!(!m.runtime.is_docker());
        assert_eq!(m.runtime.identity(), "target/release/gw");
    }

    // ---- run-scoped container identity ------------------------------------------------------------

    // THE DEFECT: a container's `--name` was the manifest's name alone, identical on every run of
    // this gateway on this box. Two overlapping runs then named ONE container, and the second run's
    // boot-retry `docker rm -f` deleted the first run's container mid-measurement.
    #[test]
    fn two_runs_of_one_gateway_cannot_name_the_same_container() {
        let declared = Runtime::Docker {
            container: "gw-bench".into(),
            run_scope: None,
        };
        let a = declared.scoped_to_run("20260729-101500-4242");
        let b = declared.scoped_to_run("20260729-101500-4243");
        assert_ne!(
            a.identity(),
            b.identity(),
            "two concurrent runs must not name the same container"
        );
        assert!(a.identity().starts_with("gw-bench-"), "{}", a.identity());
        // And teardown still finds its OWN: the stop path takes this same identity, and the declared
        // name stays available for the label a cross-run sweep filters on.
        assert_eq!(a.declared_identity(), "gw-bench");
        assert_eq!(a.run_scope(), Some("20260729-101500-4242"));
    }

    // A NATIVE IDENTITY IS UNCHANGED BY SCOPING: `proc_match` matches a command line the gateway
    // itself produces, and no run id appears in it. Scoping it would match nothing at all.
    #[test]
    fn scoping_a_native_identity_leaves_the_process_match_alone() {
        let rt = Runtime::Native {
            proc_match: "target/release/gw".into(),
        };
        assert_eq!(rt.scoped_to_run("run-1").identity(), "target/release/gw");
        assert_eq!(rt.scoped_to_run("run-1").run_scope(), None);
    }

    // A run id a container runtime would reject must not produce a name that cannot be launched.
    #[test]
    fn a_run_id_is_reduced_to_what_a_container_name_accepts() {
        let declared = Runtime::Docker {
            container: "gw".into(),
            run_scope: None,
        };
        assert_eq!(declared.scoped_to_run("a b/c:d").identity(), "gw-abcd");
        assert_eq!(
            declared.scoped_to_run("///").identity(),
            "gw",
            "a run id that survives as nothing leaves the name unscoped, never trailing a separator"
        );
    }

    // ---- a proc_match must name one process --------------------------------------------------------

    // THE DEFECT: matching is a SUBSTRING against every command line on the box, so a short or
    // generic pattern selects a crowd, and whichever member the stop path signals or the memory
    // reader sums is a coin toss published as this gateway's.
    #[test]
    fn an_indistinct_proc_match_is_refused_at_load_not_discovered_at_match_time() {
        for bad in ["gw", "node", "server", "sh", "otb-run"] {
            let m = Manifest {
                runtime: Runtime::Native {
                    proc_match: bad.into(),
                },
                ..docker_manifest()
            };
            assert!(
                matches!(m.validate(), Err(ManifestError::IndistinctProcMatch(_))),
                "{bad:?} must not validate: it matches command lines that are not this gateway"
            );
        }
    }

    #[test]
    fn a_binary_path_is_a_distinctive_enough_proc_match() {
        for good in [
            "target/release/aisix",
            "target/release/ai-gateway",
            "litellm-ai-gateway",
        ] {
            assert_eq!(proc_match_problem(good), None, "{good:?} was refused");
        }
    }

    // A runtime with no identity cannot be measured or stopped, so it must not validate.
    #[test]
    fn an_empty_runtime_identity_is_rejected() {
        let m = Manifest {
            runtime: Runtime::Docker {
                container: "  ".into(),
                run_scope: None,
            },
            ..docker_manifest()
        };
        assert_eq!(m.validate(), Err(ManifestError::Empty("runtime identity")));
    }

    #[test]
    fn required_fields_are_required() {
        for (mutate, field) in [
            (
                Box::new(|m: &mut Manifest| m.name.clear()) as Box<dyn Fn(&mut Manifest)>,
                "name",
            ),
            (Box::new(|m: &mut Manifest| m.display.clear()), "display"),
            (Box::new(|m: &mut Manifest| m.repo.clear()), "repo"),
            (Box::new(|m: &mut Manifest| m.path.clear()), "path"),
            (Box::new(|m: &mut Manifest| m.model.clear()), "model"),
        ] {
            let mut m = docker_manifest();
            mutate(&mut m);
            assert_eq!(
                m.validate(),
                Err(ManifestError::Empty(field)),
                "{field} must be required"
            );
        }
        let mut m = docker_manifest();
        m.port = 0;
        assert_eq!(m.validate(), Err(ManifestError::BadPort));
    }

    // Every declared setting must name which of the four necessities it satisfies. As shell this was
    // free text a lint grepped; here a setting cannot be constructed without one, and there is no
    // variant meaning "we wanted this feature on".
    #[test]
    fn a_config_setting_must_name_its_necessity() {
        let m = Manifest {
            config: vec![ConfigSetting {
                key: "listen.port".into(),
                reason: ConfigReason::RigBinding,
                note: "the rig pins the port".into(),
            }],
            ..docker_manifest()
        };
        assert!(m.validate().is_ok());
        assert_eq!(m.config[0].reason, ConfigReason::RigBinding);
    }

    // The shell manifests are one indirection deep: one gateway sets `SOME_MODEL=gpt-4o-mini` and
    // then `GW_MODEL="$SOME_MODEL"`. Extracting the reference instead of the value yields a field
    // that is non-empty, parses, and validates under every other rule, then goes out on the wire as a
    // model name. The corpus shipped exactly this.
    #[test]
    fn a_field_holding_an_unexpanded_shell_variable_is_rejected() {
        let m = Manifest {
            model: "$SOME_MODEL".into(),
            ..docker_manifest()
        };
        assert_eq!(
            m.validate(),
            Err(ManifestError::UnexpandedVariable {
                field: "model",
                raw: "$SOME_MODEL".into()
            })
        );
        assert!(
            !m.model.trim().is_empty(),
            "the point: it is non-empty, so the emptiness checks pass it"
        );

        // Every field a request or a launch is built from, not just the model.
        let m = Manifest {
            auth: "${GW_KEY}".into(),
            ..docker_manifest()
        };
        assert!(matches!(
            m.validate(),
            Err(ManifestError::UnexpandedVariable { field: "auth", .. })
        ));
        let m = Manifest {
            headers: vec!["x-api-key: $GW_AUTH".into()],
            ..docker_manifest()
        };
        assert!(matches!(
            m.validate(),
            Err(ManifestError::UnexpandedVariable {
                field: "headers",
                ..
            })
        ));
        let m = Manifest {
            runtime: Runtime::Docker {
                container: "$NAME-bench".into(),
                run_scope: None,
            },
            ..docker_manifest()
        };
        assert!(matches!(
            m.validate(),
            Err(ManifestError::UnexpandedVariable {
                field: "runtime identity",
                ..
            })
        ));

        // A clean manifest is untouched by the new rule.
        assert!(docker_manifest().validate().is_ok());
    }

    #[test]
    fn a_setting_with_no_key_cannot_ship() {
        let m = Manifest {
            config: vec![ConfigSetting {
                key: " ".into(),
                reason: ConfigReason::RequiredToBoot,
                note: String::new(),
            }],
            ..docker_manifest()
        };
        assert!(matches!(
            m.validate(),
            Err(ManifestError::ConfigWithoutReason(_))
        ));
    }

    #[test]
    fn round_trips_through_json_including_the_runtime_tag() {
        let m = docker_manifest();
        let js = serde_json::to_string(&m).unwrap();
        assert!(
            js.contains(r#""kind":"docker""#),
            "the runtime kind must be explicit on the wire: {js}"
        );
        let back: Manifest = serde_json::from_str(&js).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn the_url_is_built_from_the_declared_port_and_path() {
        assert_eq!(
            docker_manifest().url(),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
    }

    // EVERY GATEWAY IS TOLD ITS CORE COUNT, BY THE HARNESS, THE SAME WAY.
    //
    // A cpuset restricts which cores a process may use; it does not change what a runtime believes
    // is available. A runtime that reads the machine's online CPU count sizes its thread pools for a
    // sixteen core box while confined to four, contends with itself, and publishes a number that
    // describes a configuration nobody would deploy.
    //
    // It is the harness that decides the core count, so it is the harness that states it,
    // identically, everywhere, rather than leaving it to each gateway's own env, where a dropped
    // setting still lets the gateway boot with nothing to signal the mistake.
    #[test]
    fn every_launched_gateway_is_told_how_many_cores_it_was_pinned_to() {
        // Both launch kinds, because a native entrant is pinned with taskset rather than a cpuset
        // and needs telling just as much.
        let mut container = docker_manifest();
        container.launch = Some(LaunchDecl::Docker {
            image: "gw:1".into(),
            env: vec![("GOMAXPROCS".into(), "64".into())],
            args: vec![],
            mounts: vec![],
        });
        let mut native = docker_manifest();
        native.runtime = Runtime::Native {
            proc_match: "gw".into(),
        };
        native.launch = Some(LaunchDecl::Native {
            build: None,
            binary: vec!["gw".into()],
            args: vec![],
            env: vec![],
            env_unset: vec![],
        });
        for (label, m) in [("container", container), ("native", native)] {
            let dir = std::path::Path::new(".");
            let spec = m
                .launch_spec(
                    "0-3",
                    8000,
                    dir,
                    Duration::from_secs(1),
                    Duration::from_secs(1),
                )
                .expect("this manifest declares a launch")
                .expect("and it resolves");
            let env = match &spec.kind {
                crate::launch::LaunchKind::Docker { env, .. } => env,
                crate::launch::LaunchKind::Native { env, .. } => env,
            };
            let got = |k: &str| {
                env.iter()
                    .rev()
                    .find(|(n, _)| n == k)
                    .map(|(_, v)| v.as_str())
            };
            // "0-3" is four cores, and that is what the runtime must be told, not the host's count.
            // Read the LAST assignment for each name: the harness appends its values after the
            // gateway's, so a gateway that sets its own GOMAXPROCS cannot escape the pinning.
            assert_eq!(got("GOMAXPROCS"), Some("4"), "{label}: GOMAXPROCS");
            assert_eq!(got("UV_THREADPOOL_SIZE"), Some("4"), "{label}: node pool");
            assert_eq!(got("RAYON_NUM_THREADS"), Some("4"), "{label}: rayon");
            assert_eq!(got("OMP_NUM_THREADS"), Some("4"), "{label}: openmp");
        }
    }

    // A MANIFEST THAT RESTATES A HEADER THE RIG ALREADY SENDS IS DISCLOSED, NOT SILENT.
    //
    // Ledger RIG-12's remainder. `run::headers_for` composed the dialect's credential header and
    // then appended the manifest's verbatim, so a manifest declaring `Authorization` put two on one
    // request and HTTP does not define which a server honours. The wire is resolved there (the rig's
    // copy wins); the collision is named here, so a precedence rule nobody is told about is not the
    // same silence as the ambiguity it replaced.
    #[test]
    fn a_manifest_restating_a_header_the_rig_owns_is_reported() {
        let m = Manifest {
            headers: vec!["Authorization: Bearer {GW_AUTH}".into()],
            ..docker_manifest()
        };
        let found = m.rig_owned_headers_declared();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("authorization") && found[0].contains("headers"),
            "the report must name the header and where it was declared: {found:?}"
        );
        // Reported case-insensitively, because HTTP header names are: the manifest above spells it
        // with a capital A, and `found[0]` is the lowercased name.

        // Every dialect's, not just the ones this gateway wires up: a header in `headers` is sent on
        // every ingress dialect the gateway is probed in.
        for name in ["x-api-key", "x-goog-api-key", "anthropic-version"] {
            let m = Manifest {
                egress_headers: [("openai".to_string(), vec![format!("{name}: whatever")])]
                    .into_iter()
                    .collect(),
                ..docker_manifest()
            };
            assert_eq!(
                m.rig_owned_headers_declared().len(),
                1,
                "{name} is a header the rig sends itself"
            );
        }

        // A routing header the harness never sends is the normal case and must stay silent.
        let m = Manifest {
            headers: vec!["x-llm-provider: anthropic".into()],
            egress_headers: [(
                "openai".to_string(),
                vec!["x-portkey-custom-host: http://127.0.0.1:{MOCK_PORT}/v1".into()],
            )]
            .into_iter()
            .collect(),
            ..docker_manifest()
        };
        assert!(m.rig_owned_headers_declared().is_empty());
    }

    /* A MALFORMED MATRIX IS REFUSED, NOT READ AS DECLARED ZEROS. `matrix_declared_capable` reads every
    byte other than '1' as a declared '0', and a '0' cell is never probed and publishes
    `not_configurable` - so "1x1111" or a five-character row silently erased cells. */
    #[test]
    fn a_matrix_that_is_not_the_documented_grid_is_refused() {
        let with = |matrix: Vec<String>| Manifest {
            matrix,
            ..docker_manifest()
        };
        assert!(with(vec![]).validate().is_ok(), "empty is undeclared");
        assert!(with(vec!["101010".to_string(); 6]).validate().is_ok());
        let mut typo = vec!["111111".to_string(); 6];
        typo[2] = "11x111".to_string();
        for bad in [
            typo,
            vec!["111111".to_string(); 5],
            vec!["11111".to_string(); 6],
            vec!["1111111".to_string(); 6],
        ] {
            assert!(
                matches!(
                    with(bad.clone()).validate(),
                    Err(ManifestError::BadMatrix(_))
                ),
                "{bad:?} must be refused"
            );
        }
    }

    /* A HEADER WITH NO COLON STOPS THE RUN. `headers_for` dropped it without a word, so the gateway was
    measured without a header its manifest declared and published as serving nothing. */
    #[test]
    fn a_header_without_a_colon_is_refused_at_resolution() {
        let m = Manifest {
            headers: vec!["x-api-key bench-token".to_string()],
            ..docker_manifest()
        };
        assert!(matches!(
            m.headers_for("", "0-3", 9000, std::path::Path::new("/tmp")),
            Err(ManifestError::HeaderWithoutColon(_))
        ));
    }

    /// Per-egress headers, per-cell paths and per-egress models reach the wire like `headers`, so an
    /// unexpanded shell reference in them is refused the same way.
    #[test]
    fn an_unexpanded_variable_in_egress_headers_cell_paths_or_models_is_rejected() {
        let m = Manifest {
            egress_models: [("openai".to_string(), "$SOME_MODEL".to_string())]
                .into_iter()
                .collect(),
            ..docker_manifest()
        };
        assert!(matches!(
            m.validate(),
            Err(ManifestError::UnexpandedVariable {
                field: "egress_models",
                ..
            })
        ));
        let m = Manifest {
            egress_headers: [("openai".to_string(), vec!["x-key: $KEY".to_string()])]
                .into_iter()
                .collect(),
            ..docker_manifest()
        };
        assert!(matches!(
            m.validate(),
            Err(ManifestError::UnexpandedVariable {
                field: "egress_headers",
                ..
            })
        ));
        let m = Manifest {
            cell_paths: [("openai>openai".to_string(), "/v1/$P".to_string())]
                .into_iter()
                .collect(),
            ..docker_manifest()
        };
        assert!(matches!(
            m.validate(),
            Err(ManifestError::UnexpandedVariable {
                field: "cell_paths",
                ..
            })
        ));
    }

    /* AN ENV FILE LINE THAT SETS NOTHING IS REFUSED, and so is one whose declaration could not land.
    `parse_env` skipped a line that was neither NAME=value nor -NAME (and took `export FOO=bar` as a
    variable named "export FOO"); `apply_env` dropped -NAME on a docker launch, the whole file with no
    launch, and replaced env already declared in definition.json. Each was a variable the gateway's own
    directory says it runs with, silently absent. */
    #[test]
    fn an_env_sidecar_line_that_cannot_land_fails_the_load() {
        assert!(parse_env("A=1\n# c\n\n-B\n").is_ok());
        assert_eq!(
            parse_env("A=\"q\"\n").expect("parses").0,
            vec![("A".to_string(), "\"q\"".to_string())],
            "values are verbatim, as docker --env-file takes them"
        );
        for bad in [
            "JUSTANAME",
            "export FOO=bar",
            "=v",
            "-",
            "- two words",
            "-FOO=1",
        ] {
            assert!(parse_env(bad).is_err(), "{bad:?} must be refused");
        }

        let docker = || Manifest {
            launch: Some(LaunchDecl::Docker {
                image: "x:1".into(),
                env: vec![],
                args: vec![],
                mounts: vec![],
            }),
            ..docker_manifest()
        };
        assert!(docker()
            .apply_env(vec![("A".into(), "1".into())], vec![])
            .is_ok());
        assert!(
            docker().apply_env(vec![], vec!["B".into()]).is_err(),
            "a removal a container cannot honour"
        );
        let mut declared = docker();
        if let Some(LaunchDecl::Docker { env, .. }) = declared.launch.as_mut() {
            env.push(("X".into(), "1".into()));
        }
        assert!(
            declared
                .apply_env(vec![("A".into(), "1".into())], vec![])
                .is_err(),
            "two places declaring the environment"
        );
        let mut no_launch = Manifest {
            launch: None,
            ..docker_manifest()
        };
        assert!(no_launch.apply_env(vec![], vec![]).is_ok());
        assert!(no_launch
            .apply_env(vec![("A".into(), "1".into())], vec![])
            .is_err());
    }

    /// The nested launch/config declarations refuse unknown keys like `Manifest` and `Runtime` do.
    #[test]
    fn a_config_lint_warning_is_not_a_validate_problem() {
        let dir = std::env::temp_dir().join(format!("otb-lint-warn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let m = Manifest {
            config: vec![ConfigSetting {
                key: "base_url".into(),
                reason: ConfigReason::UpstreamToMock,
                note: String::new(),
            }],
            launch: None,
            ..docker_manifest()
        };
        let problems = m.problems(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            problems.iter().all(|p| !p.contains("base_url")),
            "a blank note is a warning `otb run` proceeds past, so validate must not refuse it: \
             {problems:?}"
        );
    }

    #[test]
    fn an_unknown_key_inside_a_launch_or_config_declaration_is_refused() {
        for bad in [
            r#"{"kind":"docker","image":"x:1","enviroment":[]}"#,
            r#"{"kind":"native","binary":["b"],"img":"x"}"#,
        ] {
            assert!(serde_json::from_str::<LaunchDecl>(bad).is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<MountDecl>(
            r#"{"host_path":"a","container_path":"/a","readonly":true}"#
        )
        .is_err());
        assert!(
            serde_json::from_str::<ConfigFile>(r#"{"template":"a","output":"b","x":1}"#).is_err()
        );
        assert!(serde_json::from_str::<ConfigSetting>(
            r#"{"key":"k","reason":"rig_binding","nte":"typo"}"#
        )
        .is_err());
    }
}

#[cfg(test)]
mod real_field_tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Every manifest in the real field, read from the gateways' own directories.
    ///
    /// DISCOVERED, not listed. A single file naming all of them would be a hand-maintained roster.
    /// Reading the directory means adding a gateway is dropping in a directory, and nothing else in
    /// the engine learns its name.
    ///
    /// A schema that only represents an invented example proves nothing: if the types cannot
    /// describe every entrant as it actually is, the schema is wrong and no amount of
    /// internal consistency would say so.
    fn field() -> BTreeMap<String, Manifest> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../gateways");
        let mut out = BTreeMap::new();
        for entry in std::fs::read_dir(&root)
            .expect("the gateways directory must exist")
            .flatten()
        {
            let def = entry.path().join("definition.json");
            if !def.is_file() {
                continue;
            }
            let m = Manifest::load(&entry.path()).unwrap_or_else(|e| panic!("{e}"));
            out.insert(m.name.clone(), m);
        }
        assert!(!out.is_empty(), "no gateways/*/definition.json found");
        out
    }

    // EVERY ENTRANT DECLARES BOTH INBOUND-ONLY ROWS, WITH A REASON. Without the declaration the cells
    // would be probed, and a gateway's front-door auth answer on a route it never offered would be
    // published as a failed translation.
    #[test]
    fn every_gateway_declares_its_inbound_only_rows_with_a_reason() {
        for (name, m) in &field() {
            assert_eq!(m.matrix.len(), 8, "{name} has no inbound.json");
            assert_eq!(matrix_shape_problem(&m.matrix), None, "{name}");
            assert!(!m.inbound_note.trim().is_empty(), "{name} gives no reason");
        }
    }

    // ENGINE v1.2: the gateways that pin a cloud host carry no hand-written untestable list any more.
    // Their pinned upstreams are declared, configured and probed like every other cell; the
    // catch-all DNS and the mock's TLS listener are what make them reachable.
    #[test]
    fn the_cloud_pinned_gateways_declare_their_cells_instead_of_listing_them_untestable() {
        let f = field();
        for (gw, cells) in [(
            "bifrost",
            vec![
                ("openai", "bedrock"),
                ("openai-responses", "bedrock"),
                ("anthropic", "bedrock"),
                ("gemini", "bedrock"),
                ("cohere", "bedrock"),
                ("bedrock", "bedrock"),
            ],
        )] {
            let m = f.get(gw).unwrap_or_else(|| panic!("{gw} is in the field"));
            assert!(
                m.untestable.is_empty(),
                "{gw} still lists untestable cells: {:?}",
                m.untestable
            );
            assert!(
                m.untestable_note.is_empty(),
                "{gw} keeps an untestable note"
            );
            for (ing, eg) in cells {
                assert_eq!(
                    m.declared_capable(ing, eg),
                    Some(true),
                    "{gw} {ing}>{eg} is declared"
                );
                assert!(!m.is_untestable_cell(ing, eg), "{gw} {ing}>{eg} is probed");
                assert!(
                    m.egress.iter().any(|e| e == eg),
                    "{gw} configures egress {eg}"
                );
                assert!(
                    m.egress_models.contains_key(eg),
                    "{gw} names a model for {eg}"
                );
            }
            assert!(
                m.problems(
                    &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../gateways")
                        .join(gw)
                )
                .is_empty(),
                "{gw} validates"
            );
        }
    }

    #[test]
    fn every_real_manifest_parses_and_validates() {
        let f = field();
        assert!(
            f.len() >= 13,
            "the whole field should be represented, got {}",
            f.len()
        );
        for (name, m) in &f {
            assert!(
                m.validate().is_ok(),
                "{name} must validate: {:?}",
                m.validate()
            );
            assert_eq!(&m.name, name, "the key and the declared name must agree");
        }
    }

    /// For every real entrant and companion, the readers look up exactly what this run started: the
    /// run-scoped `--name` of a container, the declared process match of a native gateway.
    #[test]
    fn no_manifest_can_name_two_different_things_to_measure() {
        use std::time::Duration;
        let dir = std::path::Path::new("/gw");
        for (name, m) in &field() {
            let mut m = m.clone();
            m.scope_to_run("run-7");
            let spec = m
                .launch_spec(
                    "0-3",
                    8000,
                    dir,
                    Duration::from_secs(1),
                    Duration::from_secs(1),
                )
                .and_then(Result::ok)
                .unwrap_or_else(|| panic!("{name} must build a spec"));
            let asked = identity_a_reader_asks_for(&m.runtime);
            match &m.runtime {
                Runtime::Docker { container, .. } => {
                    assert_eq!(asked, format!("{container}-run-7"), "{name}");
                    let started = crate::launch::build_invocation(&spec);
                    assert_eq!(
                        arg_after(&started.args, "--name"),
                        Some(asked.as_str()),
                        "{name}"
                    );
                }
                Runtime::Native { proc_match } => assert_eq!(&asked, proc_match, "{name}"),
            }

            let companions = m
                .companion_specs("0-3", 8000, dir)
                .unwrap_or_else(|e| panic!("{name} companion_specs failed: {e}"));
            for (spec, runtime) in companions.iter().zip(m.companion_runtimes()) {
                let started = crate::launch::build_companion_invocation(spec);
                assert_eq!(
                    arg_after(&started.args, "--name"),
                    Some(identity_a_reader_asks_for(&runtime).as_str()),
                    "{name} companion {}",
                    spec.name
                );
            }
        }
    }

    /// Every container manifest can produce a real invocation: this walks the real corpus and
    /// builds the actual docker command line for each one.
    #[test]
    fn every_container_manifest_produces_a_launchable_invocation() {
        use std::time::Duration;
        let mut launchable = 0;
        for (name, m) in &field() {
            let spec = m
                .launch_spec(
                    "0-3",
                    8000,
                    std::path::Path::new("/gw"),
                    Duration::from_secs(1),
                    Duration::from_secs(1),
                )
                .unwrap_or_else(|| panic!("{name} must declare how it is launched"))
                .unwrap_or_else(|e| panic!("{name} must produce a launchable spec: {e}"));
            assert!(spec.validate().is_ok(), "{name}: {:?}", spec.validate());

            let inv = crate::launch::build_invocation(&spec);
            // A container is started by the container runtime; a source-built entrant is started
            // pinned, directly. Both must be launchable.
            let expected = if m.runtime.is_docker() {
                "docker"
            } else {
                "taskset"
            };
            assert_eq!(inv.program, expected, "{name}");
            if !m.runtime.is_docker() {
                launchable += 1;
                continue;
            }
            // The container name comes from runtime.identity(), NOT from the launch block, so the
            // thing started, the thing measured and the thing stopped cannot be three containers.
            assert!(
                inv.args
                    .windows(2)
                    .any(|w| w == ["--name".to_string(), m.runtime.identity().to_string()]),
                "{name} must launch under its declared identity: {:?}",
                inv.args
            );
            assert!(
                inv.args
                    .windows(2)
                    .any(|w| w == ["--cpuset-cpus".to_string(), "0-3".to_string()]),
                "{name} must be pinned: {:?}",
                inv.args
            );
            // A mount is resolved against the gateway's own directory: an absolute path in a manifest
            // only works on the machine it was written on.
            for a in &inv.args {
                assert!(
                    !a.contains("$GW_DIR"),
                    "{name} left an unexpanded shell path: {a}"
                );
                assert!(
                    !a.contains('{') || !a.contains('}'),
                    "{name} left an unresolved placeholder: {a}"
                );
            }
            // Any declared companion must also build a valid invocation pinned strictly to the
            // gateway's own core set ("0-3") on host networking with no unresolved placeholders.
            let companions = m
                .companion_specs("0-3", 8000, std::path::Path::new("/gw"))
                .unwrap_or_else(|e| panic!("{name} companion_specs failed: {e}"));
            for comp in &companions {
                assert!(
                    comp.validate().is_ok(),
                    "{name} companion {}: {:?}",
                    comp.name,
                    comp.validate()
                );
                let cinv = crate::launch::build_companion_invocation(comp);
                assert_eq!(cinv.program, "docker", "{name} companion {}", comp.name);
                assert!(
                    cinv.args
                        .windows(2)
                        .any(|w| w == ["--cpuset-cpus".to_string(), "0-3".to_string()]),
                    "{name} companion {} must be pinned strictly to gateway cores: {:?}",
                    comp.name,
                    cinv.args
                );
                assert!(
                    cinv.args
                        .windows(2)
                        .any(|w| w == ["--network".to_string(), "host".to_string()]),
                    "{name} companion {} must use host networking: {:?}",
                    comp.name,
                    cinv.args
                );
                for a in &cinv.args {
                    assert!(
                        !a.contains('{') || !a.contains('}'),
                        "{name} companion {} left an unresolved placeholder: {a}",
                        comp.name
                    );
                }
            }
            launchable += 1;
        }
        // EVERY discovered entrant, not a literal count. A frozen number here fails the moment the
        // field changes size, which is the same defect `gateways/README.md` records against the old
        // "n/13" footer: the field is DISCOVERED from gateways/*/, so what this asserts is that the
        // walk above reached all of them, not that there are some particular number of them.
        assert_eq!(
            launchable,
            field().len(),
            "every entrant must be launchable, got {launchable} of {}",
            field().len()
        );
    }

    /// PLANO'S TWO BOOT FAILURES, LOCKED SO A BOX IS NEVER SPENT ON THEM AGAIN.
    ///
    /// Both cost a launched EC2 box and produced no measurement, and both are visible in the files
    /// alone - no gateway needs to be started to see them. A config a gateway refuses at boot is
    /// indistinguishable, from the orchestrator's side, from a gateway that is merely slow to come
    /// up: the box waits out its readiness attempts and is torn down INCOMPLETE.
    ///
    /// 1. `provider_interface` beside a model prefix Plano already knows. config_generator.py:445
    ///    rejects the pair (`provider in SUPPORTED_PROVIDERS and provider_interface is not None`)
    ///    and the container exits. The error text says "Please provide provider interface as part of
    ///    model name", which reads as the opposite of the rule it enforces, so this is worth
    ///    asserting rather than trusting a future reader to re-derive.
    /// 2. Listener port 10000. Plano always renders its prompt-gateway listener there, so an LLM
    ///    listener on 10000 double-binds and envoy exits with "'egress_traffic' has duplicate
    ///    address '0.0.0.0:10000'".
    #[test]
    fn planos_config_cannot_regress_to_the_two_forms_it_refuses_to_boot_with() {
        let f = field();
        let Some(m) = f.get("plano") else { return };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../gateways/plano");

        assert_ne!(
            m.port, 10000,
            "plano's listener port must not be 10000: plano renders its own prompt-gateway listener \
             there, and envoy exits at boot with a duplicate-address error rather than serving"
        );

        for cf in &m.config_files {
            let tmpl = std::fs::read_to_string(dir.join(&cf.template))
                .unwrap_or_else(|e| panic!("plano template {} must be readable: {e}", cf.template));
            for (i, line) in tmpl.lines().enumerate() {
                let code = line.split('#').next().unwrap_or("");
                assert!(
                    !code.contains("provider_interface"),
                    "plano's {} line {} sets provider_interface ({:?}); its model prefixes are \
                     providers plano already knows, and setting both makes config generation exit \
                     and takes the container down with it",
                    cf.template,
                    i + 1,
                    code.trim()
                );
            }
        }
    }

    /// A GATEWAY MAY ONLY CLAIM A CELL WHOSE EGRESS DIALECT IT HAS A MODEL FOR.
    ///
    /// The matrix is what the board publishes as capability, and a claimed cell is measured: this
    /// harness infers the upstream dialect from the request PATH, so a gateway that routes without
    /// translating still answers 200 and the cell scores served. That is how plano's openai>anthropic
    /// cell was about to publish a green for a request it forwarded in the OpenAI shape.
    ///
    /// Path-inference is not something a unit test can check - it needs a live upstream. What CAN be
    /// checked is the cheaper half: a claimed egress column must at least name a model to drive it
    /// with. A column claimed with no model behind it is a claim nobody chose deliberately.
    #[test]
    fn no_gateway_claims_an_egress_column_it_has_no_model_for() {
        use crate::ingress::Dialect;
        for (name, m) in &field() {
            // A manifest that names no models at all leaves model selection to the harness default;
            // this asserts against the mixed case, where SOME columns are named and a claimed one
            // is not - that is the drift a hand-edited matrix produces.
            if m.egress_models.is_empty() {
                continue;
            }
            for row in &m.matrix {
                for (col, ch) in row.chars().enumerate() {
                    if ch != '1' {
                        continue;
                    }
                    let egress = Dialect::ALL[col].as_str();
                    assert!(
                        m.egress_models.contains_key(egress),
                        "{name} claims an egress column it cannot drive: the matrix asserts a \
                         {egress} upstream cell, but egress_models names no {egress} model, so the \
                         cell would be measured with whatever model the default picks"
                    );
                }
            }
        }
    }

    /// The Go runtime's thread count is set from the size of the pinned core range. A literal there
    /// would run the gateway at the host's core count inside a four-core cpuset, which is not a
    /// detail: the core split IS the comparability basis of every number on the board.
    #[test]
    fn the_core_count_placeholder_resolves_to_the_pinned_range_not_the_host() {
        use std::time::Duration;
        let f = field();
        let with_ncore: Vec<_> = f
            .iter()
            .filter(|(_, m)| {
                m.launch.as_ref().is_some_and(|l| match l {
                    LaunchDecl::Docker { env, .. } | LaunchDecl::Native { env, .. } => {
                        env.iter().any(|(_, v)| v.contains("{NCORE}"))
                    }
                })
            })
            .collect();
        assert!(
            !with_ncore.is_empty(),
            "some entrants set their thread count from the core pin"
        );

        for (name, m) in with_ncore {
            let Some(
                LaunchDecl::Docker { env: declared, .. } | LaunchDecl::Native { env: declared, .. },
            ) = &m.launch
            else {
                panic!("{name} was selected for its launch env");
            };
            for (cores, expected) in [("0-3", "4"), ("4-9", "6"), ("2", "1"), ("0-1,4-5", "4")] {
                let spec = m
                    .launch_spec(
                        cores,
                        8000,
                        std::path::Path::new("/gw"),
                        Duration::from_secs(1),
                        Duration::from_secs(1),
                    )
                    .and_then(Result::ok)
                    .unwrap_or_else(|| panic!("{name} must build a spec"));
                // Containers and native processes alike: the pin applies to whatever is launched.
                let (crate::launch::LaunchKind::Docker { env, .. }
                | crate::launch::LaunchKind::Native { env, .. }) = &spec.kind;
                let got = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
                // Every {NCORE} placeholder declared by the entrant resolves to the pinned core count.
                for (key, template) in declared.iter().filter(|(_, v)| v.contains("{NCORE}")) {
                    assert_eq!(
                        got(key),
                        Some(template.replace("{NCORE}", expected).as_str()),
                        "{name} on cores {cores}: {key}"
                    );
                }
            }
        }
    }

    /// THE THIRTY-SIX CELL DEFECT, as a test.
    ///
    /// One entrant's config loader claims every environment variable sharing its prefix and feeds it
    /// to a deny-unknown-fields deserializer, so the harness's OWN documented override variables kill
    /// config load before the port binds. The binary is backgrounded, so the launch still reports
    /// success and the only symptom is "port not listening" on every attempt of every column.
    ///
    /// An env block can only ADD, and a spawned process inherits its parent's environment, so this
    /// has to be expressible as a removal or the class cannot be prevented at all.
    #[test]
    fn a_native_entrant_can_require_that_a_variable_is_absent_not_merely_unset_by_us() {
        use std::time::Duration;
        let f = field();
        let mut scrubbing: Vec<(String, Manifest)> = f
            .iter()
            .filter(|(_, m)| {
                m.launch.as_ref().is_some_and(
                    |l| matches!(l, LaunchDecl::Native { env_unset, .. } if !env_unset.is_empty()),
                )
            })
            .map(|(n, m)| (n.clone(), m.clone()))
            .collect();
        // Also exercise a synthetic native entrant declaring env_unset so this contract stays
        // verified even when no current gateway in gateways/ needs env_unset.
        let mut synthetic = f.values().next().cloned().expect("at least one entrant");
        synthetic.launch = Some(LaunchDecl::Native {
            build: None,
            binary: vec!["/bin/true".into()],
            env: vec![("KEEP_ME".into(), "1".into())],
            env_unset: vec!["SCRUB_ME".into()],
            args: vec![],
        });
        scrubbing.push(("synthetic".into(), synthetic));

        for (name, m) in &scrubbing {
            let spec = m
                .launch_spec(
                    "0-3",
                    8000,
                    std::path::Path::new("/gw"),
                    Duration::from_secs(1),
                    Duration::from_secs(1),
                )
                .and_then(Result::ok)
                .unwrap_or_else(|| panic!("{name} must build a spec"));
            let inv = crate::launch::build_invocation(&spec);
            assert!(
                !inv.env_unset.is_empty(),
                "{name} declares variables that must not reach it, and the invocation must carry that removal: {inv:?}"
            );
            // The removals must not merely be set to empty: an empty value is still a present
            // variable, and a loader that rejects unknown KEYS does not care what the value is.
            for removed in &inv.env_unset {
                assert!(
                    !inv.env.iter().any(|(k, _)| k == removed),
                    "{name} both sets and removes {removed}; setting it to anything still leaves it present"
                );
            }
        }
    }

    /// A doubled brace is a literal one, BOTH ways round: handling only the opening half breaks a
    /// YAML `error_map: {}`, rendering it as `{}}`, which the gateway refuses to boot on.
    /// A VALIDATOR THAT ONLY EVER SAYS OK HAS NOT BEEN SHOWN TO WORK.
    ///
    /// All the real entrants pass, which is the outcome that proves nothing on its own. Each
    /// mistake below is one that otherwise surfaces as a container which starts and immediately
    /// dies - indistinguishable, from the outside, from the gateway being broken.
    #[test]
    fn every_setup_mistake_the_validator_exists_for_is_actually_reported() {
        let dir = std::env::temp_dir().join(format!("otb-validate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        std::fs::write(dir.join("typo.tmpl"), "port: {NOT_A_REAL_THING}\n")
            .expect("write template");

        let mut m = field()
            .values()
            .find(|m| m.runtime.is_docker())
            .cloned()
            .expect("an entrant");
        m.config_files = vec![
            ConfigFile {
                template: "missing.tmpl".into(),
                output: "a.yaml".into(),
            },
            ConfigFile {
                template: "typo.tmpl".into(),
                output: "b.yaml".into(),
            },
        ];
        m.launch = Some(LaunchDecl::Docker {
            image: "x:1".into(),
            env: vec![],
            args: vec![],
            mounts: vec![MountDecl {
                host_path: "never-rendered.yaml".into(),
                container_path: "/c.yaml".into(),
                read_only: true,
            }],
        });
        m.egress_headers = [("notadialect".to_string(), vec!["x-a: b".to_string()])]
            .into_iter()
            .collect();

        let problems = m.problems(&dir);
        let joined = problems.join("\n");

        assert!(
            joined.contains("missing.tmpl"),
            "a declared template that is absent must be reported: {joined}"
        );
        assert!(
            joined.contains("NOT_A_REAL_THING"),
            "a placeholder the harness cannot supply must be reported: {joined}"
        );
        assert!(
            joined.contains("never-rendered.yaml"),
            "a mount nothing renders must be reported - this is the one that costs the most to diagnose, because the container just exits: {joined}"
        );
        assert!(
            joined.contains("notadialect"),
            "a header keyed by a dialect we do not speak must be reported: {joined}"
        );

        // The message has to tell a maintainer what to DO, not just that something is wrong.
        assert!(
            joined.contains("MOCK_PORT"),
            "the placeholder error must list what IS available: {joined}"
        );

        // A correct gateway stays quiet, or the validator is noise and gets ignored.
        // Entrants with a prefetch.sh (e.g. plano) materialize their mounted files via Docker on
        // the host before `otb validate` runs (covered by verify.yml's gateways job).
        for (name, real) in &field() {
            let gw_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../gateways")
                .join(name);
            // A prefetch.sh produces files the manifest mounts, on the box and before validation, so
            // in a bare checkout a mount it would have made is the one problem that is not one.
            let prefetches = gw_dir.join("prefetch.sh").is_file();
            let problems: Vec<String> = real
                .problems(&gw_dir)
                .into_iter()
                .filter(|p| !(prefetches && p.starts_with("launch mounts")))
                .collect();
            assert!(
                problems.is_empty(),
                "{name} is a real entrant and must validate clean: {problems:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_literal_brace_survives_the_render_intact() {
        let m = field().values().next().cloned().expect("an entrant");
        let dir = std::path::Path::new("/gw");
        let go = |t: &str| m.substitute(t, "0-3", 8000, dir).expect("renders");

        assert_eq!(go("error_map: {{}}"), "error_map: {}");
        assert_eq!(go("{{\"a\": 1}}"), "{\"a\": 1}");
        // A placeholder still resolves when it sits beside literal braces.
        assert_eq!(go("{{port: {MOCK_PORT}}}"), "{port: 8000}");
        // A lone closing brace is content; nothing opened it.
        assert_eq!(go("a} b"), "a} b");
    }

    #[test]
    fn a_launch_referring_to_something_the_harness_does_not_supply_is_refused() {
        use std::time::Duration;
        // Built here rather than borrowed from the other test module: this one walks the real
        // corpus, and a fixture that drifts from the real shape would prove nothing about it.
        let mut m = field()
            .values()
            .find(|m| m.runtime.is_docker())
            .cloned()
            .expect("a container entrant");
        m.launch = Some(LaunchDecl::Docker {
            image: "gw:1".into(),
            env: vec![("X".into(), "{NOT_A_THING}".into())],
            args: vec![],
            mounts: vec![],
        });
        let err = m
            .launch_spec(
                "0-3",
                8000,
                std::path::Path::new("/gw"),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .and_then(Result::err);
        assert!(
            matches!(err, Some(ManifestError::UnknownPlaceholder { ref name, .. }) if name == "NOT_A_THING"),
            "an unknown placeholder must be refused, not passed through as a literal: {err:?}"
        );
    }

    /// EVERY DECLARED CONFIG TEMPLATE ACTUALLY RENDERS.
    ///
    /// Most entrants boot from a file the harness writes. A template that refers to something the
    /// harness does not supply produces a gateway that starts and immediately dies, which reads as
    /// the gateway being broken - so this fails here, at the manifest, rather than there.
    #[test]
    fn every_declared_config_template_renders_with_nothing_left_unresolved() {
        let mut rendered = 0;
        for (name, m) in &field() {
            if m.config_files.is_empty() {
                continue;
            }
            let gw_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../gateways")
                .join(name);
            let out =
                std::env::temp_dir().join(format!("otb-render-{}-{}", name, std::process::id()));
            std::fs::create_dir_all(&out).expect("scratch dir");

            for file in &m.config_files {
                let template_path = gw_dir.join(&file.template);
                let raw = std::fs::read_to_string(&template_path).unwrap_or_else(|e| {
                    panic!(
                        "{name} declares {} which cannot be read: {e}",
                        file.template
                    )
                });
                let body = m
                    .substitute(&raw, "0-3", 8000, &gw_dir)
                    .unwrap_or_else(|e| panic!("{name} template {}: {e}", file.template));

                // The output is deliberately NOT scanned for leftover braces. A rendered literal -
                // a config format's own syntax, or a comment documenting a URL shape as
                // `{api_base}` - is written `{{...}}` in the template and comes out as `{...}`,
                // which is indistinguishable from an unresolved placeholder by looking at the
                // result. The guarantee lives in `substitute`, which refuses an unknown name
                // outright, so reaching this line means every placeholder was supplied.
                assert!(
                    !body.trim().is_empty(),
                    "{name} rendered {} to nothing",
                    file.output
                );
                rendered += 1;
            }
            let _ = std::fs::remove_dir_all(&out);
        }
        assert!(
            rendered >= 13,
            "every declared template must render, got {rendered}"
        );
    }

    #[test]
    fn both_runtime_kinds_are_present_in_the_real_field() {
        let f = field();
        assert!(
            f.values().any(|m| m.runtime.is_docker()),
            "some entrants run in containers"
        );
        assert!(
            f.values().any(|m| !m.runtime.is_docker()),
            "some entrants run natively from source"
        );
    }

    #[test]
    fn every_manifest_declares_a_reachable_url() {
        for (name, m) in &field() {
            let u = m.url();
            assert!(
                u.starts_with("http://127.0.0.1:"),
                "{name} must be driven on loopback, got {u}"
            );
            assert!(u.contains(&m.port.to_string()));
        }
    }
}

#[cfg(test)]
mod unresolvable_header_tests {
    use super::*;

    // A HEADER THAT CANNOT RESOLVE MUST NOT SILENTLY BECOME NO HEADERS.
    //
    // `validate()` rejects a header containing a shell-style `$`, but it never exercises `{...}`
    // substitution - so a manifest declaring `Authorization: Bearer {NOT_A_PLACEHOLDER}` passes the
    // gate `otb run` actually calls, and only fails later inside `headers_for`. That failure used to be
    // swallowed by `.unwrap_or_default()` in `suite::run_suite_with`, which measured the entire run
    // with an EMPTY header set: every cell fails to serve, and the board publishes `served: false` -
    // reporting that the GATEWAY does not work when the harness dropped its credentials.
    //
    // This pins both halves: validate() does NOT catch it (so the later refusal is load-bearing rather
    // than belt-and-braces), and headers_for DOES return Err (so there is something to refuse on).
    #[test]
    fn an_unknown_placeholder_in_a_header_escapes_validate_and_fails_resolution() {
        let m = Manifest {
            headers: vec!["Authorization: Bearer {NOT_A_REAL_PLACEHOLDER}".to_string()],
            ..test_fixture()
        };
        assert!(
            m.validate().is_ok(),
            "validate() only rejects shell-style `$`; if it ever learns to resolve braces, the \
             refusal in run_suite_with becomes redundant and this test should say so"
        );
        let resolved = m.headers_for("", "0-3", 9000, std::path::Path::new("/tmp"));
        assert!(
            resolved.is_err(),
            "an unknown placeholder must fail resolution - otherwise the run proceeds with a header \
             whose value still contains literal braces"
        );
    }

    // The clean path must still resolve, or the refusal above would be indistinguishable from a
    // manifest system that simply never works.
    #[test]
    fn a_manifest_with_no_placeholders_resolves_its_headers() {
        let m = Manifest {
            headers: vec!["X-Fixed: value".to_string()],
            ..test_fixture()
        };
        let got = m
            .headers_for("", "0-3", 9000, std::path::Path::new("/tmp"))
            .expect("a header with no placeholder resolves");
        assert!(
            got.iter().any(|(k, v)| k == "X-Fixed" && v == "value"),
            "the resolved set must contain the declared header, got {got:?}"
        );
    }
}

#[cfg(test)]
mod unknown_field_tests {
    use super::*;

    /* A MANIFEST KEY NOBODY READS MUST FAIL AT LOAD. Serde ignored unknown fields, so writing
    `runtime.image` - a field `Runtime::Docker` does not have, because the image lives on `launch`
    - parsed cleanly and changed nothing. The box ran getbusbar/busbar:1.4.1 for 25 minutes under
    the gateway key `busbar-150`, and the only reason it was caught was a human asking to log in
    and look at the container rather than trusting the config.

    The cost of the silent version is a run; the cost of the loud version is a parse error naming
    the field. */
    #[test]
    fn an_image_written_where_the_schema_has_none_is_refused() {
        let json = r#"{
            "name": "x", "display": "X", "lang": "Rust", "class": "Gateway",
            "port": 8000, "model": "m", "auth": "t",
            "runtime": { "kind": "docker", "container": "c", "image": "getbusbar/busbar:9.9.9" },
            "egress": ["openai"]
        }"#;
        let err = serde_json::from_str::<Manifest>(json)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("image"),
            "the error must name the field that was ignored, got: {err}"
        );
    }

    /// And a stray top-level key is refused for the same reason - a typo'd or stale field is a
    /// defect whichever level it sits at.
    #[test]
    fn a_stray_top_level_key_is_refused() {
        let json = r#"{
            "name": "x", "display": "X", "lang": "Rust", "class": "Gateway",
            "port": 8000, "model": "m", "auth": "t",
            "runtime": { "kind": "docker", "container": "c" },
            "egress": ["openai"],
            "verison": "1.5.0"
        }"#;
        let err = serde_json::from_str::<Manifest>(json)
            .unwrap_err()
            .to_string();
        assert!(err.contains("verison"), "got: {err}");
    }

    /// The real manifests must still parse - a guard that rejects the field is worthless if it also
    /// rejects the board.
    #[test]
    fn every_shipped_manifest_still_parses_under_the_stricter_schema() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../gateways");
        let mut n = 0;
        for e in std::fs::read_dir(&dir).expect("gateways/") {
            let p = e.expect("entry").path().join("definition.json");
            if !p.exists() {
                continue;
            }
            let text = std::fs::read_to_string(&p).expect("read");
            serde_json::from_str::<Manifest>(&text)
                .unwrap_or_else(|err| panic!("{} no longer parses: {err}", p.display()));
            n += 1;
        }
        assert!(n >= 14, "expected the whole field, saw {n}");
    }
}

#[cfg(test)]
mod companion_manifest_tests {
    use super::*;

    fn sample_companion(name: &str, container: &str, port: Option<u16>) -> CompanionDecl {
        CompanionDecl {
            name: name.into(),
            container: container.into(),
            image: format!("{name}:1.0@sha256:{}", "ab".repeat(32)),
            port,
            env: vec![("PORT".into(), "{GW_PORT}".into())],
            args: vec![],
            mounts: vec![],
            healthcheck: CompanionHealthcheck::Exec {
                cmd: vec!["pg_isready".into(), "-h".into(), "127.0.0.1".into()],
                interval_s: 1,
                timeout_s: 5,
                retries: 30,
            },
        }
    }

    #[test]
    fn companions_parse_and_inherit_gateway_cores_and_run_scope() {
        let mut m = test_fixture();
        m.scope_to_run("otb-99");
        m.companions = vec![
            sample_companion("postgres", "gw-pg-bench", Some(5432)),
            sample_companion("valkey", "gw-vk-bench", Some(6379)),
        ];
        assert!(m.validate().is_ok(), "{:?}", m.validate());
        let specs = m
            .companion_specs("0-3", 8000, std::path::Path::new("/gw"))
            .expect("specs build cleanly");
        assert_eq!(specs.len(), 2);
        for spec in &specs {
            assert_eq!(spec.cores, "0-3", "companion must inherit gateway cores");
            assert_eq!(spec.runtime.run_scope(), Some("otb-99"));
            assert!(
                spec.env.contains(&("GOMAXPROCS".into(), "4".into())),
                "harness parallelism variables must be appended from gateway cores"
            );
            let inv = crate::launch::build_companion_invocation(spec);
            assert!(
                inv.args
                    .windows(2)
                    .any(|w| w == ["--cpuset-cpus".to_string(), "0-3".to_string()]),
                "{:?}",
                inv.args
            );
        }
        assert_eq!(specs[0].runtime.identity(), "gw-pg-bench-otb-99");
        assert_eq!(specs[1].runtime.identity(), "gw-vk-bench-otb-99");
        assert_eq!(
            m.companions[0].container_env_var(),
            "OTB_COMPANION_POSTGRES_CONTAINER"
        );
    }

    #[test]
    fn companion_decl_rejects_unknown_cores_field_at_deserialize() {
        let json = r#"{
            "name": "db",
            "container": "gw-db-bench",
            "image": "postgres:18",
            "cores": "10-15",
            "healthcheck": { "kind": "tcp", "port": 5432 }
        }"#;
        let err = serde_json::from_str::<CompanionDecl>(json)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("cores"),
            "companions must not be allowed to declare their own cores: {err}"
        );
    }

    #[test]
    fn companion_validation_catches_collisions_and_bad_healthchecks() {
        let mut m = test_fixture();
        m.companions = vec![sample_companion("db", "gw-bench", Some(5432))];
        assert!(
            matches!(m.validate(), Err(ManifestError::InvalidCompanion(_))),
            "companion container colliding with gateway container must be rejected"
        );

        m.companions = vec![sample_companion("db", "gw-db-bench", Some(8080))];
        assert!(
            matches!(m.validate(), Err(ManifestError::InvalidCompanion(_))),
            "companion port colliding with gateway port must be rejected"
        );

        m.companions = vec![
            sample_companion("db", "gw-db-1", Some(5432)),
            sample_companion("db", "gw-db-2", Some(5433)),
        ];
        assert!(
            matches!(m.validate(), Err(ManifestError::InvalidCompanion(_))),
            "duplicate companion name must be rejected"
        );

        let mut bad_hc = sample_companion("db", "gw-db-1", Some(5432));
        bad_hc.healthcheck = CompanionHealthcheck::Exec {
            cmd: vec![],
            interval_s: 1,
            timeout_s: 5,
            retries: 10,
        };
        m.companions = vec![bad_hc];
        assert!(
            matches!(m.validate(), Err(ManifestError::InvalidCompanion(_))),
            "empty exec healthcheck cmd must be rejected"
        );
    }

    // A tag can name a different image on every run, and a companion's memory and CPU are part of the
    // entrant's published figures.
    #[test]
    fn a_companion_image_must_be_pinned_by_digest() {
        let digest = "0123456789abcdef".repeat(4);
        let with_image = |image: String| {
            let mut m = test_fixture();
            let mut c = sample_companion("db", "gw-db-1", Some(5432));
            c.image = image;
            m.companions = vec![c];
            m.validate()
        };
        for ok in [
            format!("postgres:18.7-alpine@sha256:{digest}"),
            format!("registry.example:5000/a/b@sha256:{digest}"),
        ] {
            assert_eq!(with_image(ok.clone()), Ok(()), "{ok}");
        }
        for bad in [
            "postgres:18-alpine".to_string(),
            "postgres:18@sha256:abcd".to_string(),
            format!("postgres:18@sha256:{}", digest.to_uppercase()),
            format!("@sha256:{digest}"),
        ] {
            assert!(
                matches!(
                    with_image(bad.clone()),
                    Err(ManifestError::InvalidCompanion(_))
                ),
                "{bad} must be refused"
            );
        }
    }

    // A tcp probe asks only whether SOMETHING answers. The declared port is the one checked free before
    // the container starts, so a probe on any other can be answered by a listener that was there first.
    #[test]
    fn a_tcp_healthcheck_must_probe_the_declared_port() {
        let with = |declared: Option<u16>| {
            let mut m = test_fixture();
            let mut c = sample_companion("db", "gw-db-1", declared);
            c.healthcheck = CompanionHealthcheck::Tcp {
                port: 5432,
                interval_s: 1,
                retries: 3,
            };
            m.companions = vec![c];
            m.validate()
        };
        assert_eq!(with(Some(5432)), Ok(()));
        for declared in [None, Some(5433)] {
            assert!(
                matches!(with(declared), Err(ManifestError::InvalidCompanion(_))),
                "declared port {declared:?}"
            );
        }
    }

    // A NATIVE GATEWAY'S COMPANIONS ARE CONTAINERS TOO. Unscoped, two runs named one container and
    // `otb cleanup` found nothing to remove.
    #[test]
    fn a_native_gateways_companions_are_scoped_to_the_run() {
        let mut m = test_fixture();
        m.runtime = Runtime::Native {
            proc_match: "target/release/gw".into(),
        };
        m.companions = vec![sample_companion("db", "gw-db-bench", Some(5432))];
        m.scope_to_run("run-7");
        assert_eq!(m.runtime.identity(), "target/release/gw");
        let specs = m
            .companion_specs("0-3", 8000, std::path::Path::new("/gw"))
            .expect("specs build cleanly");
        let args = crate::launch::build_companion_invocation(&specs[0]).args;
        assert_eq!(arg_after(&args, "--name"), Some("gw-db-bench-run-7"));
        assert!(args.contains(&"otb.run=run-7".to_string()), "{args:?}");
        assert_eq!(
            identity_a_reader_asks_for(&m.companion_runtimes()[0]),
            "gw-db-bench-run-7"
        );
    }

    #[test]
    fn companion_unknown_placeholder_and_missing_mount_are_validate_problems() {
        let mut m = test_fixture();
        let mut c = sample_companion("db", "gw-db-1", Some(5432));
        c.env.push(("BAD".into(), "{NO_SUCH_VAR}".into()));
        c.mounts.push(MountDecl {
            host_path: "missing.conf".into(),
            container_path: "/etc/db.conf".into(),
            read_only: true,
        });
        m.companions = vec![c];
        let problems = m.problems(std::path::Path::new("/tmp"));
        assert!(
            problems.iter().any(|p| p.contains("NO_SUCH_VAR")),
            "expected unknown placeholder problem, got: {problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("missing.conf")),
            "expected missing mount problem, got: {problems:?}"
        );
    }
}
