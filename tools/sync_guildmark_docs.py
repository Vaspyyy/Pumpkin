#!/usr/bin/env python3
"""Synchronize and verify the Guildmark Fusion documentation suite across repositories.

Canonical source: PunyPumpkin (`docs/guildmark-fusion/`).
Mirrors: PunyHorizon (`/home/ransom/Projekte/horizon`) and Guildmark (`/home/ransom/Projekte/Guildmark`).

Usage:
  # From PunyPumpkin after editing docs/guildmark-fusion/*.md:
  python3 tools/sync_guildmark_docs.py --update-manifest --sync
  python3 tools/sync_guildmark_docs.py --check

  # Bump semantic doc_version explicitly:
  python3 tools/sync_guildmark_docs.py --update-manifest --version 1.1.0 --sync

  # Inside any repo (including isolated CI sandboxes):
  python3 tools/sync_guildmark_docs.py --check --local-only
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import re
import shutil
import sys
from pathlib import Path

DOCS_REL = Path("docs/guildmark-fusion")
MANIFEST_NAME = "MANIFEST.json"
SCRIPT_REL = Path("tools/sync_guildmark_docs.py")
CANONICAL_REPO_LABEL = "Vaspyyy/Pumpkin"
DEFAULT_CANONICAL_CANDIDATES = [
    Path("/home/ransom/.t3/worktrees/Pumpkin/t3-2eef95f6-812ba19077fe7fda"),
    Path("/home/ransom/Projekte/Pumpkin"),
]
DEFAULT_MIRRORS = [
    Path("/home/ransom/Projekte/horizon"),
    Path("/home/ransom/Projekte/Guildmark"),
]


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    return sha256_bytes(path.read_bytes())


def compute_bundle_hash(files_meta: dict[str, dict[str, object]]) -> str:
    h = hashlib.sha256()
    for name in sorted(files_meta):
        h.update(name.encode("utf-8"))
        h.update(b":")
        h.update(str(files_meta[name]["sha256"]).encode("utf-8"))
        h.update(b"\n")
    return h.hexdigest()


def is_canonical_repo(repo_root: Path) -> bool:
    return (repo_root / "crates/pumpkin-core/Cargo.toml").is_file()


def build_manifest(docs_dir: Path, doc_version: str) -> dict[str, object]:
    md_files = sorted(p for p in docs_dir.iterdir() if p.is_file() and p.suffix == ".md")
    if not md_files:
        raise RuntimeError(f"No markdown files found in {docs_dir}")

    files_meta: dict[str, dict[str, object]] = {}
    for path in md_files:
        raw = path.read_bytes()
        text = raw.decode("utf-8")
        files_meta[path.name] = {
            "sha256": sha256_bytes(raw),
            "bytes": len(raw),
            "lines": text.count("\n") + (0 if text.endswith("\n") or not text else 1),
        }

    return {
        "schema_version": 1,
        "doc_version": doc_version,
        "canonical_repo": CANONICAL_REPO_LABEL,
        "updated_utc": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "bundle_sha256": compute_bundle_hash(files_meta),
        "files": files_meta,
    }


def load_manifest(docs_dir: Path) -> dict[str, object]:
    manifest_path = docs_dir / MANIFEST_NAME
    if not manifest_path.is_file():
        raise FileNotFoundError(f"Missing manifest: {manifest_path}")
    return json.loads(manifest_path.read_text(encoding="utf-8"))


def verify_single_repo(repo_root: Path) -> tuple[bool, list[str], dict[str, object] | None]:
    errors: list[str] = []
    docs_dir = repo_root / DOCS_REL
    if not docs_dir.is_dir():
        return False, [f"{repo_root}: missing {DOCS_REL}"], None

    try:
        manifest = load_manifest(docs_dir)
    except Exception as exc:
        return False, [f"{repo_root}: failed to read {MANIFEST_NAME}: {exc}"], None

    files_meta = manifest.get("files")
    if not isinstance(files_meta, dict) or not files_meta:
        return False, [f"{repo_root}: manifest has invalid or empty 'files' map"], manifest

    expected_bundle = compute_bundle_hash(files_meta)
    if manifest.get("bundle_sha256") != expected_bundle:
        errors.append(
            f"{repo_root}: bundle_sha256 mismatch (manifest={manifest.get('bundle_sha256')}, computed={expected_bundle})"
        )

    actual_md = sorted(p.name for p in docs_dir.iterdir() if p.is_file() and p.suffix == ".md")
    expected_md = sorted(files_meta.keys())
    if actual_md != expected_md:
        missing = sorted(set(expected_md) - set(actual_md))
        extra = sorted(set(actual_md) - set(expected_md))
        if missing:
            errors.append(f"{repo_root}: missing doc files: {missing}")
        if extra:
            errors.append(f"{repo_root}: unexpected extra doc files not in manifest: {extra}")

    link_re = re.compile(r"\[[^\]]+\]\(([^)#]+)(?:#[^)]+)?\)")
    for name, meta in sorted(files_meta.items()):
        path = docs_dir / name
        if not path.is_file():
            continue
        raw = path.read_bytes()
        digest = sha256_bytes(raw)
        if digest != meta.get("sha256"):
            errors.append(f"{repo_root}/{DOCS_REL}/{name}: sha256 mismatch (file edited without manifest sync)")
        if len(raw) != meta.get("bytes"):
            errors.append(f"{repo_root}/{DOCS_REL}/{name}: byte count mismatch")

        text = raw.decode("utf-8")
        for match in link_re.finditer(text):
            target = match.group(1).strip()
            if not target or target.startswith(("http://", "https://", "file://", "mailto:")):
                continue
            resolved = (path.parent / target).resolve()
            if not resolved.exists():
                errors.append(f"{repo_root}/{DOCS_REL}/{name}: broken relative link -> {target}")

    return not errors, errors, manifest


def sync_to_mirrors(canonical_root: Path, mirrors: list[Path]) -> None:
    src_docs = canonical_root / DOCS_REL
    manifest = load_manifest(src_docs)
    expected_files = set(manifest["files"].keys()) | {MANIFEST_NAME}
    src_script = canonical_root / SCRIPT_REL

    for mirror in mirrors:
        if not mirror.is_dir():
            print(f"[skip] mirror not present on disk: {mirror}")
            continue
        if mirror.resolve() == canonical_root.resolve():
            continue

        dst_docs = mirror / DOCS_REL
        dst_docs.mkdir(parents=True, exist_ok=True)

        # Remove stale files not in manifest
        for existing in list(dst_docs.iterdir()):
            if existing.is_file() and existing.name not in expected_files:
                existing.unlink()

        for fname in sorted(expected_files):
            shutil.copy2(src_docs / fname, dst_docs / fname)

        # Mirror this verifier script too so every repo can run --check independently
        if src_script.is_file():
            dst_script = mirror / SCRIPT_REL
            dst_script.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src_script, dst_script)
            dst_script.chmod(0o755)

        print(
            f"[sync] {mirror} <- {len(manifest['files'])} docs + {MANIFEST_NAME} "
            f"(v{manifest['doc_version']}, bundle={str(manifest['bundle_sha256'])[:12]})"
        )


def main() -> int:
    parser = argparse.ArgumentParser(description="Sync and verify Guildmark Fusion docs + MANIFEST.json")
    parser.add_argument("--canonical", type=Path, help="Path to canonical PunyPumpkin repo root")
    parser.add_argument("--mirrors", type=Path, nargs="*", help="Mirror repo roots (default: PunyHorizon + Guildmark)")
    parser.add_argument("--update-manifest", action="store_true", help="Recompute MANIFEST.json in canonical repo")
    parser.add_argument("--version", type=str, help="Set doc_version when using --update-manifest (default: preserve or 1.0.0)")
    parser.add_argument("--sync", action="store_true", help="Copy canonical docs + MANIFEST.json to mirror repos")
    parser.add_argument("--check", action="store_true", help="Verify manifest checksums, links, and cross-repo parity")
    parser.add_argument("--local-only", action="store_true", help="With --check, verify only the current repo")
    args = parser.parse_args()

    this_repo = Path(__file__).resolve().parent.parent
    if args.canonical:
        canonical_root = args.canonical.resolve()
    elif is_canonical_repo(this_repo):
        canonical_root = this_repo
    else:
        canonical_root = next(
            (p.resolve() for p in DEFAULT_CANONICAL_CANDIDATES if is_canonical_repo(p) and (p / DOCS_REL / MANIFEST_NAME).is_file()),
            this_repo,
        )
    mirrors = [p.resolve() for p in args.mirrors] if args.mirrors is not None else [p for p in DEFAULT_MIRRORS]

    if not (args.update_manifest or args.sync or args.check):
        parser.print_help()
        return 2

    if args.update_manifest or args.sync:
        if not args.canonical and not is_canonical_repo(this_repo):
            print(
                f"ERROR: Refusing to update/sync from non-canonical repo {this_repo}.\n"
                f"Edit docs ONLY in PunyPumpkin ({CANONICAL_REPO_LABEL}) or pass --canonical <pumpkin-root>.",
                file=sys.stderr,
            )
            return 1
        if not is_canonical_repo(canonical_root):
            print(
                f"ERROR: --canonical target is not PunyPumpkin: {canonical_root}.",
                file=sys.stderr,
            )
            return 1

    if args.update_manifest:
        docs_dir = canonical_root / DOCS_REL
        existing_version = "1.0.0"
        manifest_path = docs_dir / MANIFEST_NAME
        if manifest_path.is_file():
            try:
                existing_version = str(json.loads(manifest_path.read_text(encoding="utf-8")).get("doc_version", "1.0.0"))
            except Exception:
                pass
        version = args.version or existing_version
        manifest = build_manifest(docs_dir, version)
        manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        print(
            f"[manifest] updated {manifest_path} "
            f"(v{version}, {len(manifest['files'])} files, bundle={str(manifest['bundle_sha256'])[:12]})"
        )

    if args.sync:
        sync_to_mirrors(canonical_root, mirrors)

    if args.check:
        repos_to_check: list[Path] = [this_repo]
        if not args.local_only:
            for candidate in [canonical_root, *mirrors]:
                if candidate.is_dir() and candidate.resolve() not in {r.resolve() for r in repos_to_check}:
                    repos_to_check.append(candidate)

        all_ok = True
        bundles: dict[Path, tuple[str, str]] = {}
        for repo in repos_to_check:
            ok, errs, manifest = verify_single_repo(repo)
            if ok and manifest is not None:
                ver = str(manifest["doc_version"])
                bhash = str(manifest["bundle_sha256"])
                bundles[repo] = (ver, bhash)
                print(f"[ok] {repo} (v{ver}, bundle={bhash[:12]}, {len(manifest['files'])} files)")
            else:
                all_ok = False
                for e in errs:
                    print(f"[FAIL] {e}", file=sys.stderr)

        unique_bundles = set(bundles.values())
        if len(unique_bundles) > 1:
            all_ok = False
            print("[FAIL] Cross-repo manifest version/hash drift detected:", file=sys.stderr)
            for repo, (ver, bhash) in bundles.items():
                print(f"  - {repo}: v{ver} bundle={bhash}", file=sys.stderr)

        # Also check script parity across checked repos if present
        if not args.local_only and all_ok and len(repos_to_check) > 1:
            script_hashes = {
                repo: sha256_file(repo / SCRIPT_REL)
                for repo in repos_to_check
                if (repo / SCRIPT_REL).is_file()
            }
            if len(set(script_hashes.values())) > 1:
                all_ok = False
                print("[FAIL] tools/sync_guildmark_docs.py drifted across repos", file=sys.stderr)

        return 0 if all_ok else 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
