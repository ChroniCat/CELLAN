#!/usr/bin/env python3
r"""Master Orchestrator for CELLAN 3-Way Formula Differential Testing Suite.

Chains all 5 pipelines and produces a unified dashboard (`summary.json` + `REPORT.md`):
  (a) baseline : 17,579 frozen baseline (`04_CELLAN_formula_diagnostics_6c645ee.xlsx`)
                 -> CELLAN recalc -> `compare_recalculated.py` vs Excel & WPS + 14,737 core gate
  (b) corpus   : `--acceptance-dir` real workbooks (`.xlsx`/`.xls`/`.xlsm`) cache-vs-recalc scan
                 + live Excel/WPS COM re-verification of flagged internal diff cells
  (c) matrix   : 10,000+ full-function boundary matrix (all 500 functions) 3-Way diff
  (d) fuzz     : 2,000+ grammar AST fuzzer 3-Way diff + automatic AST shrinking
                 + minimal regression fixture export
  (e) stateful : Dynamic edit sequences (value/formula/insert/delete/sort/copy-paste/hidden-rows)
                 step-by-step 3-Way diff + incremental-vs-full verification
"""
from __future__ import annotations

import argparse
import collections
import csv
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Set

from diff_engine import classify_case_3way, run_batch_diff, run_stateful_diff
from schema import (
    VOLATILE_FUNCTIONS,
    extract_functions,
    normalize_value,
    read_json,
    read_jsonl,
    tol_class_for_functions,
    unsupported_functions_for_engine,
    write_json,
    write_jsonl,
)

DEFAULT_ACCEPTANCE_DIR = Path(r"D:\CELLAN-acceptance")
DEFAULT_BASELINE_SUBDIR = "CELLAN_formula_baseline_Excel2021_20326_UTF8_r1"
CORPUS_WORKBOOK_EXTS = {".xlsx", ".xls", ".xlsm"}
_EXT_LINK_RE = re.compile(r"\[\d+\]")


def discover_corpus_workbooks(acceptance_dir: Path, explicit_files: Optional[List[str]] = None) -> List[str]:
    if explicit_files:
        return [x.strip() for x in explicit_files if x.strip()]
    if not acceptance_dir.exists():
        return []
    found = [
        p.name
        for p in sorted(acceptance_dir.iterdir(), key=lambda item: item.name.lower())
        if p.is_file() and not p.name.startswith("~$") and p.suffix.lower() in CORPUS_WORKBOOK_EXTS
    ]
    return found


def run_cmd(cmd: List[str], *, cwd: Optional[Path] = None, env: Optional[Dict[str, str]] = None, label: str = "") -> subprocess.CompletedProcess:
    t0 = time.monotonic()
    print(f"[run_suite] >> {label or ' '.join(cmd[:4])}", flush=True)
    proc = subprocess.run(cmd, cwd=str(cwd) if cwd else None, env=env, text=True, capture_output=True)
    dt = time.monotonic() - t0
    if proc.stdout:
        for line in proc.stdout.strip().splitlines()[-8:]:
            print(f"    {line}", flush=True)
    if proc.returncode != 0:
        if proc.stderr:
            print(f"  [stderr] {proc.stderr[-1000:]}", file=sys.stderr, flush=True)
        raise RuntimeError(f"Command failed ({proc.returncode}) in {dt:.1f}s: {' '.join(cmd)}")
    print(f"[run_suite] << done ({dt:.1f}s)", flush=True)
    return proc


def ensure_formula_diff_exe(repo_root: Path, exe_override: Optional[Path], skip_build: bool) -> Path:
    if exe_override:
        if not exe_override.exists():
            raise FileNotFoundError(f"formula_diff binary not found: {exe_override}")
        return exe_override
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", str(repo_root / "target")))
    exe_path = target_dir / "release" / "examples" / "formula_diff.exe"
    if not skip_build or not exe_path.exists():
        env = os.environ.copy()
        cargo_bin = str(Path.home() / ".cargo" / "bin")
        env["PATH"] = f"{cargo_bin};{env.get('PATH', '')}"
        run_cmd(
            ["cargo", "build", "--offline", "--release", "-p", "sheetcore", "--example", "formula_diff"],
            cwd=repo_root,
            env=env,
            label="Build release sheetcore --example formula_diff",
        )
    if not exe_path.exists():
        raise FileNotFoundError(f"Expected binary after build not found: {exe_path}")
    return exe_path


