// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// WHAT A GATEWAY COST, not only what it delivered.
//
// The board could say a gateway served 46,031 rps. It could not say what that cost, and that gap
// produced three real failures on the 2026-07-30 field run:
//
//   1. Peak RPS is a SATURATION number. Once a gateway fills its pinned cores the ladder stops
//      measuring the gateway and starts measuring the box, so a faster build shows no gain at all.
//   2. A saturated run and an unsaturated one looked identical. A ceiling was inferred from the
//      shape of two p99 curves - wrongly, twice - because there was no utilisation figure to check
//      the inference against.
//   3. A swapping box publishes as a slow gateway. Nothing detected major faults, so a RIG problem
//      was attributable to the SUBJECT, which is the one thing this project exists to prevent.
//
// `cpu_us_per_request` is immune to the ceiling: at saturation two gateways deliver the same rps by
// definition, but the one doing less work per request still reads lower. It is also the number that
// maps to money, since a gateway costing half the CPU serves the same traffic on half the instance.
//
// EVERYTHING HERE IS A DELTA ACROSS THE WINDOW, NEVER AN ABSOLUTE. A process's absolute `utime`
// includes its startup, its config parse, and every load window that ran before this one; charging
// that to this window's requests would inflate whichever cell happened to run first and make cell
// order look like a gateway property.
//
// Counters are summed over the same PROCESS TREE `rss.rs` resolves, for the same reason it does: a
// gateway that forks workers keeps its CPU in the children, and a parent-only reading reports a busy
// gateway as idle.

use crate::measurement::{Absent, Measurement};
use crate::rss::{tree_pids, ProcSource};
use std::collections::BTreeMap;

/// Kernel USER_HZ. This is 100 on every Linux ABI regardless of the kernel's internal CONFIG_HZ -
/// the value `/proc/<pid>/stat` reports jiffies in is fixed by the userspace ABI, not by the tick
/// rate the kernel was built with. Hard-coding it avoids a libc dependency for `sysconf(_SC_CLK_TCK)`
/// in a binary that otherwise needs none; if this is ever wrong, cpu figures are off by a constant
/// factor across the whole board and would be caught by the first sanity check against wall time.
const USER_HZ: f64 = 100.0;

/// Raw counters read from one process tree at one instant. Absolute values - with ONE deliberate
/// exception on the way out (`threads_end` publishes a LEVEL, because "how many threads did it hold"
/// is not a question a delta answers; see its own note) only differences of
/// two of these are ever published.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// utime+stime in jiffies, summed across the tree, PLUS each member's cutime+cstime: the CPU of
    /// its children that have already exited and been reaped. Without that, a worker that exits
    /// mid-window takes its whole lifetime of CPU out of the end sample (it moves into its parent's
    /// cutime, which was not read), and a gateway that recycles workers published a cost too low by
    /// exactly the work those workers did.
    pub cpu_jiffies: u64,
    /// Major faults: a page that had to come from disk. NON-ZERO INVALIDATES THE WINDOW - the box
    /// was swapping, and what was measured is the disk, not the gateway.
    pub majflt: u64,
    /// Threads across the tree. Not a rate; sampled for shape (thread-per-connection vs async).
    pub threads: u64,
    /// Context switches. `nonvoluntary` is the interesting one: it means the scheduler took the CPU
    /// away, which is what a saturated core looks like from inside the process.
    pub vol_ctxt: u64,
    pub nonvol_ctxt: u64,
    /// Bytes through read()/write() syscalls (`rchar`/`wchar`), which counts buffered traffic a
    /// gateway copies rather than only what reached a device.
    pub rchar: u64,
    pub wchar: u64,
    /// Which of the counters above NO process in the tree yielded. Such a counter is a 0 in this
    /// struct only because nothing was added to it, and `cost` must publish it as an absence, not as
    /// a measured zero. `Default` is "everything was read", so a sample built by hand states what it
    /// could not read rather than having it assumed.
    pub unread: Unread,
}

/// Which counter families could not be read from any process in the tree. See `Counters::unread`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Unread {
    /// `majflt` from `/proc/<pid>/stat`.
    pub majflt: bool,
    /// `num_threads` from `/proc/<pid>/stat`.
    pub threads: bool,
    /// The context-switch lines of `/proc/<pid>/status`.
    pub ctxt: bool,
    /// `rchar`/`wchar` from `/proc/<pid>/io`, unreadable without matching credentials on some kernels.
    pub io: bool,
}

/// What a window cost, derived from two `Counters` readings and the window's own completed request
/// count. Every field is optional at the type level because a counter can be unreadable on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowCost {
    pub cpu_us: Measurement<f64>,
    pub cpu_us_per_request: Measurement<f64>,
    pub rps_per_cpu_second: Measurement<f64>,
    pub majflt: Measurement<f64>,
    pub threads_end: Measurement<f64>,
    pub nonvol_ctxt_per_request: Measurement<f64>,
    pub vol_ctxt_per_request: Measurement<f64>,
    pub rchar_per_request: Measurement<f64>,
    pub wchar_per_request: Measurement<f64>,
    /// TRUE means the numbers above exist but must not be trusted: the box took major faults during
    /// the window. Published WITH the numbers rather than instead of them, so a reader sees why a row
    /// looks wrong instead of finding a hole where an explanation should be.
    pub swapped: bool,
}

