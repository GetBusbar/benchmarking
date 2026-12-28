# SPDX-License-Identifier: Apache-2.0
"""Which snapshot files, and which cells of each, the board publishes."""
import glob
import hashlib
import json
import os


def every_cell(_ingress, _egress):
    return True


def _never_published(path, withdrawn):
    with open(path, "rb") as f:
        raw = f.read()
    if hashlib.sha256(raw).hexdigest() in withdrawn:
        return True
    try:
        doc = json.loads(raw)
    except ValueError:
        return False  # the caller reports a file it cannot read
    return isinstance(doc, dict) and doc.get("candidate") is True


def published_snapshots(here):
    """([(path, owns)], missing): owns(ingress, egress) says whether the board takes that cell from that file,
    and missing names the files the board publishes that are not on disk.

    site/data.json names a gateway's base run in snapshot_file; a cell layered in from a newer scoped run
    names its own file in __run. An archived gateway names its final run the same way, unless that run was
    withdrawn. When no gateway on the board names a run, every file it could publish is returned:
    all but withdrawn runs and candidate checks."""
    every = sorted(glob.glob(os.path.join(here, "results", "snapshots", "*.json")))
    try:
        with open(os.path.join(here, "site", "data.json")) as f:
            board = json.load(f)
    except (OSError, ValueError):
        board = {}
    gateways = [g for g in board.get("gateways") or [] if g.get("snapshot_file")]
    if gateways:
        gateways += [g for g in board.get("archived_gateways") or []
                     if g.get("snapshot_file") and not g.get("withdrawn")]
    owners = {}
    for g in gateways:
        base = os.path.basename(g["snapshot_file"])
        layered = {}
        for egress, up in ((g.get("matrix") or {}).get("upstreams") or {}).items():
            for ingress, cell in ((up or {}).get("cells") or {}).items():
                run = ((cell or {}).get("__run") or {}).get("file")
                if run:
                    layered[(ingress, egress)] = os.path.basename(run)
        for name in {base, *layered.values()}:
            owners[name] = lambda ingress, egress, name=name, base=base, layered=layered: (
                layered.get((ingress, egress), base) == name)
    if owners:
        on_disk = {os.path.basename(p): p for p in every}
        keep = [(on_disk[name], owners[name]) for name in sorted(owners) if name in on_disk]
        missing = sorted(name for name in owners if name not in on_disk)
        why = "superseded"
    else:
        listing = os.path.join(here, "results", "withdrawn-runs.json")
        withdrawn = {}
        if os.path.exists(listing):
            with open(listing) as f:
                withdrawn = json.load(f).get("runs") or {}
        keep = [(p, every_cell) for p in every if not _never_published(p, withdrawn)]
        missing = []
        why = "withdrawn or candidate"
    if len(keep) != len(every):
        print(f"checking the {len(keep)} snapshot(s) the board publishes "
              f"({len(every) - len(keep)} {why} file(s) on disk not checked)")
    return keep, missing
