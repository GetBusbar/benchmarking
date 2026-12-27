// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// STARTING A GATEWAY FROM ITS MANIFEST, with the boot discipline lib/harness.sh already earned the
// hard way.
//
// TWO RULES CARRY THIS FILE.
//
// First, a launch that never becomes ready is a hard, typed error, never a "launched" value the
// caller could mistake for success. `harness_launch_ready` exists because a gateway that loses a
// port race or is merely slow to bind must not fail the whole cell on the first try; it retries a
// bounded number of times (`HARNESS_BOOT_ATTEMPTS`, default 3), kills the partial process between
// attempts, and only after every attempt fails does it report failure, with the evidence (attempt
// count, last port state) attached rather than a bare "no". `launch` below is that same shape typed:
// `Result<Launched, LaunchError>` with no way to construct a `Launched` except by actually observing
// readiness.
//
// Second, `LaunchSpec::runtime` is a `manifest::Runtime`, the SAME identity `Runtime::identity()`
// gives the memory readers and `supervise::stop_and_wait`. A docker launch's `--name` and a native
// launch's process match are read from this one field, never restated as a second string on the
// spec, so there is no way for the thing this file starts to differ from the thing the readers
// measure and the stop path targets (see `manifest.rs`'s module header for why that matters).
//
// PINNING IS NOT OPTIONAL. The comparability basis of the whole benchmark is "same box, same load,
// one gateway at a time, same cores"; an unpinned gateway is measured on different hardware than a
// pinned one. `LaunchSpec::validate` refuses to build an invocation for a spec with no CPU list.
//
// THE ESCAPE HATCH. Most manifests are pure data: an image or a binary, env, a port, cores. A few
// genuinely need one imperative step first (building a binary from source, rendering a config file a
// static mount cannot express). `PreLaunchStep` is that step, modelled as an explicit command plus
// its arguments, never a shell string: it is a field a reader can see on the spec ("this entrant runs
// a pre-launch step"), it runs once before the retry loop with its own timeout, and a failure aborts
// the launch loudly before anything is spawned. There is deliberately no field that takes an
// arbitrary script; that is exactly how a declarative model erodes back into shell.
//
// TESTABILITY. Argument construction (`build_invocation`) and the retry/readiness loop (`launch_with`)
// are pure functions over a `Launcher` trait; the actual `std::process::Command` spawn
// (`RealLauncher`) is a thin wrapper with nothing worth unit testing in it. Tests drive a fake
// `Launcher` with scripted outcomes, exactly as `supervise.rs` drives a fake `Lifecycle`.

use crate::manifest::Runtime;
use crate::supervise::{self, PortState, ReadyOutcome};
use std::fmt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Boot attempts before a launch gives up. Matches the shell's `HARNESS_BOOT_ATTEMPTS` default: a
/// gateway that loses a port race or is slow to bind gets more than one chance before the cell is
/// recorded as failed.
pub const DEFAULT_LAUNCH_ATTEMPTS: u32 = 3;

/// A file to bind-mount into a container, read-only or read-write. The declarative alternative to a
/// manifest imperatively writing a config file and then `docker cp`-ing it in: the config bytes are
/// rendered by the caller (as plain data) and handed to the container over this mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub host_path: String,
    pub container_path: String,
    pub read_only: bool,
}

/// How a container's declared port reaches the host. `Host` is what every current docker manifest in
/// this field actually uses (`--network host`, the gateway binds its own configured port directly);
/// `Published` is kept so the type does not silently assume host networking is the only mode a
/// manifest could ever need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortMapping {
    Host,
    Published { host: u16, container: u16 },
}

/// What to run and how. The kind-specific data only; identity (the container name or the process
/// match) and the CPU pin live on `LaunchSpec` itself, once, for the reason the module header
/// explains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchKind {
    Docker {
        image: String,
        env: Vec<(String, String)>,
        port: PortMapping,
        mounts: Vec<Mount>,
        /// Arguments appended after the image (a container's entrypoint args, e.g. `-f
        /// /config.yaml`). Empty for an image that needs none.
        command: Vec<String>,
    },
    Native {
        /// The executable to run. Distinct from `LaunchSpec::runtime`'s `proc_match`: the match is a
        /// pattern used to FIND the process afterward (a substring is enough, and is all `pgrep -f`
        /// needs), while this is the exact path handed to the shell to start it.
        binary: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        /// Names REMOVED from the inherited environment before the process starts.
        ///
        /// An env block can only ADD, and `std::process::Command` inherits the parent environment, so
        /// without this there is no way to express "this must not be set". One entrant needs it: its
        /// config loader claims every variable sharing its prefix and rejects unknown fields, so the
        /// harness's own override variables kill config load before the port binds - and because the
        /// binary is backgrounded, the launch reports success and the only symptom is a port that
        /// never listens.
        env_unset: Vec<String>,
    },
}

/// The smallest possible escape hatch, explicitly marked. A manifest that cannot be expressed as
/// pure launch data (a source build, a config render that needs more than a static file) declares
/// one of these; it runs once, before the retry loop, and its failure is loud and immediate. This is
/// deliberately NOT "run this shell string": the command and its arguments are typed fields, so a
/// reader can see exactly which entrants use the hatch and what they run, by grepping the manifests
/// for this type rather than reading a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreLaunchStep {
    pub command: String,
    pub args: Vec<String>,
    pub timeout: Duration,
}

/// Everything needed to start one gateway attempt and to know whether it came up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    /// The declared identity: the SAME `Runtime` the manifest carries, that the memory readers and
    /// the stop path (`supervise::stop_and_wait`) take. There is no second name for this launch to
    /// disagree with.
    pub runtime: Runtime,
    pub kind: LaunchKind,
    /// CPU list (e.g. `"0-3"`) passed to `--cpuset-cpus` or `taskset -c`. Never optional in practice:
    /// `validate` rejects an empty value, because an unpinned gateway is measured on different
    /// hardware than a pinned one and the whole board's comparability rests on this.
    pub cores: String,
    /// The port readiness is judged on; the same port the manifest declares and the harness drives.
    pub port: u16,
    /// How long a single attempt waits for the port to answer before that attempt counts as failed.
    pub ready_budget: Duration,
    /// Backoff before the next attempt, grown by attempt number (`boot_backoff * attempt`), matching
    /// the shell's `HARNESS_BOOT_BACKOFF_S * attempt`.
    pub boot_backoff: Duration,
    /// The escape hatch. `None` for every manifest that needs nothing beyond its declared launch
    /// data.
    pub pre_launch: Option<PreLaunchStep>,
}

/// Why a `LaunchSpec` cannot be launched at all, independent of whether the gateway ever answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecError {
    /// No CPU list was declared. Pinning is not optional: an unpinned launch would be measured on
    /// different hardware than every pinned one, which breaks the comparison this whole benchmark
    /// exists to make.
    NoCpuPinning,
    Empty(&'static str),
    BadPort,
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpecError::NoCpuPinning => write!(f, "a launch spec must declare cpu pinning"),
            SpecError::Empty(field) => write!(f, "{field} must not be empty"),
            SpecError::BadPort => write!(f, "port must be non-zero"),
        }
    }
}

impl std::error::Error for SpecError {}

impl LaunchSpec {
    /// Refuse to launch a spec that is missing what a launch needs. Called by `launch_with` before
    /// anything is spawned, so an invalid spec never reaches `Launcher::spawn` at all.
    pub fn validate(&self) -> Result<(), SpecError> {
        if self.cores.trim().is_empty() {
            return Err(SpecError::NoCpuPinning);
        }
        if self.runtime.identity().trim().is_empty() {
            return Err(SpecError::Empty("runtime identity"));
        }
        if self.port == 0 {
            return Err(SpecError::BadPort);
        }
        match &self.kind {
            LaunchKind::Docker { image, .. } if image.trim().is_empty() => {
                return Err(SpecError::Empty("image"));
            }
            LaunchKind::Native { binary, .. } if binary.trim().is_empty() => {
                return Err(SpecError::Empty("binary"));
            }
            _ => {}
        }
        Ok(())
    }
}

/// The literal program and argument list a `LaunchSpec` becomes. Pure: no filesystem, no process,
/// so argument construction is testable without anything actually running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    /// Environment variables applied to the spawned process itself. Empty for a docker invocation:
    /// its env travels as `-e KEY=VALUE` arguments instead, exactly like the env a container image
    /// actually receives.
    pub env: Vec<(String, String)>,
    /// Variables removed from the inherited environment before the process starts. Empty for docker,
    /// which inherits nothing from this process in the first place.
    pub env_unset: Vec<String>,
}

/// Build the command a `LaunchSpec` runs, with no side effects. `spec.runtime.identity()` is the
/// ONLY source of a docker container's `--name`: there is no separate name field on `LaunchKind`, so
/// this invocation and `supervise::stop_and_wait`'s target cannot name two different things.
pub fn build_invocation(spec: &LaunchSpec) -> Invocation {
    match &spec.kind {
        LaunchKind::Docker {
            image,
            env,
            port,
            mounts,
            command,
        } => {
            let name = spec.runtime.identity();
            let mut args = vec![
                "run".to_string(),
                "-d".to_string(),
                "--name".to_string(),
                name,
            ];
            // LABELS SO A SWEEP CAN FIND THIS RUN'S CONTAINERS WITHOUT GUESSING AT NAMES. The name
            // is run-scoped precisely so one run cannot remove another's container, which leaves a
            // question the name alone no longer answers: which containers belong to this run, and
            // which gateway is any given one. `docker ps --filter label=otb.run=<id>` answers the
            // first and `label=otb.gateway=<name>` the second, the same way run-on-ec2.sh's teardown
            // filters boxes on `tag:run` rather than parsing instance names.
            args.push("--label".to_string());
            args.push(format!("otb.gateway={}", spec.runtime.declared_identity()));
            if let Some(scope) = spec.runtime.run_scope() {
                args.push("--label".to_string());
                args.push(format!("otb.run={scope}"));
            }
            match port {
                PortMapping::Host => {
                    args.push("--network".to_string());
                    args.push("host".to_string());
                }
                PortMapping::Published { host, container } => {
                    args.push("-p".to_string());
                    args.push(format!("{host}:{container}"));
                }
            }
            args.push("--cpuset-cpus".to_string());
            args.push(spec.cores.clone());
            for (k, v) in env {
                args.push("-e".to_string());
                args.push(format!("{k}={v}"));
            }
            for m in mounts {
                args.push("-v".to_string());
                let mode = if m.read_only { "ro" } else { "rw" };
                args.push(format!("{}:{}:{}", m.host_path, m.container_path, mode));
            }
            args.push(image.clone());
            args.extend(command.iter().cloned());
            Invocation {
                program: "docker".to_string(),
                args,
                env: Vec::new(),
                env_unset: Vec::new(),
            }
        }
        LaunchKind::Native {
            binary,
            args: bin_args,
            env,
            env_unset,
        } => {
            let mut args = vec!["-c".to_string(), spec.cores.clone(), binary.clone()];
            args.extend(bin_args.iter().cloned());
            Invocation {
                program: "taskset".to_string(),
                args,
                env: env.clone(),
                env_unset: env_unset.clone(),
            }
        }
    }
}