# ---------------------------------------------------------------------------
# Pipeline (a): 17,579 Frozen Baseline
# ---------------------------------------------------------------------------
def run_pipeline_a_baseline(
    formula_diff_exe: Path,
    acceptance_dir: Path,
    work_dir: Path,
) -> Dict[str, Any]:
    out = work_dir / "baseline"
    out.mkdir(parents=True, exist_ok=True)

    bdir = acceptance_dir / DEFAULT_BASELINE_SUBDIR
    src_xlsx = bdir / "04_CELLAN_formula_diagnostics_6c645ee.xlsx"
    excel_ref = bdir / "Excel_reference.xlsx"
    wps_ref = bdir / "wps_29690_20261201" / "WPS_saved.xlsx"
    manifest = bdir / "cases_manifest.json"
    compare_py = bdir / "compare_recalculated.py"
    core_ids_path = bdir / "core_case_ids.txt"

    if not src_xlsx.exists():
        return {"status": "skipped", "reason": f"Missing baseline workbook: {src_xlsx}"}

    recalc_xlsx = out / "CELLAN_recalc.xlsx"
    run_cmd(
        [
            str(formula_diff_exe),
            "recalc-workbook",
            "--input",
            str(src_xlsx),
            "--output",
            str(recalc_xlsx),
        ],
        label="Pipeline (a): recalc-workbook on 17,579 baseline",
    )

    vs_excel_dir = out / "vs_excel"
    run_cmd(
        [
            sys.executable,
            str(compare_py),
            str(recalc_xlsx),
            "--manifest",
            str(manifest),
            "--reference",
            str(excel_ref),
            "--output",
            str(vs_excel_dir),
            "--include-passes",
        ],
        label="Pipeline (a): compare_recalculated.py vs Excel_reference.xlsx",
    )
    excel_summary = read_json(vs_excel_dir / "summary.json")

    wps_summary = None
    vs_wps_dir = out / "vs_wps"
    if wps_ref.exists():
        # WPS_saved.xlsx contains an isolated UTF-16 surrogate (\ud83d from UNICHAR/LEFT).
        # Run the exact original read-only compare_recalculated.py with errors='backslashreplace'
        # applied strictly when encoding differences.csv (matching historical compare_wps_utf8.py).
        vs_wps_dir.mkdir(parents=True, exist_ok=True)
        helper_code = (
            "from pathlib import Path\n"
            "from unittest.mock import patch\n"
            "import runpy, sys\n"
            "cmp_path, wb, mf, ref, outdir = sys.argv[1:6]\n"
            "csv_target = Path(outdir) / 'differences.csv'\n"
            "orig_open = Path.open\n"
            "def safe_open(self, mode='r', *a, **kw):\n"
            "    if self == csv_target and mode == 'w': kw['errors'] = 'backslashreplace'\n"
            "    return orig_open(self, mode, *a, **kw)\n"
            "sys.argv = [cmp_path, wb, '--manifest', mf, '--reference', ref, '--output', outdir, '--include-passes']\n"
            "with patch.object(Path, 'open', safe_open): runpy.run_path(cmp_path, run_name='__main__')\n"
        )
        run_cmd(
            [
                sys.executable,
                "-c",
                helper_code,
                str(compare_py),
                str(recalc_xlsx),
                str(manifest),
                str(wps_ref),
                str(vs_wps_dir),
            ],
            label="Pipeline (a): compare_recalculated.py vs WPS_saved.xlsx (surrogate-safe)",
        )
        wps_summary = read_json(vs_wps_dir / "summary.json")

    # Apply strict 14,737 core_case_ids.txt gate (never trust exit code 0 alone!)
    core_ids: Set[str] = set()
    if core_ids_path.exists():
        core_ids = {ln.strip() for ln in core_ids_path.read_text(encoding="utf-8-sig").splitlines() if ln.strip()}

    excel_rows: Dict[str, Dict[str, str]] = {}
    with (vs_excel_dir / "differences.csv").open("r", encoding="utf-8-sig", newline="") as f:
        for row in csv.DictReader(f):
            excel_rows[row["id"]] = row

    wps_rows: Dict[str, Dict[str, str]] = {}
    if wps_summary and (vs_wps_dir / "differences.csv").exists():
        with (vs_wps_dir / "differences.csv").open("r", encoding="utf-8-sig", newline="") as f:
            for row in csv.DictReader(f):
                wps_rows[row["id"]] = row

    core_status_counts = collections.Counter()
    core_ref_diff = 0
    core_non_pass_samples: List[Dict[str, Any]] = []
    for cid in core_ids:
        r = excel_rows.get(cid)
        if not r:
            core_status_counts["MISSING"] += 1
            continue
        core_status_counts[r["status"]] += 1
        if r.get("reference_match") == "False":
            core_ref_diff += 1
        if r["status"] != "PASS" or r.get("reference_match") == "False":
            if len(core_non_pass_samples) < 20:
                core_non_pass_samples.append(
                    {
                        "id": cid,
                        "function": r["function"],
                        "status": r["status"],
                        "reason": r["reason"],
                        "reference_match": r["reference_match"],
                        "formula": r["formula"],
                        "actual": r["actual"],
                        "reference": r["reference"],
                    }
                )

    counts = excel_summary.get("counts") or {}
    formula_changed = counts.get("FORMULA_CHANGED", 0)
    no_cache = counts.get("NO_CACHE", 0)
    core_pass = core_status_counts.get("PASS", 0)
    gate_passed = (
        formula_changed == 0
        and no_cache == 0
        and core_ref_diff == 0
        and core_pass == len(core_ids)
    )

    result = {
        "status": "ok",
        "gate_passed": gate_passed,
        "total_cases": excel_summary.get("cases", 0),
        "all_counts_vs_excel": counts,
        "required_counts_vs_excel": excel_summary.get("required_counts"),
        "reference_differences_vs_excel": excel_summary.get("reference_differences"),
        "reference_differences_vs_wps": wps_summary.get("reference_differences") if wps_summary else None,
        "formula_changed": formula_changed,
        "no_cache": no_cache,
        "core_total": len(core_ids),
        "core_pass": core_pass,
        "core_ref_diff_vs_excel": core_ref_diff,
        "core_status_counts": dict(core_status_counts),
        "core_non_pass_samples": core_non_pass_samples,
        "artifacts": {
            "recalc_xlsx": str(recalc_xlsx),
            "vs_excel_summary": str(vs_excel_dir / "summary.json"),
            "vs_wps_summary": str(vs_wps_dir / "summary.json") if wps_summary else None,
        },
    }
    write_json(out / "baseline_gate.json", result)
    return result


