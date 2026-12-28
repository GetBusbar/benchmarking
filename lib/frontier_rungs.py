# SPDX-License-Identifier: Apache-2.0
"""The rungs a snapshot's own engine read its frontier from."""

# These two engines read medians under the older definition text, so only their commit tells.
MEDIAN_ENGINES = frozenset({"91f139a7c1ea84eaa93f57a7d582d477d70c932f",
                            "4b52e696d248f911580fe1bee710c10546d38309"})
MEDIAN_PHRASE = "each concurrency is read as the median of its windows"


def _nth(group, field, index):
    """The value at `index` of the sorted column. A window with no p99 sorts last, as in the engine. Any
    other missing value leaves the rung's missing too: a median over a hole is not re-derivable."""
    known = sorted(w[field] for w in group if isinstance(w.get(field), (int, float)))
    if field != "p99_us" and len(known) < len(group):
        return None
    return known[index] if index < len(known) else None


def rungs_as_read(snapshot, windows):
    """`windows` (dicts of conc, ok, rps, p99_us, fail) as the engine that wrote `snapshot` read them.

    An engine that takes the best single window gets every window back as a rung of its own. One that reads
    medians gets one rung per concurrency, each field its own nearest-rank median, as
    frontier.rs `aggregate_by_concurrency` does. For an even number of windows the engines that state the rule
    take the upper middle of `fail` and `p99_us`; the two that do not state it take the lower one."""
    stated = MEDIAN_PHRASE in ((snapshot.get("definitions") or {}).get("perf.frontier") or "")
    commit = ((snapshot.get("rig") or {}).get("engine") or {}).get("commit")
    if not stated and commit not in MEDIAN_ENGINES:
        return list(windows)
    groups = {}
    for w in windows:
        groups.setdefault(w.get("conc"), []).append(w)
    rungs = []
    for conc, group in groups.items():
        lower = (len(group) - 1) // 2
        worse = len(group) // 2 if stated else lower
        rungs.append({"conc": conc, "ok": _nth(group, "ok", lower), "rps": _nth(group, "rps", lower),
                      "p99_us": _nth(group, "p99_us", worse), "fail": _nth(group, "fail", worse)})
    return rungs
