"""Offline behavior checks for T07/T09. No child process or host is used."""
from __future__ import annotations

import csv
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import reference_runs as runs
FD = HERE
import run_suite as suite
from schema import read_jsonl, write_json, write_jsonl


def num(n):
    return {"type": "number", "value": n}


def opt(command, name):
    return command[command.index(name) + 1]


def snap(engine, step, amount):
    return dict(plan_id="p", engine=engine, step=step, name="initial" if not step else "edit",
                incremental_matches_full=True if engine == "cellan" else None,
                incremental_diffs=[], cells={f"Demo!A{i}": {"result": num(amount + i), "formula": None}
                                              for i in (1, 2)})


class ComparisonRuns(unittest.TestCase):
    def setUp(self):
        work = ROOT / "target"
        work.mkdir(exist_ok=True)
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(dir=work, prefix="case-")))
        self.enterContext(patch.dict(os.environ, {k: str(self.root) for k in (
            "TEMP", "TMP", "TMPDIR", "LOCALAPPDATA", "APPDATA")}))
        self.enterContext(patch.object(tempfile, "tempdir", str(self.root)))
        self.enterContext(patch.object(subprocess, "Popen", side_effect=AssertionError("No subprocess")))
        self.enterContext(patch.object(suite, "run_cmd", self.command))
        self.stub_exe = self.root / "not-run.exe"
        self.value, self.mode = 1, "ok"
        self.data = self.root / "data"
        self.data.mkdir()
        (self.data / "demo.xlsx").write_bytes(b"synthetic read-only input")
        self.calls = []
        self.outdir = None

    def local(self, path):
        output = Path(path).resolve()
        self.assertTrue(output.is_relative_to(self.root), output)
        return output

    def command(self, args, **kw):
        # Replace the process boundary, not the orchestration, gate, diff, or report.
        args = list(map(str, args))
        self.calls.append(args)
        if "recalc-workbook" in args:
            self.local(opt(args, "--output")).write_bytes(b"test recalc")
        elif "--reference" in args:
            directory = self.local(opt(args, "--output"))
            directory.mkdir(exist_ok=True, parents=True)
            write_json(directory / "summary.json", dict(cases=len(self.results),
                       counts={"PASS": sum(ok for _, ok in self.results),
                               "VALUE_DIFF": sum(not ok for _, ok in self.results)},
                       reference_differences=sum(not ok for _, ok in self.results)))
            with (directory / "differences.csv").open("w", encoding="utf-8", newline="") as f:
                out = csv.writer(f)
                out.writerow("id function status reason reference_match formula actual reference".split())
                for cid, ok in self.results:
                    out.writerow([cid, "SUM", "PASS" if ok else "VALUE_DIFF",
                                  "pass" if ok else "mismatch", ok, "=SUM(2)", 2 if ok else 7, 2])
        elif "scan-corpus" in args:
            out = self.local(opt(args, "--output"))
            out.mkdir(exist_ok=True, parents=True)
            rows = [dict(sheet="Demo", cell=addr, status="value_diff", formula="=SUM(2)",
                         cached=num(77), recalculated=num(2)) for addr in ("A1", "A2")]
            write_jsonl(out / "cells.jsonl", [] if self.mode == "no-targets" else rows)
            write_json(out / "summary.json", {"formula_cells": 0 if self.mode == "no-targets" else len(rows)})
        elif "--out-dir" in args:
            out = self.local(opt(args, "--out-dir"))
            out.mkdir(exist_ok=True, parents=True)
            if "--seed" in args:
                self.assertEqual(int(opt(args, "--seed")), self.value)
                write_json(out / "fuzz_stats.json", {"seed": self.value})
            else:
                write_json(out / "matrix_stats.json", {"total_cases": 1})
            if "--fixture" not in args:
                (out / "fixture.xlsx").write_bytes(b"new fixture")
                write_json(out / "fixture_map.json", {"tag": self.value})
            write_jsonl(out / "cases.jsonl", [
                dict(id="one", formula=f"=SUM({self.value})", function="SUM")])
        elif "eval-batch" in args:
            out = self.local(opt(args, "--output"))
            rows = read_jsonl(self.local(opt(args, "--cases")))
            write_jsonl(out, [dict(**r, engine="cellan", status="ok", result=num(self.value)) for r in rows])
            write_json(out.with_suffix(".meta.json"), dict(total_cases=1, engine="cellan"))
        elif "--out" in args:
            write_json(self.local(opt(args, "--out")), [
                dict(plan_id="p", sheets=[dict(name="Demo", cells=[])],
                     watch=[dict(sheet="Demo", cell=addr) for addr in ("A1", "A2")],
                     steps=[dict(step=1, name="edit", ops=[])])])
        elif "stateful-diff" in args:
            rows = [snap("cellan", n, self.value) for n in (0, 1)]
            if self.mode == "no-local":
                rows = []
            if self.mode == "missing-both":
                rows.pop()
            if self.mode == "missing-anchor-both":
                del rows[1]["cells"]["Demo!A2"]
            if self.mode == "local-diverge":
                rows[1]["incremental_matches_full"] = False
            write_jsonl(self.local(opt(args, "--output")), rows)
        elif "-Engine" in args:
            out = self.local(opt(args, "-OutDir"))
            out.mkdir(exist_ok=True, parents=True)
            self.outdir = out
            requested = opt(args, "-Engine")
            for e in (("excel", "wps") if requested == "both" else (requested,)):
                self.host(args, out, e)
        else:
            self.fail(f"Unknown stub operation {args}")

    def host(self, args, out, engine):
        mode = self.mode
        value = 77 if mode == "old-cache" else self.value
        if "-Targets" in args:
            prefix = "corpus"
            source = read_jsonl(self.local(opt(args, "-Targets")))
            rows = [dict(**t, engine=engine, status="ok", result=num(value)) for t in source]
            if mode == "wrong-cell":
                rows[1]["cell"] = "B1"
            if mode == "wrong-book":
                rows[1]["workbook"] = "old-demo.xlsx"
        elif "-Plan" in args:
            prefix = "snapshots"
            rows = [snap(engine, n, value) for n in (0, 1)]
            if mode in ("missing-step", "missing-both"):
                rows.pop()
            elif mode == "duplicate":
                rows.append(rows[1].copy())
            elif mode == "misnumbered":
                rows[1]["step"] = 2
            elif mode == "other-plan":
                rows[1]["plan_id"] = "another"
            elif mode in ("missing-cell", "missing-anchor-both"):
                del rows[1]["cells"]["Demo!A2"]
            elif mode == "reordered":
                rows.reverse()
            elif mode == "wrong-amounts":
                rows[1] = snap(engine, 1, value + 100)
            elif mode == "no-reference":
                rows = []
        else:
            prefix = "oracle"
            source = read_jsonl(self.local(opt(args, "-Cases")))
            rows = [dict(**t, status="ok", engine=engine, result=num(value)) for t in source]
            if mode == "same-id-old-formula":
                rows[0]["formula"] = "=SUM(1)"
            if mode == "no-result":
                rows = []
        inputs = {key[1:].lower(): hashlib.sha256(Path(opt(args, key)).read_bytes()).hexdigest()
                  for key in ("-Cases", "-Fixture", "-Targets", "-Workbook", "-Plan") if key in args}
        if mode == "wrong-input":
            inputs[next(iter(inputs))] = "0" * 64
        filename = out / f"{prefix}_{engine}.jsonl"
        if mode == "unchanged":
            return
        if mode == "missing":
            rows = []
        if mode == "missing-row":
            rows.pop()
        if mode == "read-error":
            rows[-1].update(status="eval_error", result=None)
        if mode != "open-failed":
            write_jsonl(filename, rows)
        if mode != "no-meta":
            write_json(filename.with_suffix(".meta.json"), dict(
                engine=("wps" if mode == "wrong-meta" else engine),
                available=mode != "missing", engine_version="16.0" if engine == "excel" else "12.0",
                new_private_instance=True, target_count=2, case_count=len(rows), inputs=inputs,
                snapshot_count=len(rows), workbook="old-demo.xlsx" if mode == "wrong-book" else "demo.xlsx",
                error=mode if mode in ("missing", "open-failed", "timeout") else None,
                calculated=mode not in ("timeout", "open-failed", "missing")))

    def frozen(self, ids, results, expect):
        root = self.data / suite.DEFAULT_BASELINE_SUBDIR
        root.mkdir(exist_ok=True)
        for name in ("04_CELLAN_formula_diagnostics_6c645ee.xlsx", "Excel_reference.xlsx", "compare_recalculated.py"):
            (root / name).write_bytes(b"synthetic")
        write_json(root / "cases_manifest.json", {"cases": [
            {"id": k, "formula": "=SUM(2)", "required": True} for k in self.universe
        ], "arrays": []})
        # An independent, fixed test declaration. Never sign a damaged ID list.
        expected = {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                    for p in root.iterdir() if p.name != "core_case_ids.txt"}
        expected["core_case_ids.txt"] = hashlib.sha256("\n".join(self.universe).encode()).hexdigest()
        if ids is not None:
            (root / "core_case_ids.txt").write_bytes("\n".join(ids).encode())
        self.results = results
        try:
            with patch.object(runs, "FROZEN", expected):
                summary = suite.run_pipeline_a_baseline(self.stub_exe, self.data, self.root / "runs")
        except (ValueError, FileNotFoundError):
            if expect:
                raise
            return
        self.assertIs(summary.get("gate_passed"), expect, summary.get("core_status_counts"))

    def test_t09_core_ids_are_complete_unique_and_tied_to_results(self):
        self.universe = [f"syn-{i:05d}" for i in range(14737)]
        ok = [(k, True) for k in self.universe]
        wrong = ok[:-1] + [(ok[-1][0], False)]
        # First use an absent manifest of IDs. Positive data is entirely synthetic.
        for name, ids, rows, accepted in [
            ("absent", None, wrong, False), ("empty", [], wrong, False),
            ("omitted-error", self.universe[:-1], wrong, False),
            ("duplicate-id", self.universe + self.universe[:1], ok, False),
            ("replacement-id", self.universe[:-1] + ["extra"], ok + [("extra", True)], False),
            ("missing-result", self.universe, ok[:-1], False),
            ("duplicate-error-then-pass", self.universe, wrong + ok[-1:], False),
            ("counted-error", self.universe, wrong, False),
            ("complete", self.universe, ok, True),
        ]:
            with self.subTest(name=name):
                self.frozen(ids, rows, accepted)

    def pipeline(self, key, engine, mode="ok", value=2, folder="reuse"):
        self.mode, self.value = mode, value
        out = self.root / folder
        if key == "b":
            return suite.run_pipeline_b_corpus(self.stub_exe, FD, self.data, out, engine,
                                               corpus_files=["demo.xlsx"])
        if key == "c":
            return suite.run_pipeline_c_matrix(ROOT, FD, self.stub_exe, out, engine)
        if key == "d":
            return suite.run_pipeline_d_fuzz(FD, self.stub_exe, out, engine, 1, value, 0)
        if key == "e":
            return suite.run_pipeline_e_stateful(FD, self.stub_exe, out, engine)
        self.fail(key)

    def test_t07_batch_uses_selected_engine_only(self):
        for key in ("c", "d"):
            for selected in ("excel", "wps"):
                with self.subTest(pipeline=key, selected=selected):
                    folder = key + selected
                    both = self.pipeline(key, "both", value=1, folder=folder)
                    self.assertEqual(both["oracle_mode_counts"], {"consensus": 1})
                    again = self.pipeline(key, selected, folder=folder)
                    fresh = self.pipeline(key, selected, folder=folder + "-fresh")
                    for summary in (again, fresh):
                        self.assertEqual(summary["oracle_mode_counts"], {selected + "_only": 1})
                        self.assertEqual(summary["verdict_counts"], {"PASS": 1})
                        self.assertIsNone(summary["wps_meta" if selected == "excel" else "excel_meta"])

    def test_t07_requested_engine_must_publish_fresh_matching_results(self):
        for mode in ("unchanged", "same-input-no-write", "no-result", "no-meta", "wrong-meta", "same-id-old-formula", "wrong-input"):
            with self.subTest(mode=mode):
                same = mode == "same-input-no-write"
                previous = self.pipeline("d", "excel", value=2 if same else 1, folder=mode)
                self.assertEqual(previous["verdict_counts"], {"PASS": 1})
                try:
                    result = self.pipeline("d", "excel", mode="unchanged" if same else mode, folder=mode)
                except (ValueError, FileNotFoundError):
                    continue
                # Neither a false PASS nor a false CELLAN_BUG is admissible.
                self.assertEqual(result.get("cellan_bug_total", 0), 0)
                self.assertFalse(result.get("verdict_counts", {}).get("PASS"))
                self.assertFalse(result.get("oracle_mode_counts", {}).get("excel_only"))

    def test_t07_fuzz_does_not_adopt_a_previous_matrix_fixture_by_existence(self):
        matrix = self.root / "reuse/matrix"
        matrix.mkdir(parents=True)
        (matrix / "fixture.xlsx").write_bytes(b"previous failed session")
        write_json(matrix / "fixture_map.json", {"unrelated": 1})
        result = self.pipeline("d", "excel")
        self.assertEqual(result["verdict_counts"], {"PASS": 1})
        generate = next(args for args in self.calls if "--seed" in args)
        self.assertNotIn("--fixture", generate, "No successful C stage in this invocation")
        self.assertEqual((matrix / "fixture.xlsx").read_bytes(), b"previous failed session")

    def test_t09_corpus_verified_counts_only_successful_comparisons(self):
        for mode, expected in (("ok", 2), ("missing", 0), ("open-failed", 0),
                               ("timeout", 0), ("read-error", 1), ("no-targets", 0),
                               ("wrong-cell", 1), ("wrong-book", 0), ("missing-row", 1), ("wrong-input", 0)):
            with self.subTest(mode=mode):
                if mode == "open-failed":
                    previous = self.pipeline("b", "excel", mode="old-cache", folder=mode)
                    self.assertEqual(previous["total_com_confirmed_cellan_bugs"], 2)
                calls = len(self.calls)
                report = self.pipeline("b", "excel", mode=mode, folder=mode)
                self.assertEqual(report["total_com_verified"], expected)
                self.assertEqual(report["total_com_confirmed_cellan_bugs"], 0)
                self.assertEqual(report["workbooks"][0]["com_verified_sample"], expected)
                self.assertEqual(any("-Engine" in a for a in self.calls[calls:]), mode != "no-targets")

    def test_t07_corpus_and_stateful_ignore_previous_wps(self):
        for key in ("b", "e"):
            with self.subTest(pipeline=key):
                self.pipeline(key, "both", mode="old-cache", folder=key)
                current = self.pipeline(key, "excel", folder=key)
                clean = self.pipeline(key, "excel", folder=key + "-fresh")
                if key == "b":
                    self.assertEqual(current["workbooks"][0]["com_verdict_counts"],
                                     clean["workbooks"][0]["com_verdict_counts"])
                    self.assertEqual(current["total_com_verified"], 2)
                else:
                    self.assertEqual(current["excel_wps_divergence_cells"], 0)
                    self.assertEqual(current["cellan_bug_cells"], 0)
                    self.assertEqual(current["total_cells_checked"], clean["total_cells_checked"])

    def test_t09_step_cell_and_engine_coverage(self):
        for mode, comparable, bugs in [
            ("ok", 4, 0), ("wrong-amounts", 4, 2), ("no-reference", 0, 0),
            ("no-local", 0, 0), ("misnumbered", 2, 0), ("missing-cell", 3, 0),
            ("missing-step", 2, 0), ("missing-both", 2, 0), ("wrong-input", 0, 0), ("duplicate", 2, 0),
            ("missing-anchor-both", 3, 0), ("other-plan", 2, 0), ("local-diverge", 4, 0), ("reordered", 4, 0),
        ]:
            with self.subTest(mode=mode):
                report = self.pipeline("e", "excel", mode=mode, folder=mode)
                self.assertEqual(report["cellan_bug_cells"], bugs)
                self.assertEqual(report["incremental_failures"], int(mode == "local-diverge"))
                external = report.get("external_cells_checked", report.get("total_cells_checked"))
                self.assertEqual(external, comparable)
                if comparable < 4:
                    self.assertTrue(report.get("incomplete") or report.get("coverage_errors")
                                    or report.get("status") in ("error", "incomplete", "failed"),
                                    "Partial evidence must be distinguished from a clean comparison")


if __name__ == "__main__":
    unittest.main(verbosity=2)