# ---------------------------------------------------------------------------
# Pipeline (b): Acceptance Corpus Workbooks Cache-vs-Recalc + Live COM Verify
# ---------------------------------------------------------------------------
def run_pipeline_b_corpus(
    formula_diff_exe: Path,
    scripts_dir: Path,
    acceptance_dir: Path,
    work_dir: Path,
    engine: str,
    verify_limit_per_book: int = 80,
    corpus_files: Optional[List[str]] = None,
) -> Dict[str, Any]:
    out = work_dir / "corpus"
    out.mkdir(parents=True, exist_ok=True)
    verify_ps1 = scripts_dir / "verify_corpus_com.ps1"

    book_reports: List[Dict[str, Any]] = []
    totals = collections.Counter()
    workbooks = discover_corpus_workbooks(acceptance_dir, corpus_files)

    for idx, wb_name in enumerate(workbooks, start=1):
        wb_path = acceptance_dir / wb_name
        if not wb_path.exists():
            book_reports.append({"workbook": wb_name, "status": "missing"})
            continue

        book_dir = out / f"book_{idx:02d}"
        book_dir.mkdir(parents=True, exist_ok=True)

        run_cmd(
            [
                str(formula_diff_exe),
                "scan-corpus",
                "--input",
                str(wb_path),
                "--output",
                str(book_dir),
            ],
            label=f"Pipeline (b): scan-corpus {wb_name}",
        )

        scan_summary = read_json(book_dir / "summary.json") if (book_dir / "summary.json").exists() else {}
        cells_path = book_dir / "cells.jsonl"
        diff_statuses = {"type_diff", "value_diff", "error_diff", "nonfinite"}

        # Partition non-matches: external links vs internal diffs; pick diverse sample per cluster for COM verification
        ext_link_diffs = 0
        internal_diffs: List[Dict[str, Any]] = []
        status_counts = collections.Counter()
        per_cluster_taken = collections.Counter()
        verify_targets: List[Dict[str, Any]] = []

        if cells_path.exists():
            with cells_path.open("r", encoding="utf-8-sig") as f:
                for line in f:
                    s = line.strip()
                    if not s:
                        continue
                    row = json.loads(s)
                    st = row.get("status", "unknown")
                    status_counts[st] += 1
                    totals[st] += 1
                    if st not in diff_statuses:
                        continue
                    fm = str(row.get("formula") or "")
                    if row.get("has_external_link") or _EXT_LINK_RE.search(fm):
                        ext_link_diffs += 1
                        continue
                    internal_diffs.append(row)
                    ckey = str(row.get("cluster_key") or f"{row.get('function')}:{row.get('diff_pattern')}")
                    if per_cluster_taken[ckey] < 5 and len(verify_targets) < verify_limit_per_book:
                        per_cluster_taken[ckey] += 1
                        cid = f"CORP-{idx:02d}-{len(verify_targets)+1:04d}"
                        verify_targets.append(
                            {
                                "id": cid,
                                "workbook": wb_name,
                                "sheet": row["sheet"],
                                "cell": row["cell"],
                                "formula": fm,
                                "function": row.get("function") or (extract_functions(fm)[0] if extract_functions(fm) else "EXPR"),
                                "volatile": bool(row.get("volatile", False)),
                                "cached": normalize_value(row.get("cached")),
                                "recalculated": normalize_value(row.get("recalculated")),
                                "cluster_key": ckey,
                                "tol_class": tol_class_for_functions(extract_functions(fm)),
                            }
                        )

        com_verdicts = collections.Counter()
        com_bug_samples: List[Dict[str, Any]] = []
        if verify_targets:
            targets_path = book_dir / "verify_targets.jsonl"
            write_jsonl(targets_path, verify_targets)
            run_cmd(
                [
                    "powershell.exe",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(verify_ps1),
                    "-Engine",
                    engine,
                    "-Workbook",
                    str(wb_path),
                    "-Targets",
                    str(targets_path),
                    "-OutDir",
                    str(book_dir),
                ],
                label=f"Pipeline (b): live COM verify {len(verify_targets)} diffs in {wb_name}",
            )
            e_map = {r["id"]: r for r in read_jsonl(book_dir / "corpus_excel.jsonl")} if (book_dir / "corpus_excel.jsonl").exists() else {}
            w_map = {r["id"]: r for r in read_jsonl(book_dir / "corpus_wps.jsonl")} if (book_dir / "corpus_wps.jsonl").exists() else {}
            e_meta_b = read_json(book_dir / "corpus_excel.meta.json") if (book_dir / "corpus_excel.meta.json").exists() else None
            w_meta_b = read_json(book_dir / "corpus_wps.meta.json") if (book_dir / "corpus_wps.meta.json").exists() else None
            e_unsup_b = unsupported_functions_for_engine("excel", e_meta_b)
            w_unsup_b = unsupported_functions_for_engine("wps", w_meta_b)
            verified_rows = []
            for t in verify_targets:
                c_rec = {"id": t["id"], "status": "ok", "result": t["recalculated"]}
                v = classify_case_3way(
                    t, c_rec, e_map.get(t["id"]), w_map.get(t["id"]),
                    excel_unsup_funcs=e_unsup_b, wps_unsup_funcs=w_unsup_b,
                )
                v["sheet"] = t["sheet"]
                v["cell"] = t["cell"]
                v["cached"] = t["cached"]
                com_verdicts[v["verdict"]] += 1
                verified_rows.append(v)
                if v["verdict"] == "CELLAN_BUG" and len(com_bug_samples) < 15:
                    com_bug_samples.append(v)
            write_jsonl(book_dir / "com_verified.jsonl", verified_rows)

        book_reports.append(
            {
                "workbook": wb_name,
                "status": "ok",
                "formula_cells_scanned": sum(status_counts.values()),
                "status_counts": dict(status_counts),
                "external_link_diffs": ext_link_diffs,
                "internal_diffs": len(internal_diffs),
                "com_verified_sample": len(verify_targets),
                "com_verdict_counts": dict(com_verdicts),
                "com_bug_samples": com_bug_samples,
                "scan_summary_path": str(book_dir / "summary.json"),
            }
        )

    result = {
        "status": "ok",
        "workbooks_scanned": sum(1 for b in book_reports if b.get("status") == "ok"),
        "total_formula_cells": sum(totals.values()),
        "total_status_counts": dict(totals),
        "total_internal_diffs": sum(b.get("internal_diffs", 0) for b in book_reports),
        "total_external_link_diffs": sum(b.get("external_link_diffs", 0) for b in book_reports),
        "total_com_verified": sum(b.get("com_verified_sample", 0) for b in book_reports),
        "total_com_confirmed_cellan_bugs": sum(b.get("com_verdict_counts", {}).get("CELLAN_BUG", 0) for b in book_reports),
        "workbooks": book_reports,
    }
    write_json(out / "corpus_dashboard.json", result)
    return result