/// Everything this module needs to read, abstracted so the whole thing is testable against fixture
/// text with no live process. `ppid_map`/`status` come from the RSS sampler's trait - the same tree
/// resolution, not a second implementation that could disagree with it.
pub trait CounterSource: ProcSource {
    /// Raw `/proc/<pid>/stat`, or `None` if the pid is gone or unreadable.
    fn stat(&self, pid: u32) -> Option<String>;
    /// Raw `/proc/<pid>/io`. `None` is ordinary, not exceptional: this file is unreadable without
    /// matching credentials on some kernels, so byte counters are best-effort and their absence must
    /// not take the CPU figure down with them.
    fn io(&self, _pid: u32) -> Option<String> {
        None
    }
}

/// The real filesystem. `RealProc` already implements the tree half of this (`ppid_map`/`status`)
/// for the RSS sampler, so extending it here keeps ONE resolution of "which processes are the
/// gateway" rather than a second one that could drift from it.
impl CounterSource for crate::rss::RealProc {
    fn stat(&self, pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
    }
    fn io(&self, pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/io")).ok()
    }
}

/// Busy and total jiffies across a SET of cores, from `/proc/stat`.
///
/// THIS IS THE READING THAT SETTLES THE CEILING QUESTION. When two gateways converge on the same
/// peak, the ladder cannot say whether they are equally fast or equally stuck - and on 2026-07-30
/// that was inferred from the shape of two p99 curves, wrongly, twice. Utilisation of the cores the
/// gateway is PINNED to answers it directly: at ~100% the wall is the gateway's own CPU and the peak
/// is a real ceiling; well below it, the wall is somewhere else and the peak means something else.
///
/// Only the pinned cores are summed. The box also runs the mock and the load generator on their own
/// cores, so a machine-wide figure would blend three processes and describe none of them.
pub fn cpu_busy_total<S: SystemStatSource>(source: &S, cores: &[u32]) -> Option<(u64, u64)> {
    let text = source.system_stat()?;
    let mut busy = 0u64;
    let mut total = 0u64;
    let mut seen = false;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let Some(tag) = it.next() else { continue };
        // `cpu` with no index is the machine-wide aggregate and must NOT be summed alongside the
        // per-core lines: counting it would double every core it already contains.
        let Some(idx) = tag.strip_prefix("cpu").and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if !cores.contains(&idx) {
            continue;
        }
        let f: Vec<u64> = it.filter_map(|v| v.parse::<u64>().ok()).collect();
        // user nice system idle iowait irq softirq steal guest guest_nice
        if f.len() < 5 {
            continue;
        }
        seen = true;
        // GUEST AND GUEST_NICE ARE ALREADY INSIDE USER AND NICE (the kernel accounts guest time in
        // both), so only the first eight columns are summed. Summing all ten counted a core's guest
        // time twice in both busy and total. Steal stays in, as it always was: whether hypervisor
        // steal is "busy" for a pinned-core ceiling is a methodology question, not a parse one.
        let sum: u64 = f.iter().take(8).sum();
        // IDLE AND IOWAIT ARE BOTH NOT-BUSY. iowait is a core with nothing to run while a request is
        // outstanding; counting it as busy would report a blocked gateway as a saturated one, which
        // is the opposite of what this measurement exists to distinguish.
        let idle = f[3] + f[4];
        total += sum;
        busy += sum.saturating_sub(idle);
    }
    seen.then_some((busy, total))
}

/// Where the machine-wide CPU table comes from, split out so the arithmetic is fixture-testable.
pub trait SystemStatSource {
    fn system_stat(&self) -> Option<String>;
}

impl SystemStatSource for crate::rss::RealProc {
    fn system_stat(&self) -> Option<String> {
        std::fs::read_to_string("/proc/stat").ok()
    }
}

/// Utilisation of `cores` across a window, as a FRACTION (1.0 = every pinned core fully busy).
///
/// Absent rather than 0 when it cannot be taken, and absent rather than a number when the window
/// advanced no total jiffies at all - a zero-length window has no utilisation, and reporting 0%
/// would say the cores were idle when nothing was actually observed.
pub fn utilisation(start: Option<(u64, u64)>, end: Option<(u64, u64)>) -> Measurement<f64> {
    let (Some((b0, t0)), Some((b1, t1))) = (start, end) else {
        return Measurement::absent_because(
            Absent::NotMeasured,
            "the pinned cores could not be read from /proc/stat, so utilisation is unknown",
        );
    };
    let (Some(db), Some(dt)) = (b1.checked_sub(b0), t1.checked_sub(t0)) else {
        return Measurement::absent_because(
            Absent::HarnessError,
            format!("a /proc/stat counter went backwards across the window (busy {b0} -> {b1}, total {t0} -> {t1})"),
        );
    };
    if dt == 0 {
        return Measurement::absent_because(
            Absent::NotMeasured,
            "the pinned cores advanced no jiffies across this window, so there is no utilisation to report",
        );
    }
    Measurement::Measured(db as f64 / dt as f64)
}