/// A launch the retry loop actually confirmed ready. There is no public constructor other than
/// `launch`/`launch_with`, so a value of this type is evidence, not an assumption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launched {
    pub runtime: Runtime,
    /// How many attempts it took, 1 if the very first attempt came up.
    pub attempts: u32,
}

/// Why a launch failed. Every variant carries the evidence a caller needs to act on it, never a bare
/// "no".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchError {
    /// The spec itself was not launchable (missing cpu pinning, an empty identity, ...); nothing was
    /// spawned.
    InvalidSpec(SpecError),
    /// The escape hatch's pre-launch command failed or timed out. Loud, and the gateway itself was
    /// never spawned: `command` names exactly which typed step failed, `reason` carries why.
    PreLaunchFailed { command: String, reason: String },
    /// Every attempt was spawned and none became ready. `attempts` is how many were made (bounded,
    /// never unbounded); `last_port_state` is the evidence from the final attempt, so a caller can
    /// tell "nothing ever listened" from "something was listening but never answered readiness".
    NeverReady {
        attempts: u32,
        last_port_state: PortState,
        /// What the last attempt's spawn said, when it said anything. A container runtime that
        /// REFUSES the invocation - a rejected mount, a name in use, a cpuset it will not honour -
        /// reports it here and nowhere else, and without it every such refusal is indistinguishable
        /// from a gateway that started and never bound its port. An absent measurement is supposed to
        /// publish a reason; "never became ready" with nothing behind it is barely one.
        last_spawn_error: Option<String>,
        /// WHAT THE GATEWAY ITSELF SAID before it died. A container that starts, rejects its config
        /// and exits has already explained the failure in its own log, and that log was destroyed a
        /// line later by the `stop()` between attempts, which for docker is `rm -f`. The failure then
        /// reads as "never became ready; port state: Free" for a config typo, a bad mount and an
        /// unsupported flag alike. Captured BEFORE the teardown that removes it.
        last_output: Option<String>,
    },
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LaunchError::InvalidSpec(e) => write!(f, "launch spec invalid: {e}"),
            LaunchError::PreLaunchFailed { command, reason } => {
                write!(f, "pre-launch step {command:?} failed: {reason}")
            }
            LaunchError::NeverReady {
                attempts,
                last_port_state,
                last_spawn_error,
                last_output,
            } => {
                let said = match last_output {
                    Some(o) if !o.trim().is_empty() => format!("; it said: {}", o.trim()),
                    _ => String::new(),
                };
                match last_spawn_error {
                Some(why) => write!(
                    f,
                    "never became ready after {attempts} attempt(s); last port state: {last_port_state:?}; the runtime refused the launch: {why}{said}"
                ),
                None => write!(f, "never became ready after {attempts} attempt(s); last port state: {last_port_state:?}{said}"),
            }
            }
        }
    }
}

impl std::error::Error for LaunchError {}

/// The seam between the retry/readiness logic and the operating system. `launch_with` is written
/// entirely against this trait, so a test drives it with scripted outcomes instead of a real process
/// and a real socket, exactly as `supervise::Lifecycle` does for the stop path.
pub trait Launcher {
    /// Run the escape hatch's pre-launch command, once, before any spawn attempt. `Ok(())` if it
    /// exited zero within its timeout; `Err(reason)` otherwise (non-zero exit, spawn failure, or a
    /// timeout), which aborts the whole launch before anything is started.
    fn run_pre_launch(&mut self, step: &PreLaunchStep) -> Result<(), String>;

    /// Start one attempt. `Ok(())` only means the process/container was successfully started, never
    /// that it is ready: readiness is `is_ready`'s job, kept separate so a spawn failure and a
    /// readiness failure are distinguishable in a test.
    fn spawn(&mut self, spec: &LaunchSpec) -> Result<(), String>;

    /// Whether this attempt came up within its own bounded wait. Must not block past
    /// `spec.ready_budget`.
    fn is_ready(&mut self, spec: &LaunchSpec) -> bool;

    /// Kill whatever a failed attempt left behind, so the next attempt is not racing a half-bound
    /// listener. Best effort: a stop that cannot confirm release still lets the loop retry, and what
    /// catches a lingering process is `launch_with`'s check that the port is NOT held before the next
    /// spawn. The readiness check cannot: it asks only whether something answers on the port, so a
    /// survivor would satisfy it.
    fn stop(&mut self, spec: &LaunchSpec);

    /// A snapshot of the port's state, used only as failure evidence on the final `NeverReady`.
    fn port_snapshot(&mut self, spec: &LaunchSpec) -> PortState;

    /// The gateway's OWN output from the attempt that just failed, read before it is torn down.
    /// Defaulted to nothing so a test launcher need not implement it; the real one reads the
    /// container log.
    fn diagnostics(&mut self, _spec: &LaunchSpec) -> Option<String> {
        None
    }
}

/// THE DIRECTORY A `commands` LINE'S RELATIVE PATHS RESOLVE AGAINST.
///
/// A commands line is transcribed from the gateway's own documentation, and such a line writes and
/// reads relative paths (`> .minted-auth`, `-f config.yaml`). Run with the engine's inherited cwd,
/// that artifact lands wherever the operator happened to launch `otb` from, which is not where
/// anything looks for it: `resolve_minted_auth` reads `<gw_dir>/.minted-auth`, so a credential minted
/// into the wrong directory is silently not found and the run authenticates with the manifest's
/// placeholder.
///
/// A PROCESS-WIDE VALUE, SET ONCE, and that is the deliberate part. The commands are replayed by
/// `run::restart_to_rest` on every memory-phase restart, and that call site has no gateway directory
/// to pass (its `RunConfig` carries the relaunch spec and the command lines, not the directory). A
/// second spelling of the directory - one for the initial launch, one for the replay - is exactly the
/// drift `manifest.rs`'s single-identity rule exists to rule out, so there is one, set by the binary
/// before the first command runs and never changed after.
static COMMANDS_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
static COMMANDS_ENV: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();

/// Declare the directory every `commands` line runs in. Set once, by the binary, before any command
/// runs; a second call is ignored, so a later caller cannot quietly move the ground under a replay.
pub fn set_commands_dir(dir: std::path::PathBuf) {
    let _ = COMMANDS_DIR.set(dir);
}

/// Declare extra environment variables handed to every `commands` line (such as the run-scoped
/// gateway container name and companion container names). Set once, by the binary, before any
/// command runs, so replays during `restart_to_rest` see the identical environment.
pub fn set_commands_env(env: Vec<(String, String)>) {
    let _ = COMMANDS_ENV.set(env);
}

/// Where `run_line` will run. `None` until the binary declares one, which keeps the library's
/// behaviour explicit rather than inventing a directory of its own.
pub fn commands_dir() -> Option<&'static std::path::Path> {
    COMMANDS_DIR.get().map(std::path::PathBuf::as_path)
}

/// Extra environment variables handed to `run_line`, if declared.
pub fn commands_env() -> &'static [(String, String)] {
    COMMANDS_ENV.get().map(Vec::as_slice).unwrap_or(&[])
}

/// Run ONE line from a gateway's `commands` file, through a shell, with a hard timeout, in the
/// directory `set_commands_dir` declared.
///
/// A shell because these lines are what a gateway's own documentation tells an operator to type,
/// and those instructions use pipes, quoting and redirection. The alternative is a bespoke argv
/// encoding that every author would have to learn in order to transcribe a documented curl.
pub fn run_line(line: &str, timeout: Duration) -> Result<(), String> {
    run_with_timeout_env(
        commands_dir(),
        commands_env(),
        "/bin/sh",
        &["-c".to_string(), line.to_string()],
        timeout,
    )
}

/// The same, with the directory passed explicitly. `None` means the inherited cwd, which is only
/// correct for a line that touches no relative path at all.
pub fn run_line_in(
    dir: Option<&std::path::Path>,
    line: &str,
    timeout: Duration,
) -> Result<(), String> {
    run_with_timeout_in(
        dir,
        "/bin/sh",
        &["-c".to_string(), line.to_string()],
        timeout,
    )
}

/// Run a pre-launch command with its own hard timeout, using only `std::process`: poll
/// `Child::try_wait` rather than blocking on `wait`, so a hung command is killed instead of hanging
/// this call forever.
fn run_with_timeout(command: &str, args: &[String], timeout: Duration) -> Result<(), String> {
    run_with_timeout_in(None, command, args, timeout)
}

fn run_with_timeout_in(
    dir: Option<&std::path::Path>,
    command: &str,
    args: &[String],
    timeout: Duration,
) -> Result<(), String> {
    run_with_timeout_env(dir, &[], command, args, timeout)
}

fn run_with_timeout_env(
    dir: Option<&std::path::Path>,
    env: &[(String, String)],
    command: &str,
    args: &[String],
    timeout: Duration,
) -> Result<(), String> {
    let mut cmd = Command::new(command);
    cmd.args(args).stdin(Stdio::null());
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    if !env.is_empty() {
        cmd.envs(env.iter().cloned());
    }
    let mut child = cmd.spawn().map_err(|e| format!("failed to start: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("exited with {status}"))
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // KILL THE WHOLE TREE, NOT JUST THE SHELL. `child.kill()` signals the
                    // `/bin/sh -c` this spawned and nothing below it, so a line like
                    // `curl ... | tee` or a backgrounded `docker exec` outlives the timeout and keeps
                    // configuring the gateway - or holding its port - AFTER the timeout was reported
                    // as a failure and measurement moved on. A command that reconfigures the gateway
                    // mid-window changes what is being measured while it is being measured.
                    kill_descendants(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {timeout:?}"));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(format!("failed to poll status: {e}")),
        }
    }
}

/// Hard-kill everything below `root` in the process tree.
///
/// FREEZE FIRST, THEN KILL. Signalling the tree one layer at a time loses a race the timeout path
/// cannot afford: kill the leaf `sleep` and its parent shell wakes up and runs the NEXT command in
/// the line (the `touch`, the `curl` that reconfigures the gateway) before the signal aimed at it
/// arrives. SIGSTOP on the whole tree first means nothing in it is scheduled again at all, so the
/// SIGKILL that follows lands on a tree that cannot have advanced.
///
/// Reads one process table snapshot (`supervise::process_table`) rather than creating a process
/// group: `unsafe_code` is forbidden in this crate, so `setsid` before exec is not available, and a
/// `setsid` binary is not present on every platform a contributor runs the tests on. The accepted
/// limitation is a grandchild already reparented away from `root` before the snapshot - its link to
/// this tree is gone from the kernel's own records at that point, so nothing could have found it.
fn kill_descendants(root: u32) {
    let table = crate::supervise::process_table();
    let mut tree: Vec<u32> = vec![root];
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for e in table.iter() {
            if e.ppid == parent && !tree.contains(&e.pid) {
                tree.push(e.pid);
                frontier.push(e.pid);
            }
        }
    }
    let descendants = &tree[1..];
    if descendants.is_empty() {
        return;
    }
    // The root is frozen along with them: it is the shell that would otherwise start the next
    // command in the line. Its own SIGKILL comes from the caller's `Child::kill`, which is the only
    // way to also reap it.
    signal_tree("-STOP", &tree);
    signal_tree("-KILL", descendants);
}