# ---------------------------------------------------------------------------
# Pipeline (c): 10,000+ Full Function Boundary Matrix 3-Way Diff
# ---------------------------------------------------------------------------
def run_pipeline_c_matrix(
    repo_root: Path,
    scripts_dir: Path,
    formula_diff_exe: Path,
    work_dir: Path,
    engine: str,
) -> Dict[str, Any]:
    out = work_dir / "matrix"
    out.mkdir(parents=True, exist_ok=True)
    run_cmd(
        [sys.executable, str(scripts_dir / "gen_matrix.py"), "--repo-root", str(repo_root), "--out-dir", str(out)],
        label="Pipeline (c): gen_matrix.py (500 functions)",
    )
    run_cmd(
        [
            str(formula_diff_exe),
            "eval-batch",
            "--cases",
            str(out / "cases.jsonl"),
            "--fixture",
            str(out / "fixture.xlsx"),
            "--output",
            str(out / "actual.jsonl"),
        ],
        label="Pipeline (c): CELLAN formula_diff eval-batch (matrix)",
    )
    run_cmd(
        [
            "powershell.exe",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            str(scripts_dir / "oracle_com.ps1"),
            "-Engine",
            engine,
            "-Cases",
            str(out / "cases.jsonl"),
            "-Fixture",
            str(out / "fixture.xlsx"),
            "-OutDir",
            str(out),
        ],
        label=f"Pipeline (c): oracle_com.ps1 -{engine} (matrix)",
    )
    e_path = out / "oracle_excel.jsonl"
    w_path = out / "oracle_wps.jsonl"
    summary = run_batch_diff(out / "cases.jsonl", out / "actual.jsonl", e_path if e_path.exists() else None, w_path if w_path.exists() else None, out)
    summary["matrix_stats"] = read_json(out / "matrix_stats.json")
    return summary