/// Parse a taskset-style CPU list ("4-7", "0,2,4", "4-5,8") into core indices.
///
/// The gateway's pinning is declared as exactly this string, so utilisation must read the SAME
/// declaration rather than a second list that could disagree with what taskset was actually given.
pub fn parse_cores(spec: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                    // An inverted range is a typo in a manifest, not a request for zero cores; taking
                    // min..=max keeps it meaning what it plainly says.
                    for c in a.min(b)..=a.max(b) {
                        out.push(c);
                    }
                }
            }
            None => {
                if let Ok(c) = part.parse::<u32>() {
                    out.push(c);
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Sample the live process tree rooted at `root_pid`.
pub fn sample_live(root_pid: u32) -> Measurement<Counters> {
    sample(&crate::rss::RealProc, root_pid)
}

/// Sample the live process trees of the gateway and all its companions together.
pub fn sample_live_many(root_pids: &[u32]) -> Measurement<Counters> {
    sample_many(&crate::rss::RealProc, root_pids)
}

/// The field AFTER the command name, by zero-based index into what follows the LAST `)`.
///
/// Indexing from the last `)` rather than by splitting the whole line is not defensive tidiness: a
/// process is free to have `)` and whitespace in its comm, and `/proc/<pid>/stat` does not quote it.
/// Splitting the raw line shifts every field for such a process and would silently read `flags` as
/// `utime`. `rss.rs::read_ppid` locates ppid the same way for the same reason.
///
/// Offsets (stat is 1-based, this index is 0-based over the post-`)` tail):
///   idx 0 = state (f3), 1 = ppid (f4), 9 = majflt (f12), 11 = utime (f14), 12 = stime (f15),
///   13 = cutime (f16), 14 = cstime (f17), 17 = num_threads (f20).
fn stat_field(stat: &str, idx: usize) -> Option<u64> {
    let rparen = stat.rfind(')')?;
    stat[rparen + 1..].split_whitespace().nth(idx)?.parse().ok()
}

/// First numeric token after `<field>:` in `/proc/<pid>/status` or `/proc/<pid>/io`. Missing field,
/// non-numeric value and empty content are all `None` - "could not read", never a zero.
fn labelled_field(text: &str, field: &str) -> Option<u64> {
    let prefix = format!("{field}:");
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

/// Sum every counter across the tree rooted at `root_pid`.
///
/// A pid that cannot be read CONTRIBUTES NOTHING rather than failing the sample: processes legitimately
/// exit mid-scan, and one vanished worker must not void a window. But if NOTHING in the tree was
/// readable, that is an absence with a reason and not a zero - a live tree cannot consume no CPU.
pub fn sample<S: CounterSource>(source: &S, root_pid: u32) -> Measurement<Counters> {
    if root_pid == 0 {
        return Measurement::absent_because(Absent::NotMeasured, "no root pid to sample");
    }
    sample_many(source, &[root_pid])
}

/// Sum every counter across the union of process trees rooted at `root_pids` (deduplicated).
pub fn sample_many<S: CounterSource>(source: &S, root_pids: &[u32]) -> Measurement<Counters> {
    if root_pids.is_empty() || root_pids.contains(&0) {
        return Measurement::absent_because(Absent::NotMeasured, "no root pid to sample");
    }
    let ppid_map: BTreeMap<u32, u32> = source.ppid_map();
    let mut pids = std::collections::BTreeSet::new();
    for &root in root_pids {
        pids.extend(tree_pids(root, &ppid_map));
    }
    let mut acc = Counters::default();
    let mut read_any = false;
    // Per counter family: did ANY process in the tree yield it? One that none did is recorded in
    // `unread`, so it publishes as an absence instead of the 0 it was never added to.
    let (mut got_majflt, mut got_threads, mut got_ctxt, mut got_io) = (false, false, false, false);

    for pid in pids {
        if let Some(stat) = source.stat(pid) {
            // utime+stime are the metric; a stat line we cannot parse contributes nothing.
            if let (Some(u), Some(s)) = (stat_field(&stat, 11), stat_field(&stat, 12)) {
                // Reaped children's CPU (cutime+cstime) rides along; see `Counters::cpu_jiffies`.
                let reaped =
                    stat_field(&stat, 13).unwrap_or(0) + stat_field(&stat, 14).unwrap_or(0);
                acc.cpu_jiffies += u + s + reaped;
                read_any = true;
            }
            if let Some(m) = stat_field(&stat, 9) {
                acc.majflt += m;
                got_majflt = true;
            }
            if let Some(t) = stat_field(&stat, 17) {
                acc.threads += t;
                got_threads = true;
            }
        }
        if let Some(status) = source.status(pid) {
            if let (Some(v), Some(n)) = (
                labelled_field(&status, "voluntary_ctxt_switches"),
                labelled_field(&status, "nonvoluntary_ctxt_switches"),
            ) {
                acc.vol_ctxt += v;
                acc.nonvol_ctxt += n;
                got_ctxt = true;
            }
        }
        if let Some(io) = source.io(pid) {
            if let (Some(r), Some(w)) = (labelled_field(&io, "rchar"), labelled_field(&io, "wchar"))
            {
                acc.rchar += r;
                acc.wchar += w;
                got_io = true;
            }
        }
    }
    acc.unread = Unread {
        majflt: !got_majflt,
        threads: !got_threads,
        ctxt: !got_ctxt,
        io: !got_io,
    };

    if !read_any {
        return Measurement::absent_because(
            Absent::NotMeasured,
            format!("no readable /proc/<pid>/stat in the trees rooted at {root_pids:?}"),
        );
    }
    Measurement::Measured(acc)
}

/// A counter that went BACKWARDS across the window.
///
/// This is the case the natural implementation gets wrong, because it subtracts and publishes a
/// negative. It is not hypothetical: pids are recycled, and a tree whose members changed between the
/// two samples can legitimately total less at the end than at the start. A negative cost is not a
/// small error, it is an impossible number - and by this project's own rule an impossible number is
/// an ENGINE bug, so it must never reach the board.
fn delta(start: u64, end: u64, what: &str) -> Result<u64, String> {
    end.checked_sub(start).ok_or_else(|| {
        format!("{what} went backwards across the window ({start} -> {end}), which means the process tree changed identity (pid reuse); this window cannot be charged")
    })
}

/// Turn two samples plus the window's completed request count into published cost.
///
/// `requests` comes from the window's OWN completed count, never from the published rps: rps is
/// already derived, and deriving cost from a derivation makes one number's error the other's too.
pub fn cost(
    start: &Measurement<Counters>,
    end: &Measurement<Counters>,
    requests: u64,
    window_s: f64,
) -> WindowCost {
    let absent = |a: Absent, m: &str| Measurement::absent_because(a, m.to_string());
    let (Measurement::Measured(a), Measurement::Measured(b)) = (start, end) else {
        let why = "a counter sample for this window was absent, so its cost cannot be derived";
        return WindowCost {
            cpu_us: absent(Absent::NotMeasured, why),
            cpu_us_per_request: absent(Absent::NotMeasured, why),
            rps_per_cpu_second: absent(Absent::NotMeasured, why),
            majflt: absent(Absent::NotMeasured, why),
            threads_end: absent(Absent::NotMeasured, why),
            nonvol_ctxt_per_request: absent(Absent::NotMeasured, why),
            vol_ctxt_per_request: absent(Absent::NotMeasured, why),
            rchar_per_request: absent(Absent::NotMeasured, why),
            wchar_per_request: absent(Absent::NotMeasured, why),
            swapped: false,
        };
    };

    // A backwards counter is a HARNESS failure, not a gateway property: the tree changed identity
    // under us. HarnessError, never a number.
    // A counter neither sample could read is absent for that reason, before any arithmetic: its 0 is
    // the absence of a reading, and a delta of two such zeros is not a measured "none".
    let unread = |a_missing: bool, b_missing: bool, what: &str| -> Option<Measurement<f64>> {
        (a_missing || b_missing).then(|| {
            Measurement::absent_because(
                Absent::NotMeasured,
                format!(
                    "{what} could not be read from /proc for any process in the gateway's tree"
                ),
            )
        })
    };
    let per = |d: Result<u64, String>, what: &str| -> Measurement<f64> {
        match d {
            Err(e) => Measurement::absent_because(Absent::HarnessError, e),
            Ok(_) if requests == 0 => Measurement::absent_because(
                Absent::NotMeasured,
                format!("{what} cannot be charged per request: the window completed 0 requests"),
            ),
            Ok(v) => Measurement::Measured(v as f64 / requests as f64),
        }
    };

    let cpu_j = delta(a.cpu_jiffies, b.cpu_jiffies, "cpu jiffies");
    let cpu_us = match &cpu_j {
        Err(e) => Measurement::absent_because(Absent::HarnessError, e.clone()),
        Ok(j) => Measurement::Measured(*j as f64 / USER_HZ * 1_000_000.0),
    };
    let cpu_us_per_request = match (&cpu_j, requests) {
        (Err(e), _) => Measurement::absent_because(Absent::HarnessError, e.clone()),
        (Ok(_), 0) => absent(
            Absent::NotMeasured,
            "cpu cannot be charged per request: the window completed 0 requests",
        ),
        (Ok(j), n) => Measurement::Measured(*j as f64 / USER_HZ * 1_000_000.0 / n as f64),
    };
    // rps per CPU-second is how an operator sizes a box: requests served per second of CPU burned.
    let rps_per_cpu_second = match (&cpu_j, window_s > 0.0) {
        (Err(e), _) => Measurement::absent_because(Absent::HarnessError, e.clone()),
        (Ok(0), _) => absent(
            Absent::BelowResolution,
            "the window burned less than one jiffy of CPU, which this clock cannot divide by",
        ),
        (Ok(j), true) => Measurement::Measured(requests as f64 / (*j as f64 / USER_HZ)),
        (Ok(_), false) => absent(Absent::NotMeasured, "window length was not positive"),
    };

    let majflt_d = delta(a.majflt, b.majflt, "major faults");
    // Unread faults are not "no faults": `swapped` stays false (nothing was observed), and `majflt`
    // itself says it was not measured.
    let majflt_unread = unread(a.unread.majflt, b.unread.majflt, "major faults");
    let swapped = majflt_unread.is_none() && matches!(majflt_d, Ok(n) if n > 0);
    let ctxt_unread = unread(a.unread.ctxt, b.unread.ctxt, "context switches");
    let io_unread = unread(a.unread.io, b.unread.io, "rchar/wchar");

    WindowCost {
        cpu_us,
        cpu_us_per_request,
        rps_per_cpu_second,
        majflt: majflt_unread.unwrap_or_else(|| match &majflt_d {
            Err(e) => Measurement::absent_because(Absent::HarnessError, e.clone()),
            Ok(n) => Measurement::Measured(*n as f64),
        }),
        // Threads is a LEVEL, not a delta: the question is how many the gateway ran with, not how
        // many it gained. Taken at the end, when the tree is at its most populated.
        threads_end: unread(false, b.unread.threads, "the thread count")
            .unwrap_or(Measurement::Measured(b.threads as f64)),
        nonvol_ctxt_per_request: ctxt_unread.clone().unwrap_or_else(|| {
            per(
                delta(
                    a.nonvol_ctxt,
                    b.nonvol_ctxt,
                    "nonvoluntary context switches",
                ),
                "nonvoluntary context switches",
            )
        }),
        vol_ctxt_per_request: ctxt_unread.unwrap_or_else(|| {
            per(
                delta(a.vol_ctxt, b.vol_ctxt, "voluntary context switches"),
                "voluntary context switches",
            )
        }),
        rchar_per_request: io_unread
            .clone()
            .unwrap_or_else(|| per(delta(a.rchar, b.rchar, "rchar"), "rchar")),
        wchar_per_request: io_unread
            .unwrap_or_else(|| per(delta(a.wchar, b.wchar, "wchar"), "wchar")),
        swapped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Fixture {
        ppids: BTreeMap<u32, u32>,
        stats: BTreeMap<u32, String>,
        statuses: BTreeMap<u32, String>,
        ios: BTreeMap<u32, String>,
    }
    impl ProcSource for Fixture {
        fn ppid_map(&self) -> BTreeMap<u32, u32> {
            self.ppids.clone()
        }
        fn status(&self, pid: u32) -> Option<String> {
            self.statuses.get(&pid).cloned()
        }
    }
    impl CounterSource for Fixture {
        fn stat(&self, pid: u32) -> Option<String> {
            self.stats.get(&pid).cloned()
        }
        fn io(&self, pid: u32) -> Option<String> {
            self.ios.get(&pid).cloned()
        }
    }

    /// A stat line with the real field layout, including a comm containing `)` and a space so the
    /// parser is exercised against the shape that breaks naive splitting.
    fn stat_line(majflt: u64, utime: u64, stime: u64, threads: u64) -> String {
        let mut f = vec!["0".to_string(); 20];
        f[0] = "S".into(); // state
        f[1] = "1".into(); // ppid
        f[9] = majflt.to_string();
        f[11] = utime.to_string();
        f[12] = stime.to_string();
        f[17] = threads.to_string();
        format!("42 (gate way (x)) {}", f.join(" "))
    }

    #[test]
    fn a_comm_containing_parens_and_spaces_does_not_shift_the_fields() {
        let s = stat_line(3, 100, 50, 7);
        assert_eq!(stat_field(&s, 9), Some(3), "majflt");
        assert_eq!(stat_field(&s, 11), Some(100), "utime");
        assert_eq!(stat_field(&s, 12), Some(50), "stime");
        assert_eq!(stat_field(&s, 17), Some(7), "num_threads");
    }

    #[test]
    fn cpu_is_summed_over_the_whole_tree_including_a_child_that_holds_it() {
        // THE CASE A PARENT-ONLY READING GETS WRONG: the parent burns nothing, the worker burns it
        // all, and a parent-only sampler would report a busy gateway as idle.
        let mut f = Fixture::default();
        f.ppids.insert(200, 100);
        f.stats.insert(100, stat_line(0, 0, 0, 1));
        f.stats.insert(200, stat_line(0, 600, 400, 8));
        let Measurement::Measured(c) = sample(&f, 100) else {
            panic!("expected a sample")
        };
        assert_eq!(c.cpu_jiffies, 1000);
        assert_eq!(c.threads, 9);
    }

    #[test]
    fn a_vanished_pid_contributes_nothing_but_does_not_void_the_window() {
        let mut f = Fixture::default();
        f.ppids.insert(200, 100); // 200 is in the tree but its stat is gone (exited mid-scan)
        f.stats.insert(100, stat_line(0, 700, 300, 2));
        let Measurement::Measured(c) = sample(&f, 100) else {
            panic!("a readable root must still yield a sample")
        };
        assert_eq!(c.cpu_jiffies, 1000);
    }

    #[test]
    fn a_tree_with_nothing_readable_is_absent_not_zero() {
        let f = Fixture::default();
        // Assert on the TYPE, not on the debug string: `Absent::NotMeasured` contains the substring
        // "Measured", so a `!contains("Measured")` check fails on a correctly-absent value. That is
        // a test that reports a defect where there is none, which is worse than no test.
        match sample(&f, 100) {
            Measurement::Absent { reason, .. } => assert_eq!(reason, Absent::NotMeasured),
            other => panic!("a live tree cannot consume no CPU; expected absence, got {other:?}"),
        }
    }

    #[test]
    fn pid_zero_is_absent() {
        let f = Fixture::default();
        assert!(matches!(sample(&f, 0), Measurement::Absent { .. }));
    }

    #[test]
    fn cost_divides_by_the_windows_own_request_count() {
        let a = Measurement::Measured(Counters {
            cpu_jiffies: 100,
            ..Default::default()
        });
        let b = Measurement::Measured(Counters {
            cpu_jiffies: 1100,
            ..Default::default()
        });
        // 1000 jiffies = 10 CPU-seconds = 10_000_000 us over 10_000 requests = 1000 us/req
        let c = cost(&a, &b, 10_000, 10.0);
        assert_eq!(c.cpu_us, Measurement::Measured(10_000_000.0));
        assert_eq!(c.cpu_us_per_request, Measurement::Measured(1000.0));
        assert_eq!(c.rps_per_cpu_second, Measurement::Measured(1000.0));
        assert!(!c.swapped);
    }

    #[test]
    fn a_counter_that_goes_backwards_is_a_harness_error_never_a_negative() {
        // PID REUSE. The natural implementation subtracts and publishes a negative CPU time, which is
        // an impossible number - and an impossible number is an engine bug, so it must not ship.
        let a = Measurement::Measured(Counters {
            cpu_jiffies: 5000,
            ..Default::default()
        });
        let b = Measurement::Measured(Counters {
            cpu_jiffies: 10,
            ..Default::default()
        });
        let c = cost(&a, &b, 100, 10.0);
        for m in [&c.cpu_us, &c.cpu_us_per_request, &c.rps_per_cpu_second] {
            match m {
                Measurement::Absent { reason, .. } => {
                    assert_eq!(
                        *reason,
                        Absent::HarnessError,
                        "the rig changed, not the gateway"
                    )
                }
                other => panic!("a backwards counter must not produce a number: {other:?}"),
            }
        }
    }

    #[test]
    fn a_window_with_major_faults_publishes_its_numbers_with_the_flag_set() {
        // The row is DISCLOSED, not dropped: a reader must see why it looks wrong.
        let a = Measurement::Measured(Counters {
            cpu_jiffies: 0,
            majflt: 0,
            ..Default::default()
        });
        let b = Measurement::Measured(Counters {
            cpu_jiffies: 100,
            majflt: 12,
            ..Default::default()
        });
        let c = cost(&a, &b, 1000, 1.0);
        assert!(c.swapped, "major faults must raise the flag");
        assert_eq!(c.majflt, Measurement::Measured(12.0));
        assert!(
            matches!(c.cpu_us_per_request, Measurement::Measured(_)),
            "numbers still published"
        );
    }

    #[test]
    fn zero_requests_cannot_be_divided_by_and_is_absent_not_infinite() {
        let a = Measurement::Measured(Counters {
            cpu_jiffies: 0,
            ..Default::default()
        });
        let b = Measurement::Measured(Counters {
            cpu_jiffies: 500,
            ..Default::default()
        });
        let c = cost(&a, &b, 0, 5.0);
        assert!(matches!(c.cpu_us_per_request, Measurement::Absent { .. }));
        assert!(
            matches!(c.cpu_us, Measurement::Measured(_)),
            "the window still burned CPU"
        );
    }

    #[test]
    fn an_absent_sample_makes_every_derived_field_absent_rather_than_zero() {
        let a: Measurement<Counters> = Measurement::absent_because(Absent::NotMeasured, "gone");
        let b = Measurement::Measured(Counters::default());
        let c = cost(&a, &b, 100, 1.0);
        for m in [&c.cpu_us, &c.cpu_us_per_request, &c.rps_per_cpu_second] {
            assert!(matches!(m, Measurement::Absent { .. }), "got {m:?}");
        }
    }

    #[test]
    fn context_switches_and_byte_counters_are_per_request_deltas() {
        let a = Measurement::Measured(Counters {
            cpu_jiffies: 0,
            nonvol_ctxt: 100,
            vol_ctxt: 200,
            rchar: 1000,
            wchar: 2000,
            ..Default::default()
        });
        let b = Measurement::Measured(Counters {
            cpu_jiffies: 10,
            nonvol_ctxt: 600,
            vol_ctxt: 1200,
            rchar: 11_000,
            wchar: 22_000,
            ..Default::default()
        });
        let c = cost(&a, &b, 100, 1.0);
        assert_eq!(c.nonvol_ctxt_per_request, Measurement::Measured(5.0));
        assert_eq!(c.vol_ctxt_per_request, Measurement::Measured(10.0));
        assert_eq!(c.rchar_per_request, Measurement::Measured(100.0));
        assert_eq!(c.wchar_per_request, Measurement::Measured(200.0));
    }

    struct Stat(String);
    impl SystemStatSource for Stat {
        fn system_stat(&self) -> Option<String> {
            Some(self.0.clone())
        }
    }

    #[test]
    fn only_the_pinned_cores_are_summed_and_the_aggregate_line_is_ignored() {
        // The `cpu` line with no index already CONTAINS every core; summing it beside the per-core
        // lines would double-count the whole machine. The box also runs the mock and the load
        // generator on their own cores, so a machine-wide figure would describe none of the three.
        let s = Stat(
            "cpu  9999 0 9999 9999 0 0 0 0 0 0\n             cpu0 100 0 0 900 0 0 0 0 0 0\n             cpu4 300 0 0 700 0 0 0 0 0 0\n             cpu5 500 0 0 500 0 0 0 0 0 0\n"
                .to_string(),
        );
        // cpu4+cpu5 only: busy 300+500=800, total 1000+1000=2000
        assert_eq!(cpu_busy_total(&s, &[4, 5]), Some((800, 2000)));
    }

    #[test]
    fn iowait_counts_as_not_busy() {
        // A core with nothing to run while a request is outstanding is not a saturated core.
        // Counting iowait as busy would report a BLOCKED gateway as a maxed-out one - the exact
        // opposite of the distinction this measurement exists to make.
        let s = Stat("cpu4 100 0 0 100 800 0 0 0 0 0\n".to_string());
        let (busy, total) = cpu_busy_total(&s, &[4]).expect("readable");
        assert_eq!(total, 1000);
        assert_eq!(busy, 100, "800 jiffies of iowait are idle, not work");
    }

    #[test]
    fn utilisation_is_a_fraction_of_the_pinned_set() {
        // 900 busy of 1000 total across the window = 90% of the pinned cores.
        assert_eq!(
            utilisation(Some((100, 1000)), Some((1000, 2000))),
            Measurement::Measured(0.9)
        );
    }

    #[test]
    fn an_unreadable_or_backwards_or_empty_window_is_absent_not_zero() {
        // Absent, never 0: reporting 0% would claim the cores were idle when nothing was observed.
        assert!(matches!(
            utilisation(None, Some((1, 2))),
            Measurement::Absent { .. }
        ));
        match utilisation(Some((500, 1000)), Some((10, 20))) {
            Measurement::Absent { reason, .. } => assert_eq!(reason, Absent::HarnessError),
            other => panic!("a backwards counter must not produce a number: {other:?}"),
        }
        // A window that advanced no jiffies has no utilisation to report.
        assert!(matches!(
            utilisation(Some((5, 10)), Some((5, 10))),
            Measurement::Absent { .. }
        ));
    }

    #[test]
    fn a_taskset_cpu_list_parses_the_way_taskset_reads_it() {
        assert_eq!(parse_cores("4-7"), vec![4, 5, 6, 7]);
        assert_eq!(parse_cores("0,2,4"), vec![0, 2, 4]);
        assert_eq!(parse_cores("4-5,8"), vec![4, 5, 8]);
        // An inverted range is a manifest typo, not a request for zero cores.
        assert_eq!(parse_cores("7-4"), vec![4, 5, 6, 7]);
        assert_eq!(parse_cores(""), Vec::<u32>::new());
    }

    // THE DEFECT: `sample` only ADDED what it could read, so a tree whose /proc/<pid>/io (or status,
    // or a stat field) was unreadable left a 0 in the struct, and `cost` published rchar/wchar,
    // context switches and threads as Measured(0.0) - a gateway that "never loses the CPU" because
    // we could not look.
    #[test]
    fn a_counter_no_process_yielded_publishes_as_absent_not_zero() {
        let mut f = Fixture::default();
        // stat readable (cpu, faults, threads); status and io unreadable for every pid.
        f.stats.insert(100, stat_line(0, 500, 500, 4));
        let Measurement::Measured(start) = sample(&f, 100) else {
            panic!("cpu is readable, so the sample exists")
        };
        assert!(start.unread.ctxt && start.unread.io);
        assert!(!start.unread.majflt && !start.unread.threads);
        let mut end = start;
        end.cpu_jiffies += 100;
        let c = cost(
            &Measurement::Measured(start),
            &Measurement::Measured(end),
            1000,
            1.0,
        );
        for (name, m) in [
            ("nonvol_ctxt_per_request", &c.nonvol_ctxt_per_request),
            ("vol_ctxt_per_request", &c.vol_ctxt_per_request),
            ("rchar_per_request", &c.rchar_per_request),
            ("wchar_per_request", &c.wchar_per_request),
        ] {
            assert_eq!(
                m.reason(),
                Some(&Absent::NotMeasured),
                "{name} was never read and must not publish as a number: {m:?}"
            );
        }
        assert!(c.cpu_us_per_request.is_measured(), "cpu itself was read");
        assert_eq!(c.threads_end, Measurement::Measured(4.0));
    }

    // Unread major faults are "not observed", never "no faults": the swap flag stays down and the
    // count says why it is missing.
    #[test]
    fn unread_major_faults_are_absent_and_never_raise_or_clear_the_swap_flag_by_accident() {
        let missing = Unread {
            majflt: true,
            threads: true,
            ..Default::default()
        };
        let a = Measurement::Measured(Counters {
            cpu_jiffies: 0,
            unread: missing,
            ..Default::default()
        });
        let b = Measurement::Measured(Counters {
            cpu_jiffies: 100,
            majflt: 5,
            unread: missing,
            ..Default::default()
        });
        let c = cost(&a, &b, 100, 1.0);
        assert_eq!(c.majflt.reason(), Some(&Absent::NotMeasured));
        assert!(!c.swapped);
        assert_eq!(c.threads_end.reason(), Some(&Absent::NotMeasured));
    }

    // A WORKER THAT EXITS MID-WINDOW KEEPS ITS CPU. Once reaped, its utime+stime move into the
    // parent's cutime+cstime; reading only live members' utime+stime dropped its whole lifetime of
    // CPU from the end sample and under-reported the window's cost.
    #[test]
    fn a_reaped_childs_cpu_is_still_counted_through_its_parents_cutime() {
        fn with_reaped(utime: u64, stime: u64, cutime: u64, cstime: u64) -> String {
            let mut f = vec!["0".to_string(); 20];
            f[0] = "S".into();
            f[1] = "1".into();
            f[11] = utime.to_string();
            f[12] = stime.to_string();
            f[13] = cutime.to_string();
            f[14] = cstime.to_string();
            f[17] = "1".into();
            format!("100 (gw) {}", f.join(" "))
        }
        // Start: a parent at 100 jiffies and a live worker at 400.
        let mut before = Fixture::default();
        before.ppids.insert(200, 100);
        before.stats.insert(100, with_reaped(100, 0, 0, 0));
        before.stats.insert(200, with_reaped(400, 0, 0, 0));
        // End: the worker burned 100 more, exited and was reaped - its 500 is now the parent's
        // cutime.
        let mut after = Fixture::default();
        after.stats.insert(100, with_reaped(150, 0, 450, 50));
        let (Measurement::Measured(a), Measurement::Measured(b)) =
            (sample(&before, 100), sample(&after, 100))
        else {
            panic!("both samples are readable")
        };
        assert_eq!(a.cpu_jiffies, 500);
        assert_eq!(
            b.cpu_jiffies, 650,
            "the reaped worker's 500 jiffies must still be in the tree's total"
        );
    }

    // GUEST TIME IS ALREADY INSIDE USER/NICE. Summing all ten /proc/stat columns counted it twice.
    #[test]
    fn guest_columns_are_not_counted_twice() {
        // user 300 (of which guest 200), idle 700: busy 300 of 1000, not 500 of 1200.
        let s = Stat("cpu4 300 0 0 700 0 0 0 0 200 0\n".to_string());
        assert_eq!(cpu_busy_total(&s, &[4]), Some((300, 1000)));
    }

    #[test]
    fn io_is_best_effort_and_its_absence_does_not_take_cpu_down_with_it() {
        // /proc/<pid>/io is unreadable without matching credentials on some kernels. That must cost
        // the byte counters and nothing else.
        let mut f = Fixture::default();
        f.stats.insert(100, stat_line(0, 500, 500, 4));
        let Measurement::Measured(c) = sample(&f, 100) else {
            panic!("cpu must survive")
        };
        assert_eq!(c.cpu_jiffies, 1000);
        assert_eq!(c.rchar, 0);
    }

    #[test]
    fn sample_many_sums_gateway_and_companion_trees_together() {
        let mut f = Fixture::default();
        f.ppids.insert(101, 100);
        f.ppids.insert(201, 200);
        f.stats.insert(100, stat_line(0, 100, 50, 4));
        f.stats.insert(101, stat_line(0, 50, 0, 2));
        f.stats.insert(200, stat_line(1, 200, 100, 8));
        f.stats.insert(201, stat_line(0, 25, 25, 1));
        let Measurement::Measured(c) = sample_many(&f, &[100, 200]) else {
            panic!("expected combined sample");
        };
        assert_eq!(c.cpu_jiffies, 550);
        assert_eq!(c.majflt, 1);
        assert_eq!(c.threads, 15);
    }
}
