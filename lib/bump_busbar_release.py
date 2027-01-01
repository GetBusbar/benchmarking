#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Deterministically pin gateways/busbar/{definition,inbound}.json to a released Busbar vX.Y.Z digest.

Used by post-GA release automation (BusbarInc/infra Stage 12a -> GetBusbar/benchmarking) so every
final Busbar release (1.6.0, 1.6.1, 1.7.0, ...) pins an exact digest-locked Docker Hub image and
enables the 1.6+ ag-ui / ui-message-stream ingress rows without hand-editing JSON.

Usage:
  python3 lib/bump_busbar_release.py --version 1.6.0 --digest sha256:<64-hex>
  python3 lib/bump_busbar_release.py --version 1.6.0 --resolve-docker
  python3 lib/bump_busbar_release.py --version 1.6.0 --digest sha256:<64-hex> --dry-run
"""
from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.request
from pathlib import Path

SEMVER_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)$")
DIGEST_RE = re.compile(r"^sha256:([0-9a-f]{64})$")
IMAGE_RE = re.compile(r"^getbusbar/busbar:(\d+\.\d+\.\d+)@sha256:([0-9a-f]{64})$")

IDX_ACCEPT = (
    "application/vnd.oci.image.index.v1+json,"
    "application/vnd.docker.distribution.manifest.list.v2+json,"
    "application/vnd.oci.image.manifest.v1+json,"
    "application/vnd.docker.distribution.manifest.v2+json"
)


class BumpError(ValueError):
    """Raised when inputs fail closed validation."""


def parse_semver(raw: str) -> tuple[str, tuple[int, int, int]]:
    m = SEMVER_RE.fullmatch(str(raw or "").strip())
    if not m:
        raise BumpError(f"invalid final semver {raw!r}: expected X.Y.Z (no RC suffix)")
    nums = (int(m.group(1)), int(m.group(2)), int(m.group(3)))
    return f"{nums[0]}.{nums[1]}.{nums[2]}", nums


def validate_digest(raw: str) -> str:
    val = str(raw or "").strip().lower()
    if not val.startswith("sha256:") and re.fullmatch(r"[0-9a-f]{64}", val):
        val = f"sha256:{val}"
    if not DIGEST_RE.fullmatch(val):
        raise BumpError(f"invalid digest {raw!r}: expected sha256:<64 lowercase hex>")
    return val


def resolve_docker_digest(version: str, repo: str = "getbusbar/busbar") -> str:
    """Resolve the multi-arch manifest list digest for getbusbar/busbar:<version> on Docker Hub."""
    clean_ver, _ = parse_semver(version)
    tok_url = f"https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull"
    with urllib.request.urlopen(tok_url, timeout=30) as resp:
        tok = json.load(resp)["token"]
    req = urllib.request.Request(
        f"https://registry-1.docker.io/v2/{repo}/manifests/{clean_ver}",
        headers={"Authorization": f"Bearer {tok}", "Accept": IDX_ACCEPT},
        method="HEAD",
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        digest = (resp.headers.get("Docker-Content-Digest") or "").strip().lower()
    return validate_digest(digest)


def bump_busbar_files(
    repo_root: Path,
    version: str,
    digest: str,
    *,
    dry_run: bool = False,
) -> dict[str, object]:
    clean_ver, ver_tuple = parse_semver(version)
    clean_digest = validate_digest(digest)
    target_image = f"getbusbar/busbar:{clean_ver}@{clean_digest}"

    def_path = repo_root / "gateways" / "busbar" / "definition.json"
    inbound_path = repo_root / "gateways" / "busbar" / "inbound.json"
    if not def_path.is_file():
        raise BumpError(f"missing {def_path}")

    defn = json.loads(def_path.read_text(encoding="utf-8"))
    cur_image = ((defn.get("launch") or {}).get("image") or "").strip()
    m = IMAGE_RE.fullmatch(cur_image)
    if m:
        _, cur_tuple = parse_semver(m.group(1))
        if ver_tuple < cur_tuple:
            raise BumpError(f"refusing downgrade from Busbar {m.group(1)} to {clean_ver}")

    defn.setdefault("launch", {})["image"] = target_image
    defn["matrix_note"] = (
        f"All 36 protocol pairs are configured on the unchanged Busbar {clean_ver} release image. "
        "A configured pair that rejects the request, including with HTTP 404 or 501, is recorded "
        "as a failure; this configuration does not guarantee that a future run passes. No "
        "per-gateway performance settings were added."
    )

    changed: list[str] = []
    def_text = json.dumps(defn, indent=2) + "\n"
    if def_path.read_text(encoding="utf-8") != def_text:
        changed.append("gateways/busbar/definition.json")
        if not dry_run:
            def_path.write_text(def_text, encoding="utf-8")

    inbound_updated = False
    if inbound_path.is_file() and ver_tuple >= (1, 6, 0):
        inbound = json.loads(inbound_path.read_text(encoding="utf-8"))
        matrix = inbound.setdefault("matrix", {})
        matrix["ag-ui"] = "111111"
        matrix["ui-message-stream"] = "111111"
        inbound["note"] = (
            f"Busbar {clean_ver} serves POST /v1/ag-ui/{{pool}} and "
            "POST /v1/ui-message-stream/{pool}, each translated to all six upstream protocols."
        )
        inbound_text = json.dumps(inbound, indent=2) + "\n"
        if inbound_path.read_text(encoding="utf-8") != inbound_text:
            changed.append("gateways/busbar/inbound.json")
            inbound_updated = True
            if not dry_run:
                inbound_path.write_text(inbound_text, encoding="utf-8")

    return {
        "version": clean_ver,
        "image": target_image,
        "dry_run": dry_run,
        "changed": changed,
        "inbound_enabled": inbound_updated or ver_tuple >= (1, 6, 0),
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--version", required=True, help="Target final Busbar semver (e.g. 1.6.0)")
    ap.add_argument("--digest", default="", help="Pinned sha256:<64-hex> Docker manifest digest")
    ap.add_argument("--resolve-docker", action="store_true", help="Resolve digest from Docker Hub")
    ap.add_argument("--repo-root", default=str(Path(__file__).resolve().parents[1]))
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args(argv)

    try:
        digest = args.digest
        if not digest:
            if not args.resolve_docker:
                raise BumpError("either --digest or --resolve-docker is required")
            digest = resolve_docker_digest(args.version)
        res = bump_busbar_files(
            Path(args.repo_root),
            args.version,
            digest,
            dry_run=args.dry_run,
        )
        print(json.dumps(res, indent=2))
        return 0
    except (BumpError, urllib.error.URLError, OSError) as exc:
        print(f"bump_busbar_release: ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