fn signal_tree(signal: &str, pids: &[u32]) {
    let _ = Command::new("kill")
        .arg(signal)
        .args(pids.iter().map(u32::to_string))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Collects a native gateway's `Child`, if there is one, so the OS releases its process table entry
/// instead of leaving a zombie behind. `must_be_gone`: the caller has just stopped it, so a child that
/// is somehow still running is killed before it is waited on. Without it (`spawn()`'s backstop) a child
/// still running is left alone.
fn reap_native_child(slot: &mut Option<std::process::Child>, must_be_gone: bool) {
    if let Some(mut child) = slot.take() {
        // The stop judges by command line and port, and a child showing neither passes for stopped;
        // a bare `wait` on it would never return.
        if matches!(child.try_wait(), Ok(None)) && must_be_gone {
            kill_descendants(child.id());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The process a native `Invocation` describes. REMOVED BEFORE ADDED: on `Command` the last call for a
/// name wins, and a name both unset and set (an inherited value replaced, or a thread count the
/// harness pins) must end up set.
fn native_command(inv: &Invocation) -> Command {
    let mut cmd = Command::new(&inv.program);
    cmd.args(&inv.args);
    for name in &inv.env_unset {
        cmd.env_remove(name);
    }
    cmd.envs(inv.env.iter().cloned());
    cmd
}

/// The last lines a container printed. The tail only: a whole log would bury the reason it is being
/// read for. Sixty lines rather than twenty because a gateway that boots, prints a banner and a page
/// of startup warnings, and only then fails, pushed the actual error out of a shorter window: one
/// entrant's capture was twenty lines of nginx warnings and no error at all.
fn container_log_tail(name: &str) -> Option<String> {
    let out = Command::new("docker")
        .args(["logs", "--tail", "60", name])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    logged_text(&out)
}

/// What a `docker logs` call returned, both streams, because a container that died at startup usually
/// says why on stderr. `None` when the call itself failed: its stderr is then docker's complaint that
/// there is no such container, which must not replace what an earlier attempt really said.
fn logged_text(out: &std::process::Output) -> Option<String> {
    if !out.status.success() {
        return None;
    }
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// The real syscall layer: shells out via `std::process` exactly as the docker/taskset invocations
/// `build_invocation` describes, and delegates readiness/stop to `supervise`. Kept thin on purpose;
/// the logic worth testing lives in `launch_with`, not here.
///
/// `native_child` holds the `Child` handle for a native (non-docker) spawn. A docker launch has
/// nothing to hold here (`docker run -d` is already waited on synchronously in `spawn`, and `stop`
/// goes through `docker rm -f`); a native gateway IS the child, spawned once and left running for the
/// whole measurement, and only THIS PROCESS (its real parent) can ever reap it. `stop`'s `pkill -f`
/// kills it, but a `pkill` from another process cannot collect the exit status: the kernel leaves a
/// zombie entry until the actual parent calls `wait`. Discarding the `Child` instead of holding it
/// would leave `stop()`'s `pkill` killing the process without ever reaping it, an unbounded number of
/// zombies over an eight-hour run with retries on every flaky boot.
#[derive(Default)]
pub struct RealLauncher {
    native_child: Option<std::process::Child>,
}

impl RealLauncher {
    /// Collect whatever native child this launcher already holds. Exists for `restart_to_rest`,
    /// which stops and restarts a gateway through the SAME `RealLauncher` for every cell rather than
    /// a fresh one per call, so the `Child` a previous restart spawned is still here to be waited on
    /// before the next one replaces it. Callers stop the gateway first (`supervise::stop_and_wait`); a
    /// child that stop did not see is killed here, never waited on alive.
    pub(crate) fn reap_previous_native_child(&mut self) {
        reap_native_child(&mut self.native_child, true);
    }
}

#[cfg(test)]
impl RealLauncher {
    pub(crate) fn native_pid(&self) -> Option<u32> {
        self.native_child.as_ref().map(std::process::Child::id)
    }
}

impl Launcher for RealLauncher {
    fn run_pre_launch(&mut self, step: &PreLaunchStep) -> Result<(), String> {
        run_with_timeout(&step.command, &step.args, step.timeout)
    }

    fn spawn(&mut self, spec: &LaunchSpec) -> Result<(), String> {
        // THE RUN'S TRUST BUNDLE (engine v1.2), applied here so the first launch and every restart
        // through any `RealLauncher` are the same launch. Nothing is added when none was declared.
        let trusted;
        let spec = match crate::egress::trust() {
            Some(t) => {
                trusted = crate::egress::apply_trust(spec, t);
                &trusted
            }
            None => spec,
        };
        let inv = build_invocation(spec);
        // A CONTAINER START IS WAITED ON; A NATIVE GATEWAY IS NOT.
        //
        // `docker run -d` returns as soon as the container is created, so its exit status and stderr
        // are available immediately and are the ONLY place a refusal appears - a rejected mount, a
        // cpuset the daemon will not honour, a name already in use. Dropping the child made every one
        // of those look identical to a gateway that started and never bound its port, and the
        // published absence could name the attempts but not the cause.
        //
        // A native gateway IS the child and runs for the whole measurement, so waiting on it would
        // hang the run forever.
        if matches!(spec.kind, LaunchKind::Docker { .. }) {
            let out = Command::new(&inv.program)
                .args(&inv.args)
                .output()
                .map_err(|e| format!("failed to run {}: {e}", inv.program))?;
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr);
                let why = why.trim();
                return Err(if why.is_empty() {
                    format!("{} exited with {}", inv.program, out.status)
                } else {
                    why.to_string()
                });
            }
            return Ok(());
        }
        // Reap whatever this launcher's own last native attempt left behind before replacing it. In
        // the normal retry loop `stop()` already did this, so this is normally a no-op; it exists as
        // a backstop for any caller that spawns again without an intervening `stop()`.
        reap_native_child(&mut self.native_child, false);
        let child = native_command(&inv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", inv.program))?;
        self.native_child = Some(child);
        Ok(())
    }

    fn is_ready(&mut self, spec: &LaunchSpec) -> bool {
        matches!(
            supervise::wait_until_ready(spec.port, spec.ready_budget),
            ReadyOutcome::Ready
        )
    }

    fn stop(&mut self, spec: &LaunchSpec) {
        // SAID, NOT DISCARDED. A stop that could not confirm release leaves something on the port;
        // `launch_with` refuses to spawn the next attempt onto a held port, and this line is what
        // tells the operator why that refusal is coming.
        if let Err(e) = supervise::stop_and_wait(&spec.runtime, spec.port, Duration::from_secs(5)) {
            eprintln!(
                "launch: stopping a failed attempt of {} did not confirm release: {e}",
                spec.runtime.identity()
            );
        }
        reap_native_child(&mut self.native_child, true);
    }

    fn port_snapshot(&mut self, spec: &LaunchSpec) -> PortState {
        supervise::port_state(spec.port)
    }

    fn diagnostics(&mut self, spec: &LaunchSpec) -> Option<String> {
        if !spec.runtime.is_docker() {
            return None;
        }
        container_log_tail(&spec.runtime.identity())
    }
}

/// Launch `spec`, retrying up to `attempts` times (a zero is treated as one: this is not a way to
/// skip trying). Never returns `Ok` without `Launcher::is_ready` having actually reported true.
pub fn launch(
    launcher: &mut impl Launcher,
    spec: &LaunchSpec,
    attempts: u32,
) -> Result<Launched, LaunchError> {
    launch_with(launcher, spec, attempts, std::thread::sleep)
}

/// Launch `spec` using the crate's default attempt bound (`DEFAULT_LAUNCH_ATTEMPTS`), matching the
/// shell's `HARNESS_BOOT_ATTEMPTS` default.
pub fn launch_default(
    launcher: &mut impl Launcher,
    spec: &LaunchSpec,
) -> Result<Launched, LaunchError> {
    launch(launcher, spec, DEFAULT_LAUNCH_ATTEMPTS)
}

/// The generic, testable core. `sleep` is injected so a test can assert "backoff happened between
/// attempts" and run instantly, exactly as `supervise::stop_and_wait_with` does.
pub fn launch_with(
    launcher: &mut impl Launcher,
    spec: &LaunchSpec,
    attempts: u32,
    mut sleep: impl FnMut(Duration),
) -> Result<Launched, LaunchError> {
    spec.validate().map_err(LaunchError::InvalidSpec)?;

    // The escape hatch, run once, before any attempt. A failure here means the gateway itself is
    // never spawned at all: this is what "aborts the launch loudly" means in practice.
    if let Some(step) = &spec.pre_launch {
        launcher
            .run_pre_launch(step)
            .map_err(|reason| LaunchError::PreLaunchFailed {
                command: step.command.clone(),
                reason,
            })?;
    }

    let bounded = attempts.max(1);
    let mut last_spawn_error = None;
    let mut last_output = None;
    for attempt in 1..=bounded {
        // THE PORT MUST BE FREE BEFORE ANYTHING IS SPAWNED ONTO IT. Readiness is "something answers
        // on the port", so a listener this launch did not start - a container a crashed run left on
        // the host network, or a previous attempt that outlived its stop - would satisfy it while the
        // fresh process died on EADDRINUSE, and the whole grid would then be measured against the
        // survivor and published under this launch's name. Only `Held` is refused: `Unknown` is a
        // probe that could not tell, and refusing on it would fail launches on our own probe's
        // account.
        let spawned = if launcher.port_snapshot(spec) == PortState::Held {
            last_spawn_error = Some(format!(
                "port {} was already held before this attempt spawned anything, so a readiness \
                 check could only have observed a listener this launch did not start; refusing to \
                 spawn onto it",
                spec.port
            ));
            false
        } else {
            match launcher.spawn(spec) {
                // The reason is the LAST attempt's: an attempt that spawned cleanly clears what an
                // earlier refusal said, or that refusal would be reported for a later failure.
                Ok(()) => {
                    last_spawn_error = None;
                    true
                }
                Err(why) => {
                    last_spawn_error = Some(why);
                    false
                }
            }
        };
        if spawned && launcher.is_ready(spec) {
            return Ok(Launched {
                runtime: spec.runtime.clone(),
                attempts: attempt,
            });
        }
        // READ ITS LOG BEFORE KILLING IT. For docker, `stop` is `rm -f`, which takes the container
        // and its log with it, so reading it after that stop would arrive with no evidence.
        // Keep the last explanation we actually got. A later attempt whose log cannot be read (the
        // runtime refused the invocation outright, so there is no container to ask) must not erase
        // the reason an earlier attempt already gave.
        if let Some(said) = launcher.diagnostics(spec) {
            last_output = Some(said);
        }
        // Kill whatever this attempt left behind before trying again, matching
        // harness_launch_ready's `gw_stop` between attempts: a half-bound listener must not be
        // allowed to wedge the retry.
        launcher.stop(spec);
        if attempt < bounded {
            sleep(spec.boot_backoff * attempt);
        }
    }

    let last_port_state = launcher.port_snapshot(spec);
    Err(LaunchError::NeverReady {
        attempts: bounded,
        last_port_state,
        last_spawn_error,
        last_output,
    })
}

// ── companion containers ──────────────────────────────────────────────────────────────────────────
//
// Some gateways require stateful companion services (such as a database or cache) to boot and serve
// requests. The fairness rule is strict: every companion MUST run inside the gateway's own CPU core
// set (`--cpuset-cpus <gw_cores>`), never unpinned and never on the mock's or load generator's
// cores. Companions start in declaration order BEFORE the gateway, wait on their declared
// healthchecks, and stop in reverse order AFTER the gateway (including on any error or unwind).

/// How the harness judges whether a companion container is ready to serve the gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionHealthcheckSpec {
    /// Execute a command directly inside the container via `docker exec <container> <cmd...>`.
    Exec {
        cmd: Vec<String>,
        interval: Duration,
        timeout: Duration,
        retries: u32,
    },
    /// Poll TCP connect on `127.0.0.1:<port>` until held.
    Tcp {
        port: u16,
        interval: Duration,
        retries: u32,
    },
    /// Poll Docker's built-in container health status (`{{.State.Health.Status}}`).
    DockerHealth { interval: Duration, retries: u32 },
}

/// Everything needed to launch, check health of, and stop one companion container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionSpec {
    /// Short stable name within the gateway manifest (e.g. `"postgres"`, `"valkey"`).
    pub name: String,
    /// The owning gateway's declared identity, stamped onto `--label otb.gateway=...`.
    pub gateway_identity: String,
    /// Run-scoped Docker identity (`Runtime::Docker`) shared by launcher, memory/CPU readers, and
    /// stop path.
    pub runtime: Runtime,
    /// Digest-pinned OCI image reference.
    pub image: String,
    /// CPU list inherited strictly from the gateway's own `gw_cores` (never optional).
    pub cores: String,
    /// Optional TCP port the companion listens on (checked free before spawn and released on stop).
    pub port: Option<u16>,
    /// Environment passed via `-e KEY=VALUE` (with harness parallelism limits appended last).
    pub env: Vec<(String, String)>,
    /// Bind mounts relative to the gateway directory, resolved to canonical host paths.
    pub mounts: Vec<Mount>,
    /// Optional container arguments appended after the image.
    pub command: Vec<String>,
    /// Healthcheck polled after spawn before starting the next companion or the gateway.
    pub healthcheck: CompanionHealthcheckSpec,
}

impl CompanionSpec {
    /// Refuse to build or spawn a companion missing mandatory core pinning or identity fields.
    pub fn validate(&self) -> Result<(), SpecError> {
        if self.cores.trim().is_empty() {
            return Err(SpecError::NoCpuPinning);
        }
        if self.name.trim().is_empty() {
            return Err(SpecError::Empty("companion name"));
        }
        if !self.runtime.is_docker() || self.runtime.identity().trim().is_empty() {
            return Err(SpecError::Empty("companion runtime identity"));
        }
        if self.image.trim().is_empty() {
            return Err(SpecError::Empty("companion image"));
        }
        if let Some(0) = self.port {
            return Err(SpecError::BadPort);
        }
        match &self.healthcheck {
            CompanionHealthcheckSpec::Exec { cmd, retries, .. } => {
                if cmd.is_empty() || cmd.first().is_none_or(|c| c.trim().is_empty()) {
                    return Err(SpecError::Empty("companion healthcheck cmd"));
                }
                if *retries == 0 {
                    return Err(SpecError::Empty("companion healthcheck retries"));
                }
            }
            CompanionHealthcheckSpec::Tcp { port, retries, .. } => {
                if *port == 0 {
                    return Err(SpecError::BadPort);
                }
                if *retries == 0 {
                    return Err(SpecError::Empty("companion healthcheck retries"));
                }
            }
            CompanionHealthcheckSpec::DockerHealth { retries, .. } => {
                if *retries == 0 {
                    return Err(SpecError::Empty("companion healthcheck retries"));
                }
            }
        }
        Ok(())
    }
}

/// Build the exact `docker run` invocation for a companion container, pinned strictly to
/// `spec.cores` (the gateway's own core set) on host networking. Pure and side-effect free.
pub fn build_companion_invocation(spec: &CompanionSpec) -> Invocation {
    let name = spec.runtime.identity();
    let mut args = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        name,
        "--label".to_string(),
        format!("otb.gateway={}", spec.gateway_identity),
        "--label".to_string(),
        format!("otb.companion={}", spec.name),
        "--label".to_string(),
        "otb.role=companion".to_string(),
    ];
    if let Some(scope) = spec.runtime.run_scope() {
        args.push("--label".to_string());
        args.push(format!("otb.run={scope}"));
    }
    args.push("--network".to_string());
    args.push("host".to_string());
    args.push("--cpuset-cpus".to_string());
    args.push(spec.cores.clone());
    for (k, v) in &spec.env {
        args.push("-e".to_string());
        args.push(format!("{k}={v}"));
    }
    for m in &spec.mounts {
        args.push("-v".to_string());
        let mode = if m.read_only { "ro" } else { "rw" };
        args.push(format!("{}:{}:{}", m.host_path, m.container_path, mode));
    }
    args.push(spec.image.clone());
    args.extend(spec.command.iter().cloned());
    Invocation {
        program: "docker".to_string(),
        args,
        env: Vec::new(),
        env_unset: Vec::new(),
    }
}

/// Why starting a companion set failed. Every failure tears down all previously started companions
/// in reverse order before returning this error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionError {
    InvalidSpec {
        name: String,
        error: SpecError,
    },
    PortHeld {
        name: String,
        port: u16,
    },
    SpawnFailed {
        name: String,
        reason: String,
    },
    ExitedEarly {
        name: String,
        logs: Option<String>,
    },
    NotHealthy {
        name: String,
        attempts: u32,
        last_reason: String,
        logs: Option<String>,
    },
}