# ---------------------------------------------------------------------------
# Pipeline (d): 2,000+ Grammar Fuzzer + Auto-Shrinking + Regression Export
# ---------------------------------------------------------------------------
def run_pipeline_d_fuzz(
    scripts_dir: Path,
    formula_diff_exe: Path,
    work_dir: Path,
    engine: str,
    fuzz_count: int,
    seed: int,
    max_shrink: int,
) -> Dict[str, Any]:
    out = work_dir / "fuzz"
    out.mkdir(parents=True, exist_ok=True)
    matrix_fixture = work_dir / "matrix" / "fixture.xlsx"
    matrix_map = work_dir / "matrix" / "fixture_map.json"

    gen_cmd = [
        sys.executable,
        str(scripts_dir / "gen_fuzz.py"),
        "--out-dir",
        str(out),
        "--count",
        str(fuzz_count),
        "--seed",
        str(seed),
    ]
    if matrix_fixture.exists() and matrix_map.exists():
        gen_cmd += ["--fixture", str(matrix_fixture), "--fixture-map", str(matrix_map)]
        fixture_path = matrix_fixture
    else:
        fixture_path = out / "fixture.xlsx"
    run_cmd(gen_cmd, label=f"Pipeline (d): gen_fuzz.py (count={fuzz_count}, seed={seed})")

    run_cmd(
        [
            str(formula_diff_exe),
            "eval-batch",
            "--cases",
            str(out / "cases.jsonl"),
            "--fixture",
            str(fixture_path),
            "--output",
            str(out / "actual.jsonl"),
        ],
        label="Pipeline (d): CELLAN formula_diff eval-batch (fuzz)",
    )
    run_cmd(
        [
            "powershell.exe",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            str(scripts_dir / "oracle_com.ps1"),
            "-Engine",
            engine,
            "-Cases",
            str(out / "cases.jsonl"),
            "-Fixture",
            str(fixture_path),
            "-OutDir",
            str(out),
        ],
        label=f"Pipeline (d): oracle_com.ps1 -{engine} (fuzz)",
    )
    e_path = out / "oracle_excel.jsonl"
    w_path = out / "oracle_wps.jsonl"
    summary = run_batch_diff(out / "cases.jsonl", out / "actual.jsonl", e_path if e_path.exists() else None, w_path if w_path.exists() else None, out)
    summary["fuzz_stats"] = read_json(out / "fuzz_stats.json")

    # Auto-shrink top CELLAN_BUG buckets from fuzz (export JSONL compatible with formula_diff_regression.rs)
    shrink_dir = out / "shrink"
    reg_export = work_dir / "minimized_regression.jsonl"
    if summary.get("cellan_bug_total", 0) > 0 and max_shrink > 0:
        run_cmd(
            [
                sys.executable,
                str(scripts_dir / "shrink.py"),
                "--diff-records",
                str(out / "diff_records.jsonl"),
                "--fixture",
                str(fixture_path),
                "--formula-diff-exe",
                str(formula_diff_exe),
                "--engine",
                engine,
                "--out-dir",
                str(shrink_dir),
                "--export-regression",
                str(reg_export),
                "--max-bugs",
                str(max_shrink),
            ],
            label="Pipeline (d): shrink.py auto-minimization",
        )
        summary["minimized_bugs"] = read_json(shrink_dir / "minimized_bugs.json")
        summary["regression_export"] = str(reg_export)
    else:
        summary["minimized_bugs"] = []
    return summary


