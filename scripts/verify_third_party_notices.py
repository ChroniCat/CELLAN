#!/usr/bin/env python3
"""Audit and refresh packaging/THIRD_PARTY_NOTICES.txt against Cargo.lock and workspace Cargo.toml.

Usage:
    # Verify (default): fails with non-zero exit code if stale, missing, or malformed entries exist
    python scripts/verify_third_party_notices.py

    # Refresh Section 3 of packaging/THIRD_PARTY_NOTICES.txt from Cargo.lock + local Cargo cache
    python scripts/verify_third_party_notices.py --write
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOCK_PATH = ROOT / "Cargo.lock"
NOTICES_PATH = ROOT / "packaging" / "THIRD_PARTY_NOTICES.txt"
WORKSPACE_MANIFESTS = (
    ROOT / "crates" / "app" / "Cargo.toml",
    ROOT / "crates" / "core" / "Cargo.toml",
)
WORKSPACE_CRATE_NAMES = frozenset({"app", "sheetcore"})

SEC3_HEADER = "三、Rust / 系统依赖"
SEC4_HEADER = "四、MIT 许可证全文"

REQUIRED_LICENSE_SECTIONS = (
    "SIL OPEN FONT LICENSE Version 1.1",
    "OpenCC-Python",
    "四、MIT 许可证全文",
    "五、Apache License 2.0 全文",
    "PCRE2 License",
    "subtle 2.6.1",
)

# Supplemental attribution details preserved on specific crates.
SPECIAL_NOTES: dict[str, str] = {
    "cobyla": "MIT (LICENSE.md, Copyright (c) 2020-2023 Rémi Lafage)",
    "libmimalloc-sys": "MIT (Rust binding copyright 2019 Octavian Oncescu)",
    "mimalloc": (
        "MIT (Rust binding copyright 2019 Octavian Oncescu; "
        "native mimalloc copyright (c) 2018-2025 Microsoft Corporation, Daan Leijen)"
    ),
    "monty": "MIT AND Python-2.0.1 (includes selected CPython stdlib modules under Python-2.0.1)",
    "monty-fs": "MIT (backed by cap-std 4.0.3: Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT)",
}


def parse_cargo_lock(lock_path: Path) -> list[tuple[str, str, str | None]]:
    """Return sorted unique non-workspace (name, version, source) tuples from Cargo.lock."""
    text = lock_path.read_text(encoding="utf-8")
    entries: dict[tuple[str, str], str | None] = {}
    for block in text.split("[[package]]")[1:]:
        m_name = re.search(r'^name\s*=\s*"([^"]+)"', block, re.M)
        m_ver = re.search(r'^version\s*=\s*"([^"]+)"', block, re.M)
        m_src = re.search(r'^source\s*=\s*"([^"]+)"', block, re.M)
        if not (m_name and m_ver):
            continue
        name, ver = m_name.group(1), m_ver.group(1)
        if name in WORKSPACE_CRATE_NAMES:
            continue
        entries[(name, ver)] = m_src.group(1) if m_src else None
    return sorted(((n, v, s) for (n, v), s in entries.items()), key=lambda x: (x[0].lower(), x[0], x[1]))


def parse_direct_dependencies(manifests: tuple[Path, ...]) -> set[str]:
    """Extract all direct dependency crate names from workspace member Cargo.toml files."""
    dep_names: set[str] = set()
    dep_section_re = re.compile(
        r"^\[(?:target\.[^\]]+\.)?(?:dependencies|dev-dependencies|build-dependencies)\]\s*$"
    )
    any_section_re = re.compile(r"^\[.+\]\s*$")
    key_re = re.compile(r"^([A-Za-z0-9_-]+)\s*=\s*(.+)$")
    pkg_override_re = re.compile(r'package\s*=\s*"([^"]+)"')

    for manifest in manifests:
        in_deps = False
        for raw in manifest.read_text(encoding="utf-8").splitlines():
            line = raw.split("#", 1)[0].strip()
            if not line:
                continue
            if any_section_re.match(line):
                in_deps = bool(dep_section_re.match(line))
                continue
            if not in_deps:
                continue
            m = key_re.match(line)
            if not m:
                continue
            name = m.group(1)
            rhs = m.group(2)
            pm = pkg_override_re.search(rhs)
            if pm:
                name = pm.group(1)
            if name not in WORKSPACE_CRATE_NAMES:
                dep_names.add(name)
    return dep_names


def find_registry_dirs() -> list[Path]:
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    reg_root = cargo_home / "registry" / "src"
    if not reg_root.is_dir():
        return []
    return sorted(p for p in reg_root.iterdir() if p.is_dir())


def locate_crate_manifest(
    name: str,
    version: str,
    source: str | None,
    reg_dirs: list[Path],
    repo_root: Path = ROOT,
) -> Path | None:
    if source is None:
        p = repo_root / "vendor" / name / "Cargo.toml"
        return p if p.is_file() else None
    for rd in reg_dirs:
        p = rd / f"{name}-{version}" / "Cargo.toml"
        if p.is_file():
            return p
    return None


def extract_crate_license(
    name: str,
    version: str,
    source: str | None,
    reg_dirs: list[Path],
    repo_root: Path = ROOT,
) -> str | None:
    """Resolve the authoritative license expression from vendor/ or local Cargo cache."""
    if name in SPECIAL_NOTES:
        return SPECIAL_NOTES[name]

    manifest = locate_crate_manifest(name, version, source, reg_dirs, repo_root)
    if manifest is None:
        return None
    txt = manifest.read_text(encoding="utf-8", errors="replace")
    pkg_sec = re.split(r"^\s*\[(?!package\b)", txt, maxsplit=1, flags=re.M)[0]
    m_lic = re.search(r'^\s*license\s*=\s*"([^"]+)"', pkg_sec, re.M)
    if m_lic:
        lic = m_lic.group(1).strip()
        if source is None:
            return f"{lic} (vendored patch in vendor/{name})"
        return lic
    m_lf = re.search(r'^\s*license-file\s*=\s*"([^"]+)"', pkg_sec, re.M)
    if m_lf:
        lf_name = m_lf.group(1).strip()
        lf_path = manifest.parent / lf_name
        if lf_path.is_file():
            lf_text = lf_path.read_text(encoding="utf-8", errors="replace")
            if "Permission is hereby granted, free of charge" in lf_text:
                return f"MIT ({lf_name})"
            if "Apache License" in lf_text and "Version 2.0" in lf_text:
                return f"Apache-2.0 ({lf_name})"
        return f"See {lf_name}"
    return None


def parse_notices_section3(notices_text: str) -> tuple[int | None, dict[tuple[str, str], str], list[tuple[str, str]]]:
    """Parse Section 3 crate entries from packaging/THIRD_PARTY_NOTICES.txt."""
    if SEC3_HEADER not in notices_text or SEC4_HEADER not in notices_text:
        raise ValueError("THIRD_PARTY_NOTICES.txt is missing expected Section 3 / Section 4 headers")
    sec3 = notices_text.split(SEC3_HEADER, 1)[1].split(SEC4_HEADER, 1)[0]

    m_cnt = re.search(r"共\s*(\d+)\s*个", sec3)
    declared_count = int(m_cnt.group(1)) if m_cnt else None

    entries: dict[tuple[str, str], str] = {}
    duplicates: list[tuple[str, str]] = []
    entry_re = re.compile(r"^([A-Za-z0-9_-]+)\s+([^\s]+)\s+—\s+(.+)$")
    last_key: tuple[str, str] | None = None

    for raw in sec3.splitlines():
        m = entry_re.match(raw.strip())
        if m:
            key = (m.group(1), m.group(2))
            lic = m.group(3).strip()
            if key in entries:
                duplicates.append(key)
            entries[key] = lic
            last_key = key
        elif raw.startswith("    ") and last_key is not None and raw.strip():
            entries[last_key] = entries[last_key] + " " + raw.strip()
        else:
            if not raw.strip():
                last_key = None

    return declared_count, entries, duplicates


def refresh_notices(
    lock_path: Path = LOCK_PATH,
    notices_path: Path = NOTICES_PATH,
    repo_root: Path = ROOT,
) -> int:
    """Regenerate Section 3 of THIRD_PARTY_NOTICES.txt from Cargo.lock and Cargo cache."""
    lock_pkgs = parse_cargo_lock(lock_path)
    reg_dirs = find_registry_dirs()
    raw_bytes = notices_path.read_bytes()
    use_crlf = b"\r\n" in raw_bytes
    notices_text = raw_bytes.decode("utf-8").replace("\r\n", "\n")
    _, existing_entries, _ = parse_notices_section3(notices_text)

    before_sec3, after_sec3_header = notices_text.split(SEC3_HEADER, 1)
    _, from_sec4 = after_sec3_header.split(SEC4_HEADER, 1)

    unresolved: list[tuple[str, str]] = []
    lines: list[str] = [
        SEC3_HEADER,
        "------------------",
        (
            f"共 {len(lock_pkgs)} 个（严格同步自 Cargo.lock，包含本地 vendor/ 补丁、"
            "仅在其他平台启用的条件依赖以及开发/测试依赖）。逐项许可证如下："
        ),
        "",
    ]
    for name, ver, src in lock_pkgs:
        lic = extract_crate_license(name, ver, src, reg_dirs, repo_root)
        if not lic:
            lic = existing_entries.get((name, ver))
        if not lic:
            unresolved.append((name, ver))
            continue
        lines.append(f"{name} {ver} — {lic}")

    if unresolved:
        raise RuntimeError(
            f"Unable to determine license for {len(unresolved)} crate(s) not in local cache: "
            + ", ".join(f"{n} {v}" for n, v in unresolved[:15])
        )

    lines.append("")
    lines.append("")
    new_text = before_sec3 + "\n".join(lines) + SEC4_HEADER + from_sec4
    if use_crlf:
        new_text = new_text.replace("\n", "\r\n")
    notices_path.write_bytes(new_text.encode("utf-8"))
    return len(lock_pkgs)


def audit_notices(
    lock_path: Path = LOCK_PATH,
    notices_path: Path = NOTICES_PATH,
    manifests: tuple[Path, ...] = WORKSPACE_MANIFESTS,
    repo_root: Path = ROOT,
    check_cache: bool = True,
) -> list[str]:
    """Audit THIRD_PARTY_NOTICES.txt and return a list of errors (empty = PASS)."""
    errors: list[str] = []
    lock_pkgs = parse_cargo_lock(lock_path)
    lock_map = {(n, v): src for n, v, src in lock_pkgs}
    lock_set = set(lock_map.keys())
    lock_names = {n for n, _ in lock_set}

    notices_text = notices_path.read_text(encoding="utf-8")
    for required in REQUIRED_LICENSE_SECTIONS:
        if required not in notices_text:
            errors.append(f"Missing required license text/section: {required!r}")

    declared_count, notice_entries, duplicates = parse_notices_section3(notices_text)
    if duplicates:
        errors.append(f"Duplicate entries in THIRD_PARTY_NOTICES.txt: {duplicates}")
    if declared_count != len(notice_entries):
        errors.append(
            f"Declared crate count ({declared_count}) != parsed entries ({len(notice_entries)})"
        )

    notice_set = set(notice_entries.keys())
    stale = sorted(notice_set - lock_set)
    missing = sorted(lock_set - notice_set)
    if stale:
        errors.append(
            f"{len(stale)} stale crate(s) not in Cargo.lock: "
            + ", ".join(f"{n} {v}" for n, v in stale[:20])
            + (" ..." if len(stale) > 20 else "")
        )
    if missing:
        errors.append(
            f"{len(missing)} Cargo.lock crate(s) missing from THIRD_PARTY_NOTICES.txt: "
            + ", ".join(f"{n} {v}" for n, v in missing[:20])
            + (" ..." if len(missing) > 20 else "")
        )

    # Check every direct dependency from crates/app and crates/core
    direct_deps = parse_direct_dependencies(manifests)
    notice_names = {n for n, _ in notice_set}
    missing_direct_lock = sorted(direct_deps - lock_names)
    missing_direct_notice = sorted(direct_deps - notice_names)
    if missing_direct_lock:
        errors.append(f"Direct Cargo.toml deps missing from Cargo.lock: {missing_direct_lock}")
    if missing_direct_notice:
        errors.append(
            f"Direct Cargo.toml deps missing from THIRD_PARTY_NOTICES.txt: {missing_direct_notice}"
        )

    # Validate non-empty license metadata (and verify against local Cargo cache if present)
    reg_dirs = find_registry_dirs() if check_cache else []
    for (n, v), lic in sorted(notice_entries.items()):
        if not lic.strip():
            errors.append(f"Empty license string for {n} {v}")
            continue
        if check_cache and (n, v) in lock_map:
            expected = extract_crate_license(n, v, lock_map[(n, v)], reg_dirs, repo_root)
            if expected is not None:
                # Extract base token before parenthetical note for comparison
                exp_base = expected.split(" (", 1)[0].strip()
                act_base = lic.split(" (", 1)[0].strip()
                if exp_base != act_base:
                    errors.append(
                        f"License mismatch for {n} {v}: notices={lic!r}, metadata={expected!r}"
                    )

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Audit or refresh packaging/THIRD_PARTY_NOTICES.txt against Cargo.lock."
    )
    parser.add_argument(
        "--write",
        action="store_true",
        help="Refresh Section 3 of packaging/THIRD_PARTY_NOTICES.txt from Cargo.lock and Cargo cache",
    )
    parser.add_argument(
        "--no-cache-check",
        action="store_true",
        help="Skip cross-checking license strings against local Cargo registry cache",
    )
    parser.add_argument("--lock", type=Path, default=LOCK_PATH, help="Path to Cargo.lock")
    parser.add_argument("--notices", type=Path, default=NOTICES_PATH, help="Path to THIRD_PARTY_NOTICES.txt")
    args = parser.parse_args(argv)

    if args.write:
        count = refresh_notices(args.lock, args.notices)
        print(f"[verify_third_party_notices] refreshed {args.notices} with {count} locked crates")

    errors = audit_notices(
        lock_path=args.lock,
        notices_path=args.notices,
        check_cache=not args.no_cache_check,
    )
    if errors:
        print("[verify_third_party_notices] FAILED:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    lock_pkgs = parse_cargo_lock(args.lock)
    direct = parse_direct_dependencies(WORKSPACE_MANIFESTS)
    print(
        f"[verify_third_party_notices] OK: {len(lock_pkgs)} locked crates synchronized, "
        f"{len(direct)} direct dependencies verified, 0 stale, 0 missing."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