impl fmt::Display for CompanionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompanionError::InvalidSpec { name, error } => {
                write!(f, "companion {name:?} spec invalid: {error}")
            }
            CompanionError::PortHeld { name, port } => write!(
                f,
                "companion {name:?} port {port} was already held before spawn; refusing to start onto an existing listener"
            ),
            CompanionError::SpawnFailed { name, reason } => {
                write!(f, "companion {name:?} failed to start: {reason}")
            }
            CompanionError::ExitedEarly { name, logs } => match logs {
                Some(l) if !l.trim().is_empty() => write!(
                    f,
                    "companion {name:?} exited before becoming healthy; logs: {}",
                    l.trim()
                ),
                _ => write!(f, "companion {name:?} exited before becoming healthy"),
            },
            CompanionError::NotHealthy {
                name,
                attempts,
                last_reason,
                logs,
            } => match logs {
                Some(l) if !l.trim().is_empty() => write!(
                    f,
                    "companion {name:?} never became healthy after {attempts} check(s) ({last_reason}); logs: {}",
                    l.trim()
                ),
                _ => write!(
                    f,
                    "companion {name:?} never became healthy after {attempts} check(s) ({last_reason})"
                ),
            },
        }
    }
}

impl std::error::Error for CompanionError {}

/// Seam between companion startup/readiness/teardown logic and the container runtime.
pub trait CompanionRunner {
    fn port_snapshot(&mut self, port: u16) -> PortState;
    fn spawn(&mut self, spec: &CompanionSpec) -> Result<(), String>;
    fn is_running(&mut self, spec: &CompanionSpec) -> bool;
    /// Probe the companion's healthcheck once. `Ok(true)` = healthy, `Ok(false)` = not yet ready,
    /// `Err(why)` = probe reported an error (retried until budget exhausts unless container exits).
    fn probe_health(&mut self, spec: &CompanionSpec) -> Result<bool, String>;
    fn diagnostics(&mut self, spec: &CompanionSpec) -> Option<String>;
    fn stop(&mut self, spec: &CompanionSpec) -> Result<(), String>;
}

/// Real Docker-backed companion runner.
#[derive(Default)]
pub struct RealCompanionRunner;

impl CompanionRunner for RealCompanionRunner {
    fn port_snapshot(&mut self, port: u16) -> PortState {
        supervise::port_state(port)
    }