# ---------------------------------------------------------------------------
# Pipeline (e): Dynamic Stateful Edit Sequences
# ---------------------------------------------------------------------------
def run_pipeline_e_stateful(
    scripts_dir: Path,
    formula_diff_exe: Path,
    work_dir: Path,
    engine: str,
) -> Dict[str, Any]:
    out = work_dir / "stateful"
    out.mkdir(parents=True, exist_ok=True)
    plan_path = out / "plan.json"
    run_cmd([sys.executable, str(scripts_dir / "gen_stateful.py"), "--out", str(plan_path)], label="Pipeline (e): gen_stateful.py")
    run_cmd(
        [
            str(formula_diff_exe),
            "stateful-diff",
            "--plan",
            str(plan_path),
            "--output",
            str(out / "snapshots_cellan.jsonl"),
        ],
        label="Pipeline (e): CELLAN formula_diff stateful-diff",
    )
    run_cmd(
        [
            "powershell.exe",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            str(scripts_dir / "stateful_oracle.ps1"),
            "-Engine",
            engine,
            "-Plan",
            str(plan_path),
            "-OutDir",
            str(out),
        ],
        label=f"Pipeline (e): stateful_oracle.ps1 -{engine}",
    )
    e_path = out / "snapshots_excel.jsonl"
    w_path = out / "snapshots_wps.jsonl"
    return run_stateful_diff(out / "snapshots_cellan.jsonl", e_path if e_path.exists() else None, w_path if w_path.exists() else None, out)