    fn spawn(&mut self, spec: &CompanionSpec) -> Result<(), String> {
        let inv = build_companion_invocation(spec);
        let out = Command::new(&inv.program)
            .args(&inv.args)
            .output()
            .map_err(|e| format!("failed to run {}: {e}", inv.program))?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr);
            let why = why.trim();
            return Err(if why.is_empty() {
                format!("{} exited with {}", inv.program, out.status)
            } else {
                why.to_string()
            });
        }
        Ok(())
    }

    fn is_running(&mut self, spec: &CompanionSpec) -> bool {
        Command::new("docker")
            .args([
                "inspect",
                "-f",
                "{{.State.Running}}",
                &spec.runtime.identity(),
            ])
            .stdin(Stdio::null())
            .output()
            .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
            .unwrap_or(false)
    }

    fn probe_health(&mut self, spec: &CompanionSpec) -> Result<bool, String> {
        match &spec.healthcheck {
            CompanionHealthcheckSpec::Exec { cmd, timeout, .. } => {
                let mut args = Vec::with_capacity(cmd.len() + 2);
                args.push("exec".to_string());
                args.push(spec.runtime.identity());
                args.extend(cmd.iter().cloned());
                match run_with_timeout_in(None, "docker", &args, *timeout) {
                    Ok(()) => Ok(true),
                    Err(why) => Err(why),
                }
            }
            CompanionHealthcheckSpec::Tcp { port, .. } => match supervise::port_state(*port) {
                PortState::Held => Ok(true),
                PortState::Free => Ok(false),
                PortState::Unknown => Err(format!("port {port} probe state unknown")),
            },
            CompanionHealthcheckSpec::DockerHealth { .. } => {
                let out = Command::new("docker")
                    .args([
                        "inspect",
                        "-f",
                        "{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}",
                        &spec.runtime.identity(),
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("failed to run docker inspect: {e}"))?;
                if !out.status.success() {
                    return Err(format!(
                        "docker inspect failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                match String::from_utf8_lossy(&out.stdout).trim() {
                    "healthy" => Ok(true),
                    "starting" => Ok(false),
                    other => Err(format!("docker health status: {other}")),
                }
            }
        }
    }

    fn diagnostics(&mut self, spec: &CompanionSpec) -> Option<String> {
        container_log_tail(&spec.runtime.identity())
    }

    fn stop(&mut self, spec: &CompanionSpec) -> Result<(), String> {
        if let Some(port) = spec.port {
            supervise::stop_and_wait(&spec.runtime, port, Duration::from_secs(15))
                .map_err(|e| e.to_string())
        } else {
            let out = Command::new("docker")
                .args(supervise::remove_container_args(&spec.runtime.identity()))
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("failed to run docker rm -f: {e}"))?;
            if out.status.success() {
                return Ok(());
            }
            let why = String::from_utf8_lossy(&out.stderr);
            if why.contains("No such container") {
                return Ok(());
            }
            Err(format!("docker rm -f failed: {}", why.trim()))
        }
    }
}

/// Start all companions in declaration order, waiting for each companion's healthcheck before
/// starting the next. If any spawn or healthcheck fails, that companion and every already-started
/// one are stopped in reverse order before returning the error.
pub fn start_companions_with<R: CompanionRunner>(
    runner: &mut R,
    specs: &[CompanionSpec],
    mut sleep: impl FnMut(Duration),
) -> Result<Vec<CompanionSpec>, CompanionError> {
    for spec in specs {
        spec.validate()
            .map_err(|error| CompanionError::InvalidSpec {
                name: spec.name.clone(),
                error,
            })?;
    }

    let mut started: Vec<CompanionSpec> = Vec::with_capacity(specs.len());
    for spec in specs {
        if let Some(port) = spec.port {
            if runner.port_snapshot(port) == PortState::Held {
                let _ = stop_companions_with(runner, &started);
                return Err(CompanionError::PortHeld {
                    name: spec.name.clone(),
                    port,
                });
            }
        }
        if let Err(reason) = runner.spawn(spec) {
            // `docker run` can create the container and then fail to start it, which leaves the
            // name taken for every later run in this scope.
            let _ = runner.stop(spec);
            let _ = stop_companions_with(runner, &started);
            return Err(CompanionError::SpawnFailed {
                name: spec.name.clone(),
                reason,
            });
        }
        started.push(spec.clone());

        let (interval, retries) = match &spec.healthcheck {
            CompanionHealthcheckSpec::Exec {
                interval, retries, ..
            }
            | CompanionHealthcheckSpec::Tcp {
                interval, retries, ..
            }
            | CompanionHealthcheckSpec::DockerHealth { interval, retries } => (*interval, *retries),
        };
        let bounded = retries.max(1);
        let mut last_reason = "healthcheck returned not ready".to_string();
        let mut healthy = false;
        for attempt in 1..=bounded {
            if !runner.is_running(spec) {
                let logs = runner.diagnostics(spec);
                let _ = stop_companions_with(runner, &started);
                return Err(CompanionError::ExitedEarly {
                    name: spec.name.clone(),
                    logs,
                });
            }
            match runner.probe_health(spec) {
                Ok(true) => {
                    healthy = true;
                    break;
                }
                Ok(false) => {
                    last_reason = "healthcheck returned not ready".to_string();
                }
                Err(why) => {
                    last_reason = why;
                }
            }
            if attempt < bounded {
                sleep(interval);
            }
        }
        if !healthy {
            let logs = runner.diagnostics(spec);
            let _ = stop_companions_with(runner, &started);
            return Err(CompanionError::NotHealthy {
                name: spec.name.clone(),
                attempts: bounded,
                last_reason,
                logs,
            });
        }
    }
    Ok(started)
}

/// Stop companions in reverse startup order, continuing through all of them even if one fails.
/// Returns a list of `(companion_name, error_message)` for every companion that failed to stop.
pub fn stop_companions_with<R: CompanionRunner>(
    runner: &mut R,
    specs: &[CompanionSpec],
) -> Vec<(String, String)> {
    let mut failures = Vec::new();
    for spec in specs.iter().rev() {
        if let Err(why) = runner.stop(spec) {
            failures.push((spec.name.clone(), why));
        }
    }
    failures
}

/// Start companions on the real Docker daemon.
pub fn start_companions(specs: &[CompanionSpec]) -> Result<Vec<CompanionSpec>, CompanionError> {
    let mut runner = RealCompanionRunner;
    start_companions_with(&mut runner, specs, std::thread::sleep)
}

/// Stop companions in reverse order on the real Docker daemon.
pub fn stop_companions(specs: &[CompanionSpec]) -> Vec<(String, String)> {
    let mut runner = RealCompanionRunner;
    stop_companions_with(&mut runner, specs)
}

/// RAII guard for started companion containers. Calling `stop_all()` explicitly returns any stop
/// errors so the caller can fail the run loudly; dropping the guard without calling `stop_all()`
/// still tears down all companions in reverse order on early returns. Not on a panic: the release
/// profile aborts, so nothing is dropped, and `otb cleanup <run_scope>` is what removes them then.
#[derive(Debug, Default)]
pub struct CompanionGuard {
    specs: Vec<CompanionSpec>,
    stopped: bool,
}

impl CompanionGuard {
    /// Start all companions and wrap them in a guard. On failure, already-started companions have
    /// already been stopped by `start_companions`.
    pub fn start(specs: &[CompanionSpec]) -> Result<Self, CompanionError> {
        let started = start_companions(specs)?;
        Ok(Self {
            specs: started,
            stopped: false,
        })
    }

    /// Stop all guarded companions in reverse order. Idempotent.
    pub fn stop_all(&mut self) -> Vec<(String, String)> {
        if self.stopped || self.specs.is_empty() {
            self.stopped = true;
            return Vec::new();
        }
        self.stopped = true;
        stop_companions(&self.specs)
    }

    pub fn specs(&self) -> &[CompanionSpec] {
        &self.specs
    }
}

impl Drop for CompanionGuard {
    fn drop(&mut self) {
        if !self.stopped && !self.specs.is_empty() {
            for (name, why) in self.stop_all() {
                eprintln!("companion {name:?}: cleanup on drop failed: {why}");
            }
        }
    }
}

/// The `docker ps` filter for one run's containers. The scope is reduced exactly as the label's was
/// (`Runtime::scoped_to_run`), so a run id with a character neither accepts still finds its own.
fn run_label_filter(scope: &str) -> Option<String> {
    crate::manifest::sanitize_run_scope(scope).map(|s| format!("label=otb.run={s}"))
}

/// Remove every container labelled `otb.run=<scope>`, stopping non-companion (gateway) containers
/// first and `otb.role=companion` containers second. Used by `otb cleanup <scope>` and box-level
/// signal traps so an abrupt SIGTERM/SIGINT never leaves orphaned gateway or companion containers.
pub fn cleanup_run_containers(scope: &str) -> Result<Vec<String>, String> {
    let filter = run_label_filter(scope).ok_or_else(|| {
        format!(
            "run scope {scope:?} has no character a container name accepts, so no container is \
             labelled with it"
        )
    })?;
    let out = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            &filter,
            "--format",
            "{{.Names}}\t{{.Label \"otb.role\"}}",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to list containers for run {scope:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "docker ps failed for run {scope:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut gateways = Vec::new();
    let mut companions = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (name, role) = line.split_once('\t').unwrap_or((line, ""));
        if role.trim() == "companion" {
            companions.push(name.trim().to_string());
        } else {
            gateways.push(name.trim().to_string());
        }
    }
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    for name in gateways.into_iter().chain(companions) {
        match Command::new("docker")
            .args(supervise::remove_container_args(&name))
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => removed.push(name),
            Ok(o) => {
                let why = String::from_utf8_lossy(&o.stderr);
                if !why.contains("No such container") {
                    errors.push(format!("{name}: {}", why.trim()));
                }
            }
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docker_spec() -> LaunchSpec {
        LaunchSpec {
            runtime: Runtime::Docker {
                container: "gw-bench".into(),
                run_scope: None,
            },
            kind: LaunchKind::Docker {
                image: "gw:1.0".into(),
                env: vec![("A".into(), "B".into())],
                port: PortMapping::Host,
                mounts: vec![Mount {
                    host_path: "/tmp/gw.yaml".into(),
                    container_path: "/config.yaml".into(),
                    read_only: true,
                }],
                command: vec!["-f".into(), "/config.yaml".into()],
            },
            cores: "0-3".into(),
            port: 8080,
            ready_budget: Duration::from_secs(5),
            boot_backoff: Duration::from_secs(1),
            pre_launch: None,
        }
    }

    fn native_spec() -> LaunchSpec {
        LaunchSpec {
            runtime: Runtime::Native {
                proc_match: "gw-native".into(),
            },
            kind: LaunchKind::Native {
                binary: "/opt/gw/bin/gw-native".into(),
                args: vec!["--port".into(), "8080".into()],
                env: vec![("GW_AUTH".into(), "dummy".into())],
                env_unset: vec![],
            },
            cores: "0-3".into(),
            port: 8080,
            ready_budget: Duration::from_secs(5),
            boot_backoff: Duration::from_secs(1),
            pre_launch: None,
        }
    }

    // ---- native child reaping -----------------------------------------------------------------------

    /// `ps -o state=` reports a zombie as `Z` on both Linux and macOS (unlike `taskset`, which this
    /// test deliberately avoids depending on, so it runs on a contributor's Mac as well as CI). Empty
    /// output (or a nonzero exit) means the OS has no process table entry for that pid at all.
    fn ps_state(pid: u32) -> String {
        Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    // A `Child` a launcher never waits on becomes exactly the zombie this whole mechanism exists to
    // prevent: the process finishes, the OS keeps its exit status pending collection, and nothing
    // ever asks for it. This spawns a real, instantly-exiting process, confirms (as a sanity check on
    // the test itself, not the fix) that it really does sit as a zombie before anyone reaps it, then
    // proves `reap_native_child` collects it.
    #[test]
    fn reap_native_child_collects_a_finished_process_not_just_the_handle() {
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn a real process");
        let pid = child.id();
        let mut slot = Some(child);

        // Give it time to actually exit before anyone has reaped it.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ps_state(pid).contains('Z') && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            ps_state(pid).contains('Z'),
            "test precondition: the process must sit as a zombie before it is reaped, ps state was {:?}",
            ps_state(pid)
        );

        reap_native_child(&mut slot, true);

        assert!(slot.is_none(), "the slot must be cleared once reaped");
        assert!(
            ps_state(pid).is_empty(),
            "the zombie must be gone from the process table after reaping, ps state was {:?}",
            ps_state(pid)
        );
    }

    // THE STOP CAN MISS A LIVE CHILD: one whose command line does not match and which never bound the
    // port reads as stopped, and a bare `wait` on it then never returned.
    #[test]
    fn reaping_a_child_the_stop_missed_kills_it_instead_of_waiting_forever() {
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn a real process");
        let pid = child.id();
        let mut slot = Some(child);
        let started = Instant::now();
        reap_native_child(&mut slot, true);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "it waited the child out instead of ending it"
        );
        assert!(slot.is_none(), "the slot must be cleared once reaped");
        assert!(ps_state(pid).is_empty(), "the child must be gone");
    }

    // ---- the environment and the log of a launch ---------------------------------------------------

    // A NAME BOTH REMOVED AND SET ENDS UP SET. Removal used to run last, so an env file replacing an
    // inherited PORT started the gateway with none, and one could strip the pinned thread counts.
    #[test]
    fn a_variable_both_removed_and_set_reaches_the_child_set() {
        let mut spec = native_spec();
        spec.kind = LaunchKind::Native {
            binary: "/opt/gw/bin/gw-native".into(),
            args: vec![],
            env: vec![("PORT".into(), "8080".into())],
            env_unset: vec!["PORT".into(), "INHERITED".into()],
        };
        let cmd = native_command(&build_invocation(&spec));
        let vars: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(
            vars.contains(&("PORT".to_string(), Some("8080".to_string()))),
            "{vars:?}"
        );
        assert!(
            vars.contains(&("INHERITED".to_string(), None)),
            "a name only removed stays removed: {vars:?}"
        );
    }

    // DOCKER'S OWN COMPLAINT IS NOT THE GATEWAY'S LOG. Returned as text, "No such container" replaced
    // the config error an earlier attempt had printed.
    #[test]
    fn a_failed_docker_logs_call_yields_no_diagnostics() {
        let sh = |script: &str| {
            Command::new("/bin/sh")
                .args(["-c", script])
                .output()
                .expect("run a real shell")
        };
        assert_eq!(
            logged_text(&sh("echo 'No such container: gw' >&2; exit 1")),
            None
        );
        assert_eq!(
            logged_text(&sh("echo booting; echo 'bad config' >&2")),
            Some("booting\nbad config".to_string()),
            "both streams of a log that was read"
        );
        assert_eq!(logged_text(&sh("true")), None, "an empty log says nothing");
    }

    // ---- commands run in the gateway's own directory -----------------------------------------------

    fn scratch(name: &str) -> std::path::PathBuf {
        // Shell-safe by construction: this path is interpolated into a `/bin/sh -c` line below, and
        // a thread id (`ThreadId(7)`) would put parentheses into it.
        let dir =
            std::env::temp_dir().join(format!("otb-launch-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    // THE DEFECT: a `commands` line is transcribed from a gateway's own docs and writes relative
    // paths (`> .minted-auth` is the one that already matters). Run with the engine's inherited cwd,
    // that artifact landed wherever otb was started from, and `resolve_minted_auth` - which reads
    // `<gw_dir>/.minted-auth` - never saw it, so the run silently authenticated with the manifest's
    // placeholder.
    #[test]
    fn a_commands_line_writes_its_relative_artifact_into_the_gateway_directory() {
        let dir = scratch("cwd");
        run_line_in(
            Some(&dir),
            "printf 'sk-minted-123' > .minted-auth",
            Duration::from_secs(10),
        )
        .expect("the line runs");
        assert_eq!(
            std::fs::read_to_string(dir.join(".minted-auth")).unwrap(),
            "sk-minted-123",
            "the credential must land in the gateway directory, not in the engine's cwd"
        );
    }

    // A LINE THAT HANGS MUST NOT LEAVE ITS GRANDCHILDREN RUNNING. Killing only the spawned shell let
    // a backgrounded curl or `docker exec` outlive the timeout and keep configuring the gateway after
    // the timeout had been reported and measurement had moved on - a gateway reconfigured mid-window
    // is not the gateway that was measured.
    #[test]
    fn a_timed_out_commands_line_takes_its_grandchildren_with_it() {
        let dir = scratch("tree-kill");
        let marker = dir.join("grandchild-survived");
        // The shell backgrounds a grandchild that would touch the marker a second from now, then
        // waits. `child.kill()` alone reaches the shell only; the grandchild goes on to write.
        let line = format!(
            "/bin/sh -c 'sleep 1; touch {}' & wait",
            marker.to_string_lossy()
        );
        let err = run_line_in(Some(&dir), &line, Duration::from_millis(250))
            .expect_err("the line must time out");
        assert!(err.contains("timed out"), "{err}");

        std::thread::sleep(Duration::from_millis(2500));
        assert!(
            !marker.exists(),
            "a grandchild of the timed-out line survived the kill and went on working"
        );
    }

    // ---- required: container argument construction ------------------------------------------------

    #[test]
    fn container_args_include_name_image_env_port_mapping_and_pinning() {
        let inv = build_invocation(&docker_spec());
        assert_eq!(inv.program, "docker");
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--name".to_string(), "gw-bench".to_string()]),
            "{:?}",
            inv.args
        );
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--network".to_string(), "host".to_string()]),
            "{:?}",
            inv.args
        );
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--cpuset-cpus".to_string(), "0-3".to_string()]),
            "cpu pinning must be present: {:?}",
            inv.args
        );
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["-e".to_string(), "A=B".to_string()]),
            "{:?}",
            inv.args
        );
        assert!(
            inv.args.contains(&"gw:1.0".to_string()),
            "the image must appear: {:?}",
            inv.args
        );
        // The container name comes from spec.runtime.identity(), the same identity the memory
        // readers and the stop path take: there is no second name to disagree with it.
        assert_eq!(
            Runtime::Docker {
                container: "gw-bench".into(),
                run_scope: None,
            }
            .identity(),
            "gw-bench"
        );
    }

    // A RUN-SCOPED NAME, AND LABELS SO THE RUN CAN STILL FIND ITS OWN. Two overlapping runs of the
    // same gateway used to name one container, so the second run's retry-loop `docker rm -f` deleted
    // the first run's container mid-measurement.
    #[test]
    fn a_containers_name_is_scoped_to_the_run_that_created_it() {
        let mut spec = docker_spec();
        spec.runtime = spec.runtime.scoped_to_run("run-7");
        let inv = build_invocation(&spec);
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--name".to_string(), "gw-bench-run-7".to_string()]),
            "{:?}",
            inv.args
        );
        assert!(
            !inv.args.contains(&"gw-bench".to_string()),
            "the unscoped name must not be what gets created: {:?}",
            inv.args
        );
        // The stop path targets this same identity, so teardown removes its own container and only
        // its own; the labels are how a cross-run sweep finds them without parsing names.
        assert_eq!(spec.runtime.identity(), "gw-bench-run-7");
        assert!(inv
            .args
            .windows(2)
            .any(|w| w == ["--label".to_string(), "otb.run=run-7".to_string()]));
        assert!(inv
            .args
            .windows(2)
            .any(|w| w == ["--label".to_string(), "otb.gateway=gw-bench".to_string()]));
    }

    // THE CLEANUP FILTER AND THE LABEL ARE ONE STRING. Containers are labelled with the reduced run id;
    // filtering on the raw one matched nothing and reported success with everything still running.
    #[test]
    fn cleanup_filters_on_the_label_the_containers_were_given() {
        for run_id in [
            "20260729-101500-4242",
            "nightly/8x6",
            "pr#37",
            " run-7 ",
            "-x-",
        ] {
            let mut spec = docker_spec();
            spec.runtime = spec.runtime.scoped_to_run(run_id);
            let args = build_invocation(&spec).args;
            let label = args
                .iter()
                .find(|a| a.starts_with("otb.run="))
                .expect("a scoped container carries its run label");
            assert_eq!(
                run_label_filter(run_id),
                Some(format!("label={label}")),
                "{run_id:?}"
            );
        }
        // An id that reduces to nothing labels nothing, and is refused before docker is asked.
        for run_id in ["", "  ", "///", "--"] {
            let err = cleanup_run_containers(run_id).expect_err("it names no run");
            assert!(
                err.contains("no container is labelled"),
                "{run_id:?}: {err}"
            );
        }
    }

    #[test]
    fn a_published_port_mapping_emits_a_dash_p_flag_instead_of_host_networking() {
        let mut spec = docker_spec();
        spec.kind = LaunchKind::Docker {
            image: "gw:1.0".into(),
            env: vec![],
            port: PortMapping::Published {
                host: 8080,
                container: 9090,
            },
            mounts: vec![],
            command: vec![],
        };
        let inv = build_invocation(&spec);
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["-p".to_string(), "8080:9090".to_string()]),
            "{:?}",
            inv.args
        );
        assert!(!inv.args.contains(&"--network".to_string()));
    }

    // ---- required: native argument construction ---------------------------------------------------

    #[test]
    fn native_args_include_binary_args_and_pinning() {
        let inv = build_invocation(&native_spec());
        assert_eq!(inv.program, "taskset");
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["-c".to_string(), "0-3".to_string()]),
            "cpu pinning must be present: {:?}",
            inv.args
        );
        assert!(inv.args.contains(&"/opt/gw/bin/gw-native".to_string()));
        assert!(inv.args.contains(&"--port".to_string()));
        assert!(inv.args.contains(&"8080".to_string()));
        assert_eq!(inv.env, vec![("GW_AUTH".to_string(), "dummy".to_string())]);
    }

    // ---- fake launcher for the retry/readiness loop -----------------------------------------------

    struct FakeLauncher {
        ready_script: Vec<bool>,
        spawn_calls: u32,
        stop_calls: u32,
        pre_launch_calls: u32,
        pre_launch_result: Result<(), String>,
        port_state: PortState,
        /// Consumed one per `port_snapshot` before falling back to `port_state`.
        port_script: Vec<PortState>,
    }

    impl FakeLauncher {
        fn ready_after(script: Vec<bool>) -> Self {
            FakeLauncher {
                ready_script: script,
                spawn_calls: 0,
                stop_calls: 0,
                pre_launch_calls: 0,
                pre_launch_result: Ok(()),
                port_state: PortState::Unknown,
                port_script: Vec::new(),
            }
        }
    }

    impl Launcher for FakeLauncher {
        fn run_pre_launch(&mut self, _step: &PreLaunchStep) -> Result<(), String> {
            self.pre_launch_calls += 1;
            self.pre_launch_result.clone()
        }
        fn spawn(&mut self, _spec: &LaunchSpec) -> Result<(), String> {
            self.spawn_calls += 1;
            Ok(())
        }
        fn is_ready(&mut self, _spec: &LaunchSpec) -> bool {
            if self.ready_script.is_empty() {
                false
            } else {
                self.ready_script.remove(0)
            }
        }
        fn stop(&mut self, _spec: &LaunchSpec) {
            self.stop_calls += 1;
        }
        fn port_snapshot(&mut self, _spec: &LaunchSpec) -> PortState {
            if self.port_script.is_empty() {
                self.port_state
            } else {
                self.port_script.remove(0)
            }
        }
    }

    fn no_sleep(_: Duration) {}

    // ---- required: ready on the first attempt costs exactly one attempt ---------------------------

    #[test]
    fn ready_on_first_attempt_launches_with_exactly_one_attempt() {
        let mut fake = FakeLauncher::ready_after(vec![true]);
        let spec = docker_spec();
        let launched = launch_with(&mut fake, &spec, 3, no_sleep).unwrap();
        assert_eq!(launched.attempts, 1);
        assert_eq!(fake.spawn_calls, 1);
        assert_eq!(
            fake.stop_calls, 0,
            "a successful first attempt has nothing to clean up"
        );
    }

    // ---- required: ready on the third attempt succeeds, asserting three attempts happened ---------

    #[test]
    fn ready_on_third_attempt_succeeds_after_exactly_three_attempts() {
        let mut fake = FakeLauncher::ready_after(vec![false, false, true]);
        let spec = docker_spec();
        let mut sleeps = 0u32;
        let launched = launch_with(&mut fake, &spec, 3, |_| sleeps += 1).unwrap();
        assert_eq!(launched.attempts, 3);
        assert_eq!(fake.spawn_calls, 3);
        assert_eq!(
            fake.stop_calls, 2,
            "the two failed attempts are cleaned up before the next try"
        );
        assert_eq!(
            sleeps, 2,
            "backoff happens between attempts, not after the final success"
        );
    }

    // THE DEFECT: readiness is "something answers on the port", and nothing checked the port was
    // free first. A survivor kept answering, the fresh gateway died on EADDRINUSE, and `launch`
    // returned `Launched` - so the grid measured the survivor under this launch's name. A port already
    // held before the spawn is refused, every attempt, and the reason travels in the error.
    #[test]
    fn an_attempt_never_spawns_onto_a_port_something_else_already_holds() {
        let mut fake = FakeLauncher::ready_after(vec![true, true, true]);
        fake.port_state = PortState::Held;
        let err = launch_with(&mut fake, &docker_spec(), 3, no_sleep)
            .expect_err("a port held by something else must never read as this launch being ready");
        assert_eq!(
            fake.spawn_calls, 0,
            "nothing may be spawned onto a held port"
        );
        let LaunchError::NeverReady {
            attempts,
            last_port_state,
            last_spawn_error,
            ..
        } = &err
        else {
            panic!("expected NeverReady, got {err:?}");
        };
        assert_eq!(*attempts, 3);
        assert_eq!(*last_port_state, PortState::Held);
        assert!(
            last_spawn_error
                .as_deref()
                .is_some_and(|w| w.contains("already held")),
            "the refusal must say why: {err}"
        );
    }

    // The check is per attempt: a survivor that releases the port between attempts lets the next
    // one spawn and come up normally. `Unknown` is not a refusal.
    #[test]
    fn a_port_that_frees_up_between_attempts_is_used() {
        let mut fake = FakeLauncher::ready_after(vec![true]);
        fake.port_script = vec![PortState::Held, PortState::Unknown];
        let launched = launch_with(&mut fake, &docker_spec(), 3, no_sleep).expect("it comes up");
        assert_eq!(launched.attempts, 2);
        assert_eq!(
            fake.spawn_calls, 1,
            "only the attempt with a free port spawns"
        );
    }

    // THE REASON IS THE LAST ATTEMPT'S: a held-port refusal on attempt 1 must not be reported for an
    // attempt 2 that spawned cleanly and then never came up.
    #[test]
    fn a_later_clean_spawn_clears_an_earlier_refusal() {
        let mut fake = FakeLauncher::ready_after(vec![false]);
        fake.port_script = vec![PortState::Held, PortState::Free];
        fake.port_state = PortState::Free;
        let err = launch_with(&mut fake, &docker_spec(), 2, no_sleep).expect_err("never ready");
        let LaunchError::NeverReady {
            last_spawn_error, ..
        } = &err
        else {
            panic!("expected NeverReady, got {err:?}");
        };
        assert_eq!(fake.spawn_calls, 1);
        assert_eq!(last_spawn_error, &None, "{err}");
    }

    // ---- required: a gateway never ready exhausts the bound with a typed error, never success -----

    #[test]
    fn never_ready_exhausts_the_bound_and_returns_a_typed_error() {
        let mut fake = FakeLauncher::ready_after(vec![false, false, false]);
        fake.port_state = PortState::Free;
        let spec = docker_spec();
        let err = launch_with(&mut fake, &spec, 3, no_sleep).unwrap_err();
        assert_eq!(
            err,
            LaunchError::NeverReady {
                attempts: 3,
                last_port_state: PortState::Free,
                last_spawn_error: None,
                last_output: None
            }
        );
        assert_eq!(
            fake.spawn_calls, 3,
            "the bound must be respected exactly, not exceeded"
        );
    }

    // ---- required: a failing pre-launch step aborts loudly and the gateway is never started --------

    #[test]
    fn a_failing_pre_launch_step_aborts_before_any_spawn() {
        let mut fake = FakeLauncher::ready_after(vec![true]);
        fake.pre_launch_result = Err("build failed".to_string());
        let mut spec = docker_spec();
        spec.pre_launch = Some(PreLaunchStep {
            command: "cargo".into(),
            args: vec!["build".into(), "--release".into()],
            timeout: Duration::from_secs(60),
        });
        let err = launch_with(&mut fake, &spec, 3, no_sleep).unwrap_err();
        assert_eq!(
            err,
            LaunchError::PreLaunchFailed {
                command: "cargo".to_string(),
                reason: "build failed".to_string()
            }
        );
        assert_eq!(fake.pre_launch_calls, 1);
        assert_eq!(
            fake.spawn_calls, 0,
            "the gateway must never be started when the pre-launch step fails"
        );
    }

    // ---- required: a spec with no cpu pinning is rejected ------------------------------------------

    #[test]
    fn a_spec_with_no_cpu_pinning_is_rejected() {
        let mut fake = FakeLauncher::ready_after(vec![true]);
        let mut spec = docker_spec();
        spec.cores = "".into();
        let err = launch_with(&mut fake, &spec, 3, no_sleep).unwrap_err();
        assert_eq!(err, LaunchError::InvalidSpec(SpecError::NoCpuPinning));
        assert_eq!(
            fake.spawn_calls, 0,
            "an unpinned spec must never reach a spawn attempt"
        );

        let mut whitespace_only = docker_spec();
        whitespace_only.cores = "   ".into();
        assert_eq!(whitespace_only.validate(), Err(SpecError::NoCpuPinning));
    }

    #[test]
    fn a_spec_with_cpu_pinning_and_a_declared_identity_validates() {
        assert!(docker_spec().validate().is_ok());
        assert!(native_spec().validate().is_ok());
    }

    // ---- required: the stop identity equals Runtime::identity() for both runtime kinds ------------

    #[test]
    fn the_stop_identity_equals_runtime_identity_for_docker() {
        let spec = docker_spec();
        // RealLauncher::stop calls supervise::stop_and_wait(&spec.runtime, ...) directly, and
        // build_invocation's --name comes from the same spec.runtime.identity(): there is no
        // second field either could read a different name from.
        assert_eq!(spec.runtime.identity(), "gw-bench");
        let inv = build_invocation(&spec);
        assert!(inv
            .args
            .windows(2)
            .any(|w| w == ["--name".to_string(), spec.runtime.identity().to_string()]));
    }

    #[test]
    fn the_stop_identity_equals_runtime_identity_for_native() {
        let spec = native_spec();
        assert_eq!(spec.runtime.identity(), "gw-native");
        // The native launch's proc_match need not equal the exact binary path (a substring is all
        // pgrep -f needs), but it must be the SAME string stop_and_wait would be handed: there is
        // no separate "stop name" field on LaunchSpec at all, only runtime.
        assert!(matches!(spec.runtime, Runtime::Native { .. }));
    }

    #[test]
    fn validate_rejects_an_empty_image_or_binary() {
        let mut d = docker_spec();
        d.kind = LaunchKind::Docker {
            image: "  ".into(),
            env: vec![],
            port: PortMapping::Host,
            mounts: vec![],
            command: vec![],
        };
        assert_eq!(d.validate(), Err(SpecError::Empty("image")));

        let mut n = native_spec();
        n.kind = LaunchKind::Native {
            binary: " ".into(),
            args: vec![],
            env: vec![],
            env_unset: vec![],
        };
        assert_eq!(n.validate(), Err(SpecError::Empty("binary")));
    }

    #[test]
    fn validate_rejects_a_zero_port() {
        let mut spec = docker_spec();
        spec.port = 0;
        assert_eq!(spec.validate(), Err(SpecError::BadPort));
    }

    #[test]
    fn a_zero_attempt_bound_is_treated_as_one_not_a_way_to_skip_trying() {
        let mut fake = FakeLauncher::ready_after(vec![true]);
        let launched = launch_with(&mut fake, &docker_spec(), 0, no_sleep).unwrap();
        assert_eq!(launched.attempts, 1);
        assert_eq!(fake.spawn_calls, 1);
    }

    // THE EVIDENCE MUST OUTLIVE THE TEARDOWN.
    //
    // A failed attempt is torn down before the next one, and for docker that teardown is `rm -f`,
    // which takes the container's log with it. Without reading the log BEFORE that stop, a config
    // typo, a rejected mount and an unsupported flag would all surface identically as "never became
    // ready; last port state: Free", so the launcher reads the log first and the reason travels in
    // the error.
    #[test]
    fn a_gateway_that_never_came_up_carries_what_it_said_before_it_died() {
        struct Dying {
            said: &'static str,
            stopped: bool,
        }
        impl Launcher for Dying {
            fn run_pre_launch(&mut self, _s: &PreLaunchStep) -> Result<(), String> {
                Ok(())
            }
            fn spawn(&mut self, _s: &LaunchSpec) -> Result<(), String> {
                // A fresh container, so a fresh log: this is what makes reading it after the
                // teardown look like it works on a retry and fail on the last attempt.
                self.stopped = false;
                Ok(())
            }
            fn is_ready(&mut self, _s: &LaunchSpec) -> bool {
                false
            }
            fn stop(&mut self, _s: &LaunchSpec) {
                // Once stopped, the log is gone. Reading it after this point is the defect.
                self.stopped = true;
            }
            fn port_snapshot(&mut self, _s: &LaunchSpec) -> PortState {
                PortState::Free
            }
            fn diagnostics(&mut self, _s: &LaunchSpec) -> Option<String> {
                if self.stopped {
                    return None;
                }
                Some(self.said.to_string())
            }
        }
        let mut l = Dying {
            said: "config: unknown field `nope`",
            stopped: false,
        };
        let err = launch(&mut l, &docker_spec(), 2).expect_err("it never becomes ready");
        let LaunchError::NeverReady { last_output, .. } = &err else {
            panic!("expected NeverReady, got {err:?}");
        };
        assert_eq!(
            last_output.as_deref(),
            Some("config: unknown field `nope`"),
            "the gateway's own explanation must survive the teardown"
        );
        assert!(
            format!("{err}").contains("unknown field"),
            "and it must reach the operator in the rendered message"
        );
    }

    // ---- companion containers: strict core pinning, ordering, healthchecks, reverse teardown ----

    fn companion(name: &str, container: &str, port: Option<u16>, cores: &str) -> CompanionSpec {
        CompanionSpec {
            name: name.into(),
            gateway_identity: "gw-bench".into(),
            runtime: Runtime::Docker {
                container: container.into(),
                run_scope: Some("run42".into()),
            },
            image: format!("{name}:1.0@sha256:deadbeef"),
            cores: cores.into(),
            port,
            env: vec![("FOO".into(), "bar".into())],
            mounts: vec![],
            command: vec![],
            healthcheck: CompanionHealthcheckSpec::Exec {
                cmd: vec!["true".into()],
                interval: Duration::from_secs(1),
                timeout: Duration::from_secs(5),
                retries: 3,
            },
        }
    }

    #[test]
    fn companion_invocation_pins_strictly_to_gateway_cores_and_labels_run_scope() {
        let spec = companion("db", "gw-db-bench", Some(5432), "0-3");
        let inv = build_companion_invocation(&spec);
        assert_eq!(inv.program, "docker");
        assert!(
            inv.args.windows(2).any(|w| w == ["--cpuset-cpus", "0-3"]),
            "companion must be pinned to the gateway's cores: {:?}",
            inv.args
        );
        assert!(
            inv.args.windows(2).any(|w| w == ["--network", "host"]),
            "companion must use host networking: {:?}",
            inv.args
        );
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--name", "gw-db-bench-run42"]),
            "companion name must be run-scoped: {:?}",
            inv.args
        );
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--label", "otb.gateway=gw-bench"]),
            "{:?}",
            inv.args
        );
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--label", "otb.companion=db"]),
            "{:?}",
            inv.args
        );
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--label", "otb.role=companion"]),
            "{:?}",
            inv.args
        );
        assert!(
            inv.args
                .windows(2)
                .any(|w| w == ["--label", "otb.run=run42"]),
            "{:?}",
            inv.args
        );
    }

    #[test]
    fn companion_without_cpu_pinning_is_refused_before_spawn() {
        let mut runner = FakeCompanionRunner::default();
        let specs = vec![companion("db", "gw-db-bench", Some(5432), "  ")];
        let err = start_companions_with(&mut runner, &specs, |_| {})
            .expect_err("unpinned companion must fail");
        assert_eq!(
            err,
            CompanionError::InvalidSpec {
                name: "db".into(),
                error: SpecError::NoCpuPinning,
            }
        );
        assert!(
            runner.events.is_empty(),
            "nothing may be spawned when pinning is absent"
        );
    }

    #[derive(Default)]
    struct FakeCompanionRunner {
        events: Vec<String>,
        held_ports: Vec<u16>,
        spawn_fail_on: Option<String>,
        exit_early_on: Option<String>,
        health_script: std::collections::BTreeMap<String, Vec<Result<bool, String>>>,
        stop_fail_on: Option<String>,
        logs_by_name: std::collections::BTreeMap<String, String>,
    }

    impl CompanionRunner for FakeCompanionRunner {
        fn port_snapshot(&mut self, port: u16) -> PortState {
            if self.held_ports.contains(&port) {
                PortState::Held
            } else {
                PortState::Free
            }
        }
        fn spawn(&mut self, spec: &CompanionSpec) -> Result<(), String> {
            self.events
                .push(format!("spawn:{}:{}", spec.name, spec.cores));
            if self.spawn_fail_on.as_deref() == Some(spec.name.as_str()) {
                return Err("daemon refused".into());
            }
            Ok(())
        }
        fn is_running(&mut self, spec: &CompanionSpec) -> bool {
            self.exit_early_on.as_deref() != Some(spec.name.as_str())
        }
        fn probe_health(&mut self, spec: &CompanionSpec) -> Result<bool, String> {
            self.events.push(format!("health:{}", spec.name));
            if let Some(script) = self.health_script.get_mut(&spec.name) {
                if !script.is_empty() {
                    return script.remove(0);
                }
            }
            Ok(true)
        }
        fn diagnostics(&mut self, spec: &CompanionSpec) -> Option<String> {
            self.logs_by_name.get(&spec.name).cloned()
        }
        fn stop(&mut self, spec: &CompanionSpec) -> Result<(), String> {
            self.events.push(format!("stop:{}", spec.name));
            if self.stop_fail_on.as_deref() == Some(spec.name.as_str()) {
                return Err("still running".into());
            }
            Ok(())
        }
    }

    #[test]
    fn companions_start_in_order_wait_for_health_and_stop_in_reverse_order() {
        let mut runner = FakeCompanionRunner::default();
        runner.health_script.insert(
            "db".into(),
            vec![Ok(false), Err("starting up".into()), Ok(true)],
        );
        runner.health_script.insert("cache".into(), vec![Ok(true)]);
        let specs = vec![
            companion("db", "gw-db-bench", Some(5432), "0-3"),
            companion("cache", "gw-cache-bench", Some(6379), "0-3"),
        ];
        let mut sleeps = 0u32;
        let started =
            start_companions_with(&mut runner, &specs, |_| sleeps += 1).expect("both healthy");
        assert_eq!(started.len(), 2);
        assert_eq!(sleeps, 2, "two sleeps between three db health probes");
        assert_eq!(
            runner.events,
            vec![
                "spawn:db:0-3",
                "health:db",
                "health:db",
                "health:db",
                "spawn:cache:0-3",
                "health:cache",
            ]
        );

        runner.events.clear();
        let errs = stop_companions_with(&mut runner, &started);
        assert!(errs.is_empty());
        assert_eq!(runner.events, vec!["stop:cache", "stop:db"]);
    }

    #[test]
    fn second_companion_health_failure_tears_down_both_in_reverse_order() {
        let mut runner = FakeCompanionRunner::default();
        runner.health_script.insert("db".into(), vec![Ok(true)]);
        runner.health_script.insert(
            "cache".into(),
            vec![
                Err("connection refused".into()),
                Err("connection refused".into()),
                Err("connection refused".into()),
            ],
        );
        runner
            .logs_by_name
            .insert("cache".into(), "fatal: bad config".into());
        let specs = vec![
            companion("db", "gw-db-bench", Some(5432), "0-3"),
            companion("cache", "gw-cache-bench", Some(6379), "0-3"),
        ];
        let err = start_companions_with(&mut runner, &specs, |_| {})
            .expect_err("cache never becomes healthy");
        assert_eq!(
            err,
            CompanionError::NotHealthy {
                name: "cache".into(),
                attempts: 3,
                last_reason: "connection refused".into(),
                logs: Some("fatal: bad config".into()),
            }
        );
        assert_eq!(
            runner.events,
            vec![
                "spawn:db:0-3",
                "health:db",
                "spawn:cache:0-3",
                "health:cache",
                "health:cache",
                "health:cache",
                "stop:cache",
                "stop:db",
            ]
        );
    }

    #[test]
    fn companion_early_exit_aborts_immediately_with_logs_and_cleans_up_earlier_companions() {
        let mut runner = FakeCompanionRunner {
            exit_early_on: Some("cache".into()),
            ..Default::default()
        };
        runner
            .logs_by_name
            .insert("cache".into(), "segfault on boot".into());
        let specs = vec![
            companion("db", "gw-db-bench", Some(5432), "0-3"),
            companion("cache", "gw-cache-bench", Some(6379), "0-3"),
        ];
        let mut sleeps = 0u32;
        let err = start_companions_with(&mut runner, &specs, |_| sleeps += 1)
            .expect_err("exited companion must fail immediately");
        assert_eq!(sleeps, 0, "early exit must not sleep through retry budget");
        assert_eq!(
            err,
            CompanionError::ExitedEarly {
                name: "cache".into(),
                logs: Some("segfault on boot".into()),
            }
        );
        assert_eq!(
            runner.events,
            vec![
                "spawn:db:0-3",
                "health:db",
                "spawn:cache:0-3",
                "stop:cache",
                "stop:db"
            ]
        );
    }

    #[test]
    fn held_companion_port_refuses_spawn_and_stops_earlier_companions() {
        let mut runner = FakeCompanionRunner::default();
        runner.held_ports.push(6379);
        let specs = vec![
            companion("db", "gw-db-bench", Some(5432), "0-3"),
            companion("cache", "gw-cache-bench", Some(6379), "0-3"),
        ];
        let err =
            start_companions_with(&mut runner, &specs, |_| {}).expect_err("held port must fail");
        assert_eq!(
            err,
            CompanionError::PortHeld {
                name: "cache".into(),
                port: 6379,
            }
        );
        assert_eq!(runner.events, vec!["spawn:db:0-3", "health:db", "stop:db"]);
    }

    // A FAILED `docker run` CAN LEAVE ITS CONTAINER BEHIND, created but never started, holding the name.
    #[test]
    fn a_companion_that_fails_to_spawn_is_removed_along_with_the_earlier_ones() {
        let mut runner = FakeCompanionRunner {
            spawn_fail_on: Some("cache".into()),
            ..Default::default()
        };
        let specs = vec![
            companion("db", "gw-db-bench", Some(5432), "0-3"),
            companion("cache", "gw-cache-bench", Some(6379), "0-3"),
        ];
        let err = start_companions_with(&mut runner, &specs, |_| {})
            .expect_err("a refused spawn must fail");
        assert_eq!(
            err,
            CompanionError::SpawnFailed {
                name: "cache".into(),
                reason: "daemon refused".into(),
            }
        );
        assert_eq!(
            runner.events,
            vec![
                "spawn:db:0-3",
                "health:db",
                "spawn:cache:0-3",
                "stop:cache",
                "stop:db"
            ]
        );
    }

    #[test]
    fn stop_companions_continues_stopping_remaining_companions_when_one_fails() {
        let mut runner = FakeCompanionRunner {
            stop_fail_on: Some("cache".into()),
            ..Default::default()
        };
        let specs = vec![
            companion("db", "gw-db-bench", Some(5432), "0-3"),
            companion("cache", "gw-cache-bench", Some(6379), "0-3"),
        ];
        let errs = stop_companions_with(&mut runner, &specs);
        assert_eq!(errs, vec![("cache".into(), "still running".into())]);
        assert_eq!(runner.events, vec!["stop:cache", "stop:db"]);
    }
}