# ---------------------------------------------------------------------------
# Master Report Generation
# ---------------------------------------------------------------------------
def write_master_report(work_dir: Path, dashboard: Dict[str, Any]) -> None:
    lines = [
        "# CELLAN 3-Way Formula Differential Testing — Master Dashboard",
        "",
        f"- **Generated At**: `{dashboard['timestamp']}`",
        f"- **Git HEAD**: `{dashboard['git_head']}`",
        f"- **Oracle Engine Mode**: `{dashboard['engine']}`",
        f"- **Total Wall Time**: `{dashboard['duration_sec']:.1f}s`",
        "",
        "## Pipeline Overview",
        "",
        "| Pipeline | Scope | Key Result |",
        "|---|---|---|",
    ]

    p_a = dashboard["pipelines"].get("a_baseline")
    if p_a and p_a.get("status") == "ok":
        lines.append(
            f"| **(a) Frozen Baseline (17,579)** | 14,737 core / {p_a['total_cases']} total | "
            f"Gate=`{p_a['gate_passed']}`, Core PASS=`{p_a['core_pass']}/{p_a['core_total']}`, "
            f"All PASS=`{p_a['all_counts_vs_excel'].get('PASS',0)}`, "
            f"FORMULA_CHANGED=`{p_a['formula_changed']}`, NO_CACHE=`{p_a['no_cache']}` |"
        )

    p_b = dashboard["pipelines"].get("b_corpus")
    if p_b and p_b.get("status") == "ok":
        wb_count = p_b.get("workbooks_scanned", len(p_b.get("workbooks") or []))
        lines.append(
            f"| **(b) Real Corpus ({wb_count} Workbooks)** | {p_b['total_formula_cells']:,} formula cells | "
            f"Internal diffs=`{p_b['total_internal_diffs']}`, Ext-link diffs=`{p_b['total_external_link_diffs']}`, "
            f"COM verified=`{p_b['total_com_verified']}`, Confirmed CELLAN_BUG=`{p_b['total_com_confirmed_cellan_bugs']}` |"
        )

    p_c = dashboard["pipelines"].get("c_matrix")
    if p_c:
        vc = p_c.get("verdict_counts") or {}
        ms = p_c.get("matrix_stats") or {}
        lines.append(
            f"| **(c) Boundary Matrix (500 Fns)** | {p_c['total_cases']:,} cases ({ms.get('covered_catalog_functions','?')}/500 fns) | "
            f"PASS=`{vc.get('PASS',0)}`, CELLAN_BUG=`{vc.get('CELLAN_BUG',0)}` (non-locale=`{p_c.get('cellan_bug_non_locale',0)}`), "
            f"PREC_WARN=`{vc.get('PRECISION_WARN',0)}`, DIV=`{vc.get('EXCEL_WPS_DIVERGENCE',0)}`, UNSUP=`{vc.get('VERSION_UNSUPPORTED',0)}` |"
        )

    p_d = dashboard["pipelines"].get("d_fuzz")
    if p_d:
        vc = p_d.get("verdict_counts") or {}
        lines.append(
            f"| **(d) Grammar Fuzzer + Shrink** | {p_d['total_cases']:,} cases (seed={p_d.get('fuzz_stats',{}).get('seed')}) | "
            f"PASS=`{vc.get('PASS',0)}`, CELLAN_BUG=`{vc.get('CELLAN_BUG',0)}` (non-locale=`{p_d.get('cellan_bug_non_locale',0)}`), "
            f"DIV=`{vc.get('EXCEL_WPS_DIVERGENCE',0)}`, Minimized=`{len(p_d.get('minimized_bugs') or [])}` |"
        )

    p_e = dashboard["pipelines"].get("e_stateful")
    if p_e:
        lines.append(
            f"| **(e) Stateful Edit Sequences** | {p_e['total_snapshots']} snapshots / {p_e['total_cells_checked']} cells | "
            f"Inc!=Full=`{p_e['incremental_failures']}`, CELLAN_BUG cells=`{p_e['cellan_bug_cells']}`, "
            f"DIV cells=`{p_e['excel_wps_divergence_cells']}` |"
        )

    # Top Root-Cause Buckets across Matrix + Fuzz
    for label, p_obj in [("Matrix (c)", p_c), ("Fuzzer (d)", p_d)]:
        if not p_obj:
            continue
        top = p_obj.get("top_cellan_bug_buckets") or []
        lines += [
            "",
            f"## Top CELLAN_BUG Root-Cause Buckets — {label}",
            "",
            "| Priority | Function | Count | Signature | Sample Formula | CELLAN | Excel | WPS |",
            "|---:|---|---:|---|---|---|---|---|",
        ]
        if not top:
            lines.append("| - | *(none)* | 0 | - | - | - | - | - |")
        else:
            for b in top[:20]:
                s = b["samples"][0]
                fm = s["formula"].replace("|", "\\|")
                lines.append(
                    f"| {b['priority_weight']} | `{b['function']}` | {b['count']} | `{b['diff_signature']}` | `{fm}` | `{s['cellan']}` | `{s['excel']}` | `{s['wps']}` |"
                )

    if p_d and p_d.get("minimized_bugs"):
        lines += [
            "",
            "## Auto-Minimized Reproducers (from Shrinker)",
            "",
            "| Orig ID | Function | Orig Len -> Min Len | Minimized Formula | CELLAN | Expected |",
            "|---|---|---|---:|---|---|",
        ]
        for m in p_d["minimized_bugs"][:20]:
            fm = m["minimized_formula"].replace("|", "\\|")
            lines.append(
                f"| `{m['orig_id']}` | `{m['function']}` | {m['orig_len']} -> {m['minimized_len']} | `{fm}` | `{m.get('cellan')}` | `{m.get('expected')}` |"
            )

    (work_dir / "REPORT.md").write_text("\n".join(lines) + "\n", encoding="utf-8")


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--repo-root", type=Path, default=Path(__file__).resolve().parents[2])
    p.add_argument("--acceptance-dir", type=Path, default=DEFAULT_ACCEPTANCE_DIR)
    p.add_argument("--work-dir", type=Path, default=None, help="Output dir (default <repo>/work/formula_diff)")
    p.add_argument("--pipelines", type=str, default="a,b,c,d,e", help="Comma-separated subset of a,b,c,d,e")
    p.add_argument("--engine", choices=["excel", "wps", "both"], default="both")
    p.add_argument("--formula-diff-exe", type=Path, default=None)
    p.add_argument("--skip-build", action="store_true")
    p.add_argument("--fuzz-count", type=int, default=2200)
    p.add_argument("--seed", type=int, default=20261206)
    p.add_argument("--max-shrink", type=int, default=15)
    p.add_argument("--corpus-verify-limit", type=int, default=60)
    p.add_argument("--corpus-files", type=str, default="", help="Optional comma-separated workbook filenames under --acceptance-dir")
    args = p.parse_args()

    repo_root = args.repo_root.resolve()
    scripts_dir = Path(__file__).resolve().parent
    work_dir = (args.work_dir or (repo_root / "work" / "formula_diff")).resolve()
    work_dir.mkdir(parents=True, exist_ok=True)

    selected = {x.strip().lower() for x in args.pipelines.split(",") if x.strip()}
    t_start = time.monotonic()

    try:
        git_head = subprocess.check_output(["git", "rev-parse", "--short", "HEAD"], cwd=str(repo_root), text=True).strip()
    except Exception:
        git_head = "unknown"

    exe = ensure_formula_diff_exe(repo_root, args.formula_diff_exe, args.skip_build)

    pipelines_out: Dict[str, Any] = {}
    if "a" in selected:
        pipelines_out["a_baseline"] = run_pipeline_a_baseline(exe, args.acceptance_dir, work_dir)
    if "b" in selected:
        explicit_corpus = [x.strip() for x in args.corpus_files.split(",") if x.strip()] or None
        pipelines_out["b_corpus"] = run_pipeline_b_corpus(
            exe, scripts_dir, args.acceptance_dir, work_dir, args.engine, args.corpus_verify_limit, explicit_corpus
        )
    if "c" in selected:
        pipelines_out["c_matrix"] = run_pipeline_c_matrix(repo_root, scripts_dir, exe, work_dir, args.engine)
    if "d" in selected:
        pipelines_out["d_fuzz"] = run_pipeline_d_fuzz(
            scripts_dir, exe, work_dir, args.engine, args.fuzz_count, args.seed, args.max_shrink
        )
    if "e" in selected:
        pipelines_out["e_stateful"] = run_pipeline_e_stateful(scripts_dir, exe, work_dir, args.engine)

    dashboard = {
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "git_head": git_head,
        "engine": args.engine,
        "pipelines_run": sorted(selected),
        "duration_sec": round(time.monotonic() - t_start, 2),
        "pipelines": pipelines_out,
    }
    write_json(work_dir / "summary.json", dashboard)
    write_master_report(work_dir, dashboard)
    print(f"[run_suite] ALL DONE in {dashboard['duration_sec']:.1f}s! Dashboard: {work_dir / 'REPORT.md'}")


if __name__ == "__main__":
    main()
