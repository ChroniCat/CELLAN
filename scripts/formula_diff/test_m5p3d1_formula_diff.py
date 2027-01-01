"""Comprehensive unit tests for M5 P3D-1 Formula Diff Harness fixes:
#22, #25, #27, #28, #32, #34, and #1690.

Runs pure Python + PowerShell 5.1 helper checks in isolated temporary directories
without invoking Cargo or launching real Excel/WPS COM instances.
"""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any, Dict, List

import openpyxl

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from diff_engine import classify_case_3way, planned_steps, run_stateful_diff
from fixture_builder import build_fixture
from gen_matrix import MatrixBuilder
from schema import (
    is_position_sensitive_formula,
    parse_fncat_catalog,
    resolve_sweep_param_plan,
    validate_sweep_call,
    write_json,
    write_jsonl,
)
from shrink import (
    extract_fixture_setup_with_meta,
    export_regression_fixtures,
    normalize_formula_for_dedup,
    regression_dedup_key,
)


def _run_ps_json(script_body: str, *, cwd: Path | None = None) -> Any:
    """Execute a PowerShell 5.1 snippet that emits JSON on stdout and return parsed JSON."""
    proc = subprocess.run(
        [
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script_body,
        ],
        cwd=str(cwd) if cwd else None,
        capture_output=True,
        text=True,
        timeout=60,
    )
    if proc.returncode != 0:
        raise AssertionError(
            f"PowerShell failed (rc={proc.returncode}):\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    text = proc.stdout.strip()
    if not text:
        return None
    return json.loads(text)


def _num(v: float) -> Dict[str, Any]:
    return {"type": "number", "value": float(v)}


def _rec(cid: str, engine: str, val: Dict[str, Any], status: str = "ok") -> Dict[str, Any]:
    return {
        "id": cid,
        "engine": engine,
        "status": status,
        "result": val,
        "spill_truncated": False,
        "guard_clean": True,
    }


class TestIssue22OracleCoordinateBatch(unittest.TestCase):
    """#22 (R02-countercheck-oracle-coordinate-batch)."""

    def test_position_sensitive_formula_detection_python(self) -> None:
        for expr in [
            "=@Data!$D$2:$D$6",
            "=1+@Data!$D$2:$D$6",
            "=SINGLE(Data!$D$2:$D$6)",
            "=_xlfn.SINGLE(Data!$D$2:$D$6)",
            "=ROW()",
            "=COLUMN()",
            "=SHEET()",
            '=CELL("row")',
            '=INDIRECT("R2C4",FALSE)',
            '=INDIRECT("Data!R[1]C",FALSE)',
            "=A1+1",
            "=SUM(A1:A3)",
        ]:
            with self.subTest(pos_sensitive=expr):
                self.assertTrue(is_position_sensitive_formula(expr))

        for expr in [
            '=TEXT(0,"@")',
            '=TEXT("abc","@")',
            "=SUM(Data!$D$2:$D$6)",
            "=ROW(Data!$D$2:$D$6)",
            '=INDIRECT("Data!D2")',
            '=CELL("address",Data!$B$8)',
            "=LOG10(100)",
            "=SUM('My Sheet'!$A$1:$B$2)",
        ]:
            with self.subTest(not_pos_sensitive=expr):
                self.assertFalse(is_position_sensitive_formula(expr))

    def test_gen_matrix_pins_implicit_intersection_cases(self) -> None:
        with tempfile.TemporaryDirectory(prefix="m5p3d1_22_mat_") as td:
            root = Path(td)
            fmap = build_fixture(root / "fixture.xlsx", root / "fixture_map.json")
            catalog = parse_fncat_catalog(REPO_ROOT)
            builder = MatrixBuilder(fmap, catalog)
            builder.gen_operators_and_coercion()
            builder.gen_text_suite()
            cases = builder.cases

            at_cases = [c for c in cases if c["formula"] == "=@Data!$D$2:$D$6"]
            self.assertEqual(len(at_cases), 2, "expected pinned A1 and A2 cases for =@Data!$D$2:$D$6")
            coords = {(c["sheet"], c["cell"]) for c in at_cases}
            self.assertEqual(coords, {("Eval", "A1"), ("Eval", "A2")})
            for c in at_cases:
                self.assertTrue(c["isolated"])
                self.assertTrue(c["position_sensitive"])
                self.assertIn("position_sensitive", c["tags"])

            text_at = [c for c in cases if c["formula"] == '=TEXT(0,"@")']
            self.assertEqual(len(text_at), 1)
            self.assertFalse(text_at[0]["isolated"])
            self.assertFalse(text_at[0]["position_sensitive"])

    def test_oracle_com_ps1_routing_invariant_to_batch_order_and_size(self) -> None:
        oracle_ps1 = (HERE / "oracle_com.ps1").resolve()
        cases = [
            {"id": "C_SUM", "formula": "=SUM(Data!$D$2:$D$6)", "sheet": "Eval", "cell": "A1", "isolated": False, "is_array": False},
            {"id": "C_AT_A1", "formula": "=@Data!$D$2:$D$6", "sheet": "Eval", "cell": "A1", "isolated": False, "is_array": False},
            {"id": "C_AT_A2", "formula": "=@Data!$D$2:$D$6", "sheet": "Eval", "cell": "A2", "isolated": False, "is_array": False},
            {"id": "C_ROW_C7", "formula": "=ROW()", "sheet": "Eval", "cell": "C7", "isolated": False, "is_array": False},
            {"id": "C_PIN_B3", "formula": "=1+2", "sheet": "Eval", "cell": "B3", "isolated": False, "is_array": False},
            {"id": "C_TEXT_AT", "formula": '=TEXT(0,"@")', "sheet": "Eval", "cell": "A1", "isolated": False, "is_array": False},
        ]
        with tempfile.TemporaryDirectory(prefix="m5p3d1_22_ps_") as td:
            cases_file = Path(td) / "cases.json"
            write_json(cases_file, cases)
            ps = f"""
$ErrorActionPreference = 'Stop'
. '{str(oracle_ps1).replace("'", "''")}'
$raw = Get-Content -LiteralPath '{str(cases_file).replace("'", "''")}' -Raw -Encoding UTF8 | ConvertFrom-Json
$fwd = New-Object System.Collections.ArrayList
foreach ($x in $raw) {{ [void]$fwd.Add($x) }}
$rev = New-Object System.Collections.ArrayList
for ($i = $raw.Count - 1; $i -ge 0; $i--) {{ [void]$rev.Add($raw[$i]) }}

$r_fwd_b1   = Get-OracleCaseRouting -AllCases $fwd -BatchSize 1
$r_fwd_b2   = Get-OracleCaseRouting -AllCases $fwd -BatchSize 2
$r_rev_b2   = Get-OracleCaseRouting -AllCases $rev -BatchSize 2
$r_fwd_b100 = Get-OracleCaseRouting -AllCases $fwd -BatchSize 100

$out = [ordered]@{{
    fwd_b1   = [ordered]@{{ coords = $r_fwd_b1.coords_by_id;   phases = $r_fwd_b1.phase_by_id }}
    fwd_b2   = [ordered]@{{ coords = $r_fwd_b2.coords_by_id;   phases = $r_fwd_b2.phase_by_id }}
    rev_b2   = [ordered]@{{ coords = $r_rev_b2.coords_by_id;   phases = $r_rev_b2.phase_by_id }}
    fwd_b100 = [ordered]@{{ coords = $r_fwd_b100.coords_by_id; phases = $r_fwd_b100.phase_by_id }}
}}
$out | ConvertTo-Json -Depth 6
"""
            res = _run_ps_json(ps)

        expected_pinned = {
            "C_AT_A1": "Eval!A1",
            "C_AT_A2": "Eval!A2",
            "C_ROW_C7": "Eval!C7",
            "C_PIN_B3": "Eval!B3",
        }
        for run_key in ("fwd_b1", "fwd_b2", "rev_b2", "fwd_b100"):
            run_data = res[run_key]
            for cid, want_coord in expected_pinned.items():
                self.assertEqual(run_data["phases"][cid], "isolated", f"{run_key}:{cid}")
                self.assertEqual(run_data["coords"][cid], want_coord, f"{run_key}:{cid}")
            # Non-position-sensitive string-literal "@" stays in fast scalar batch
            self.assertEqual(run_data["phases"]["C_TEXT_AT"], "scalar", run_key)
            self.assertEqual(run_data["phases"]["C_SUM"], "scalar", run_key)


class TestIssue25PrecisionMetadata(unittest.TestCase):
    """#25 (R02-countercheck-precision-metadata)."""

    def test_divergent_precision_warn_follows_matched_ref_symmetrically(self) -> None:
        case = {"id": "PREC-1", "function": "RATE", "formula": "=RATE(12,-900,10000)", "tol_class": "default"}

        # CELLAN=1.0000005, Excel=10, WPS=1 -> close to WPS (abs_diff = 5e-7, NOT 8.9999995!)
        res_wps = classify_case_3way(
            case,
            _rec("PREC-1", "cellan", _num(1.0000005)),
            _rec("PREC-1", "excel", _num(10.0)),
            _rec("PREC-1", "wps", _num(1.0)),
        )
        # Swapped: CELLAN=1.0000005, Excel=1, WPS=10 -> close to Excel (abs_diff = 5e-7)
        res_excel = classify_case_3way(
            case,
            _rec("PREC-1", "cellan", _num(1.0000005)),
            _rec("PREC-1", "excel", _num(1.0)),
            _rec("PREC-1", "wps", _num(10.0)),
        )

        self.assertEqual(res_wps["verdict"], "PRECISION_WARN")
        self.assertEqual(res_wps["oracle_mode"], "divergent")
        self.assertEqual(res_wps["matched_ref"], "wps")
        self.assertEqual(res_wps["cellan_aligns_with"], "wps")
        self.assertEqual(res_wps["diff_signature"], "divergent_prec:number_precision_warn")
        self.assertAlmostEqual(res_wps["abs_diff"], 5e-7, places=12)
        self.assertAlmostEqual(res_wps["max_delta"], 5e-7, places=12)
        self.assertAlmostEqual(res_wps["wps_diff"]["abs_diff"], 5e-7, places=12)
        self.assertEqual(res_wps["wps_diff"]["verdict"], "PRECISION_WARN")
        self.assertAlmostEqual(res_wps["excel_diff"]["abs_diff"], 8.9999995, places=9)
        self.assertEqual(res_wps["excel_diff"]["verdict"], "DIFF")

        # Symmetric swap assertions
        self.assertEqual(res_excel["verdict"], res_wps["verdict"])
        self.assertEqual(res_excel["oracle_mode"], res_wps["oracle_mode"])
        self.assertEqual(res_excel["matched_ref"], "excel")
        self.assertEqual(res_excel["cellan_aligns_with"], "excel")
        self.assertEqual(res_excel["diff_signature"], res_wps["diff_signature"])
        self.assertAlmostEqual(res_excel["abs_diff"], res_wps["abs_diff"], places=12)
        self.assertAlmostEqual(res_excel["max_delta"], res_wps["max_delta"], places=12)
        self.assertAlmostEqual(res_excel["rel_diff"], res_wps["rel_diff"], places=12)
        self.assertEqual(res_excel["tolerance"], res_wps["tolerance"])
        self.assertEqual(res_excel["excel_diff"], res_wps["wps_diff"])
        self.assertEqual(res_excel["wps_diff"], res_wps["excel_diff"])

    def test_consensus_and_three_way_swap_symmetry(self) -> None:
        case = {"id": "SYM-1", "function": "SUM", "formula": "=SUM(1,2)", "tol_class": "default"}

        # Consensus PASS where CELLAN matches WPS exactly (0.0) and is PRECISION_WARN vs Excel (2e-7)
        c1 = classify_case_3way(
            case,
            _rec("SYM-1", "cellan", _num(1.0)),
            _rec("SYM-1", "excel", _num(1.0 + 2e-7)),
            _rec("SYM-1", "wps", _num(1.0)),
        )
        c2 = classify_case_3way(
            case,
            _rec("SYM-1", "cellan", _num(1.0)),
            _rec("SYM-1", "excel", _num(1.0)),
            _rec("SYM-1", "wps", _num(1.0 + 2e-7)),
        )
        self.assertEqual(c1["verdict"], "PASS")
        self.assertEqual(c1["matched_ref"], "wps")
        self.assertAlmostEqual(c1["abs_diff"], 0.0, places=15)
        self.assertEqual(c2["verdict"], "PASS")
        self.assertEqual(c2["matched_ref"], "excel")
        self.assertAlmostEqual(c2["abs_diff"], 0.0, places=15)

        # Three-way split swap symmetry: CELLAN=5, Excel=10, WPS=1 vs swapped
        s1 = classify_case_3way(
            case,
            _rec("SYM-1", "cellan", _num(5.0)),
            _rec("SYM-1", "excel", _num(10.0)),
            _rec("SYM-1", "wps", _num(1.0)),
        )
        s2 = classify_case_3way(
            case,
            _rec("SYM-1", "cellan", _num(5.0)),
            _rec("SYM-1", "excel", _num(1.0)),
            _rec("SYM-1", "wps", _num(10.0)),
        )
        self.assertEqual(s1["verdict"], "CELLAN_BUG")
        self.assertEqual(s2["verdict"], "CELLAN_BUG")
        self.assertEqual(s1["abs_diff"], s2["abs_diff"])
        self.assertAlmostEqual(s1["abs_diff"], 4.0, places=12)
        self.assertEqual(s1["excel_diff"], s2["wps_diff"])
        self.assertEqual(s1["wps_diff"], s2["excel_diff"])


class TestIssue27ShrinkLiteralDedup(unittest.TestCase):
    """#27 (R02-countercheck-shrink-literal-dedup)."""

    def test_lexical_normalization_preserves_literals_and_range_intersection(self) -> None:
        # Whitespace inside string literals preserved verbatim
        self.assertNotEqual(
            normalize_formula_for_dedup('=LEN("a ")'),
            normalize_formula_for_dedup('=LEN("a")'),
        )
        self.assertEqual(
            normalize_formula_for_dedup('=len( "a " )'),
            normalize_formula_for_dedup('=LEN("a ")'),
        )

        # Case inside string literals preserved verbatim (including escaped "")
        self.assertNotEqual(
            normalize_formula_for_dedup('=EXACT("a", "A")'),
            normalize_formula_for_dedup('=EXACT("a", "a")'),
        )
        self.assertEqual(
            normalize_formula_for_dedup('=exact("a""b ", "A""B")'),
            '=EXACT("a""b ","A""B")',
        )

        # Range-intersection whitespace preserved as a single space
        self.assertEqual(
            normalize_formula_for_dedup("=sum( a1:c3   b2:d4 )"),
            "=SUM(A1:C3 B2:D4)",
        )
        self.assertNotEqual(
            normalize_formula_for_dedup("=SUM(A1:C3 B2:D4)"),
            normalize_formula_for_dedup("=SUM(A1:C3, B2:D4)"),
        )
        self.assertEqual(
            normalize_formula_for_dedup("=SUM((A1:C3)  (B2:D4))"),
            "=SUM((A1:C3) (B2:D4))",
        )
        self.assertEqual(
            normalize_formula_for_dedup("=SUM('My Sheet'!a1:b2   'My Sheet'!b1:c2)"),
            "=SUM('My Sheet'!A1:B2 'My Sheet'!B1:C2)",
        )

    def test_export_regression_preserves_literal_intersection_and_seed_variants(self) -> None:
        minimized = [
            {"orig_id": "M1", "minimized_formula": '=LEN("a ")', "function": "LEN", "expected": _num(2)},
            {"orig_id": "M2", "minimized_formula": '=LEN("a")', "function": "LEN", "expected": _num(1)},
            {"orig_id": "M3", "minimized_formula": '=EXACT("a", "A")', "function": "EXACT", "expected": {"type": "boolean", "value": False}},
            {"orig_id": "M4", "minimized_formula": '=EXACT("a", "a")', "function": "EXACT", "expected": {"type": "boolean", "value": True}},
            {"orig_id": "M5", "minimized_formula": "=SUM(A1:C3 B2:D4)", "function": "SUM", "expected": _num(10)},
            {"orig_id": "M6", "minimized_formula": "=SUM(A1:C3, B2:D4)", "function": "SUM", "expected": _num(20)},
            # True formatting-only duplicate of M1 -> must be deduplicated!
            {"orig_id": "M1_DUP", "minimized_formula": '=len( "a " )', "function": "LEN", "expected": _num(2)},
            # Same formula =A1+1 with different seed inputs and expected results -> BOTH kept!
            {
                "orig_id": "S1",
                "minimized_formula": "=A1+1",
                "function": "EXPR",
                "setup": [{"sheet": "Eval", "cell": "A1", "value": _num(1)}],
                "expected": _num(2),
            },
            {
                "orig_id": "S2",
                "minimized_formula": "=A1+1",
                "function": "EXPR",
                "setup": [{"sheet": "Eval", "cell": "A1", "value": {"type": "string", "value": "x"}}],
                "expected": {"type": "error", "value": "#VALUE!"},
            },
        ]
        with tempfile.TemporaryDirectory(prefix="m5p3d1_27_") as td:
            out_path = Path(td) / "reg.jsonl"
            summary = export_regression_fixtures(minimized, out_path, fixture_xlsx=None)
            self.assertEqual(summary["exported_count"], 8)
            exported_src_ids = [c["source_case_id"] for c in summary["exported"]]
            self.assertEqual(exported_src_ids, ["M1", "M2", "M3", "M4", "M5", "M6", "S1", "S2"])

        # Direct dedup key check for differing expected values
        k1 = regression_dedup_key("=A1+1", _num(2), [{"sheet": "Eval", "cell": "A1", "value": _num(1)}])
        k2 = regression_dedup_key("=A1+1", _num(3), [{"sheet": "Eval", "cell": "A1", "value": _num(2)}])
        self.assertNotEqual(k1, k2)


class TestIssue28ShrinkMissingInputs(unittest.TestCase):
    """#28 (R02-countercheck-shrink-missing-inputs)."""

    def _make_dynamic_fixture(self, path: Path) -> None:
        wb = openpyxl.Workbook()
        ws = wb.active
        ws.title = "Data"
        ws["A1"] = 10
        ws["D2"] = 10
        ws["D3"] = 20
        ws["D4"] = 30
        ws["D5"] = 40
        ws["D6"] = 50
        ws2 = wb.create_sheet("Sheet2")
        ws2["B1"] = 77
        wb.create_sheet("Eval")
        wb.save(path)

    def test_extracts_offset_and_indirect_dynamic_targets(self) -> None:
        with tempfile.TemporaryDirectory(prefix="m5p3d1_28_") as td:
            fx = Path(td) / "fixture.xlsx"
            self._make_dynamic_fixture(fx)

            # OFFSET(Data!$D$2,1,0,3,1) references Data!D3:D5 (20+30+40 = 90)
            setup_off, _, meta_off = extract_fixture_setup_with_meta(
                "=SUM(OFFSET(Data!$D$2,1,0,3,1))",
                fx,
            )
            off_cells = {(it["sheet"], it["cell"]): it["value"]["value"] for it in setup_off}
            self.assertEqual(off_cells[("Data", "D3")], 20.0)
            self.assertEqual(off_cells[("Data", "D4")], 30.0)
            self.assertEqual(off_cells[("Data", "D5")], 40.0)
            self.assertIn("OFFSET", meta_off["dynamic_ref_functions"])
            self.assertEqual(meta_off["unresolved_dynamic_refs"], [])

            # INDIRECT("Data!A1") must extract Data!A1 = 10
            setup_ind, _, meta_ind = extract_fixture_setup_with_meta(
                '=INDIRECT("Data!A1")',
                fx,
            )
            ind_cells = {(it["sheet"], it["cell"]): it["value"]["value"] for it in setup_ind}
            self.assertEqual(ind_cells[("Data", "A1")], 10.0)
            self.assertIn("INDIRECT", meta_ind["dynamic_ref_functions"])
            self.assertEqual(meta_ind["unresolved_dynamic_refs"], [])

            # INDIRECT R1C1 syntax
            setup_r1c1, _, meta_r1c1 = extract_fixture_setup_with_meta(
                '=SUM(INDIRECT("Data!R2C4:R4C4",FALSE))',
                fx,
            )
            r1c1_cells = {(it["sheet"], it["cell"]): it["value"]["value"] for it in setup_r1c1}
            self.assertEqual(r1c1_cells[("Data", "D2")], 10.0)
            self.assertEqual(r1c1_cells[("Data", "D3")], 20.0)
            self.assertEqual(r1c1_cells[("Data", "D4")], 30.0)
            self.assertEqual(meta_r1c1["unresolved_dynamic_refs"], [])

            # Non-literal dynamic INDIRECT("Data!D"&2) bundles bounded Data slice
            setup_dyn, _, meta_dyn = extract_fixture_setup_with_meta(
                '=INDIRECT("Data!D"&2)',
                fx,
            )
            self.assertIn("Data", meta_dyn["bundled_slice_sheets"])
            self.assertTrue(any(it["sheet"] == "Data" and it["cell"] == "D2" for it in setup_dyn))

    def test_skips_unreproducible_dynamic_cases_instead_of_emitting_broken_jsonl(self) -> None:
        minimized = [
            {
                "orig_id": "DYN-OFF",
                "minimized_formula": "=SUM(OFFSET(Data!$D$2,1,0,3,1))",
                "function": "SUM",
                "expected": _num(90),
                "cellan": _num(85),
            },
            {
                "orig_id": "DYN-IND",
                "minimized_formula": '=INDIRECT("Data!A1")',
                "function": "INDIRECT",
                "expected": _num(10),
                "cellan": _num(0),
            },
        ]

        with tempfile.TemporaryDirectory(prefix="m5p3d1_28_exp_") as td:
            root = Path(td)
            # Case A: No fixture available -> dynamic inputs cannot be encapsulated -> skipped!
            out_no_fx = root / "no_fx.jsonl"
            s_no_fx = export_regression_fixtures(minimized, out_no_fx, fixture_xlsx=None)
            self.assertEqual(s_no_fx["exported_count"], 0)
            self.assertEqual(s_no_fx["skipped_non_standalone_count"], 2)
            self.assertTrue((root / "no_fx.non_standalone.json").is_file())
            self.assertEqual(out_no_fx.read_text(encoding="utf-8").strip(), "")

            # Case B: Fixture present + standalone replay verifier fails for one and passes for one
            fx = root / "fixture.xlsx"
            self._make_dynamic_fixture(fx)

            def fake_replay(rec: Dict[str, Any]):
                if rec["source_case_id"] == "DYN-OFF":
                    cells = {(it["sheet"], it["cell"]): it["value"]["value"] for it in (rec.get("setup") or [])}
                    total = sum(cells.get(("Data", f"D{r}"), 0.0) for r in (3, 4, 5))
                    if total == 90.0:
                        return True, _num(90.0), "standalone_replay_matches_expected"
                    return False, _num(total), "standalone_replay_mismatch"
                return False, {"type": "error", "value": "#REF!"}, "standalone_replay_mismatch"

            out_verified = root / "verified.jsonl"
            s_ver = export_regression_fixtures(
                minimized,
                out_verified,
                fixture_xlsx=fx,
                replay_verifier=fake_replay,
            )
            self.assertEqual(s_ver["exported_count"], 1)
            self.assertEqual(s_ver["skipped_non_standalone_count"], 1)
            self.assertEqual(s_ver["exported"][0]["source_case_id"], "DYN-OFF")
            self.assertTrue(s_ver["exported"][0]["standalone_reproducible"])
            self.assertEqual(s_ver["skipped_non_standalone"][0]["source_case_id"], "DYN-IND")
            self.assertFalse(s_ver["skipped_non_standalone"][0]["standalone_reproducible"])


class TestIssue34SweepOptionalPrefix(unittest.TestCase):
    """#34 (R02-countercheck-sweep-optional-prefix)."""

    def test_optional_prefix_and_callback_sweep_generation_and_validation(self) -> None:
        catalog = parse_fncat_catalog(REPO_ROOT)
        by_name = {e["name"]: e for e in catalog}

        for fn in ("REDUCE", "SCAN"):
            entry = by_name[fn]
            self.assertTrue(entry["has_optional_prefix"])
            self.assertTrue(entry["has_required_trailing_callback"])
            plan = resolve_sweep_param_plan(entry)
            self.assertEqual([p["name"] for p in plan["baseline_slots"]], ["initial_value", "array", "lambda"])
            self.assertEqual(plan["injectable_indices"], [0, 1])
            self.assertIsNotNone(plan["omitted_prefix_slots"])

        map_plan = resolve_sweep_param_plan(by_name["MAP"])
        self.assertEqual([p["name"] for p in map_plan["baseline_slots"]], ["array1", "lambda"])
        self.assertEqual([p["name"] for p in map_plan["optional_slots"]], ["array1", "array2", "lambda"])
        self.assertEqual(map_plan["injectable_indices"], [0])

        # Validator must reject broken truncated / double-lambda / missing-callback calls
        self.assertIsNotNone(validate_sweep_call(by_name["REDUCE"], "=REDUCE(0,Data!$D$2:$D$6)"))
        self.assertIsNotNone(validate_sweep_call(by_name["SCAN"], "=SCAN(Data!$B$2,Data!$D$2:$D$6)"))
        self.assertIsNotNone(validate_sweep_call(by_name["MAP"], "=MAP(Data!$D$2:$D$6,Data!$B$2)"))
        self.assertIsNotNone(
            validate_sweep_call(by_name["MAP"], "=MAP(Data!$D$2:$D$6,LAMBDA(x,x+1),LAMBDA(x,x+1))")
        )
        # Validator must accept valid calls including omitted leading optional slot
        self.assertIsNone(validate_sweep_call(by_name["REDUCE"], "=REDUCE(,Data!$D$2:$D$6,LAMBDA(acc,v,acc+v))"))
        self.assertIsNone(validate_sweep_call(by_name["MAP"], "=MAP(Data!$D$2:$D$6,Data!$E$2:$E$6,LAMBDA(a,b,a+b))"))

        with tempfile.TemporaryDirectory(prefix="m5p3d1_34_") as td:
            root = Path(td)
            fmap = build_fixture(root / "fixture.xlsx", root / "fixture_map.json")
            builder = MatrixBuilder(fmap, catalog)
            builder.gen_universal_500_poison_sweep()
            cases = builder.cases

            for fn in ("REDUCE", "SCAN"):
                sw = [c for c in cases if c["function"] == fn and "sweep" in c["tags"]]
                self.assertEqual(len(sw), 17, f"{fn} should have 17 valid sweep cases")
                for c in sw:
                    self.assertIsNone(validate_sweep_call(by_name[fn], c["formula"]), c["formula"])
                    self.assertIn("LAMBDA(acc,v,acc+v)", c["formula"])
                self.assertTrue(any(c["formula"].startswith(f"={fn}(,") for c in sw))

            map_sw = [c for c in cases if c["function"] == "MAP" and "sweep" in c["tags"]]
            self.assertEqual(len(map_sw), 12)
            for c in map_sw:
                self.assertIsNone(validate_sweep_call(by_name["MAP"], c["formula"]), c["formula"])
            self.assertTrue(any("LAMBDA(a,b,a+b)" in c["formula"] for c in map_sw))


class TestIssue32StatefulParity(unittest.TestCase):
    """#32 (R02-countercheck-stateful-parity)."""

    def test_stateful_oracle_ps1_sort_default_hidden_kind_and_step_watch_overrides(self) -> None:
        stateful_ps1 = (HERE / "stateful_oracle.ps1").resolve()
        ps = f"""
$ErrorActionPreference = 'Stop'
. '{str(stateful_ps1).replace("'", "''")}'

# 1) Sort ascending default normalization
$ascOmitted = Resolve-SortAscending ([pscustomobject]@{{ op = 'sort_range'; range = 'A1:A4'; key_col = 'A' }})
$ascNull    = Resolve-SortAscending ([pscustomobject]@{{ op = 'sort_range'; ascending = $null }})
$ascFalse   = Resolve-SortAscending ([pscustomobject]@{{ op = 'sort_range'; ascending = $false }})
$ascTrue    = Resolve-SortAscending ([pscustomobject]@{{ op = 'sort_range'; ascending = $true }})

# 2) Row hide kind normalization + error on unknown kind
$kindOmitted = Resolve-RowHiddenKind ([pscustomobject]@{{ op = 'set_row_hidden'; hidden = $true }})
$kindUser    = Resolve-RowHiddenKind ([pscustomobject]@{{ op = 'set_row_hidden'; kind = 'user' }})
$kindFilter  = Resolve-RowHiddenKind ([pscustomobject]@{{ op = 'set_row_hidden'; kind = 'filter' }})
$badKindErr  = ''
try {{ $null = Resolve-RowHiddenKind ([pscustomobject]@{{ op = 'set_row_hidden'; kind = 'bogus' }}) }}
catch {{ $badKindErr = $_.Exception.Message }}

# 3) Per-step watch_ranges / watches / watch overrides
$testPlan = [pscustomobject]@{{
    plan_id = 'P1'
    watches = @([pscustomobject]@{{ sheet = 'S1'; range = 'A1:A1' }})
    watch   = @([pscustomobject]@{{ sheet = 'S1'; cell = 'A1' }})
}}
$step0Cfg = Resolve-StepWatchConfig -PlanObj $testPlan -Step $null
$step1 = [pscustomobject]@{{
    step = 1
    watches = @([pscustomobject]@{{ sheet = 'S1'; range = 'B1:B1' }})
    watch = @()
}}
$step1Cfg = Resolve-StepWatchConfig -PlanObj $testPlan -Step $step1

# 4) Execute-StatefulOp against mock COM workbook (no real Excel launched!)
$log = New-Object System.Collections.ArrayList
$ws = New-Object PSObject
$ws | Add-Member -NotePropertyName Name -NotePropertyValue 'S1'
$ws | Add-Member -NotePropertyName AutoFilterMode -NotePropertyValue $false
$ws | Add-Member -NotePropertyName _log -NotePropertyValue $log
$ws | Add-Member -MemberType ScriptMethod -Name Range -Value {{
    param($addr)
    $parentLog = $this._log
    $rObj = New-Object PSObject
    $rObj | Add-Member -NotePropertyName Address -NotePropertyValue $addr
    $rObj | Add-Member -NotePropertyName Row -NotePropertyValue 1
    $rObj | Add-Member -NotePropertyName Column -NotePropertyValue 1
    $rObj | Add-Member -NotePropertyName Value2 -NotePropertyValue $null
    $er = New-Object PSObject
    $er | Add-Member -NotePropertyName _addr -NotePropertyValue $addr
    $er | Add-Member -NotePropertyName _log -NotePropertyValue $parentLog
    $er | Add-Member -MemberType ScriptProperty -Name Hidden -Value {{ return $false }} -SecondValue {{
        param($v)
        [void]$this._log.Add("ManualHidden:$($this._addr)=$v")
    }}
    $rObj | Add-Member -NotePropertyName EntireRow -NotePropertyValue $er
    $rObj | Add-Member -NotePropertyName _log -NotePropertyValue $parentLog
    $rObj | Add-Member -MemberType ScriptMethod -Name Sort -Value {{
        param($keyRng, $order, $k2, $t2, $o2, $k3, $o3, $hdr)
        [void]$this._log.Add("Sort:$($this.Address):order=${{order}}:hdr=${{hdr}}")
        return $true
    }}
    $rObj | Add-Member -MemberType ScriptMethod -Name AutoFilter -Value {{
        param($field, $criteria)
        [void]$this._log.Add("AutoFilter:$($this.Address):field=${{field}}:criteria=${{criteria}}")
        return $true
    }}
    $rObj | Add-Member -MemberType ScriptMethod -Name ClearContents -Value {{
        [void]$this._log.Add("Clear:$($this.Address)")
    }}
    return $rObj
}}
$sheetsObj = New-Object PSObject
$sheetsObj | Add-Member -NotePropertyName _ws -NotePropertyValue $ws
$sheetsObj | Add-Member -MemberType ScriptMethod -Name Item -Value {{ param($n) return $this._ws }}
$wb = New-Object PSObject
$wb | Add-Member -NotePropertyName Worksheets -NotePropertyValue $sheetsObj

$rowState = @{{}}
Execute-StatefulOp -Workbook $wb -Op ([pscustomobject]@{{ op='sort_range'; sheet='S1'; range='A1:A4'; key_col='A'; has_header=$true }}) -UseFormula2 $true -RowVisibilityState $rowState
Execute-StatefulOp -Workbook $wb -Op ([pscustomobject]@{{ op='sort_range'; sheet='S1'; range='A1:A4'; key_col='A'; ascending=$false; has_header=$true }}) -UseFormula2 $true -RowVisibilityState $rowState
Execute-StatefulOp -Workbook $wb -Op ([pscustomobject]@{{ op='set_row_hidden'; sheet='S1'; rows=@(3); hidden=$true; kind='user' }}) -UseFormula2 $true -RowVisibilityState $rowState
Execute-StatefulOp -Workbook $wb -Op ([pscustomobject]@{{ op='set_row_hidden'; sheet='S1'; rows=@(4); hidden=$true; kind='filter' }}) -UseFormula2 $true -RowVisibilityState $rowState

[ordered]@{{
    asc_omitted = $ascOmitted
    asc_null = $ascNull
    asc_false = $ascFalse
    asc_true = $ascTrue
    kind_omitted = $kindOmitted
    kind_user = $kindUser
    kind_filter = $kindFilter
    bad_kind_err = $badKindErr
    step0_ranges = @($step0Cfg.watch_ranges | ForEach-Object {{ "$($_.sheet)!$($_.range)" }})
    step1_ranges = @($step1Cfg.watch_ranges | ForEach-Object {{ "$($_.sheet)!$($_.range)" }})
    step1_anchors_count = $step1Cfg.watch.Count
    op_log = @($log)
}} | ConvertTo-Json -Depth 6
"""
        res = _run_ps_json(ps)
        self.assertTrue(res["asc_omitted"])
        self.assertTrue(res["asc_null"])
        self.assertFalse(res["asc_false"])
        self.assertTrue(res["asc_true"])
        self.assertEqual(res["kind_omitted"], "user")
        self.assertEqual(res["kind_user"], "user")
        self.assertEqual(res["kind_filter"], "filter")
        self.assertIn("bogus", res["bad_kind_err"])
        self.assertEqual(res["step0_ranges"], ["S1!A1:A1"])
        self.assertEqual(res["step1_ranges"], ["S1!B1:B1"])
        self.assertEqual(res["step1_anchors_count"], 0)
        # Verify omitted ascending passed order=1 (xlAscending), explicit false passed order=2
        self.assertIn("Sort:A1:A4:order=1:hdr=1", res["op_log"])
        self.assertIn("Sort:A1:A4:order=2:hdr=1", res["op_log"])
        # Verify manual hide used EntireRow.Hidden, filter hide used AutoFilter on ZZ helper col
        self.assertIn("ManualHidden:3:3=True", res["op_log"])
        self.assertTrue(any(e.startswith("AutoFilter:ZZ1:ZZ4:field=1:criteria=SHOW") for e in res["op_log"]))

    def test_stateful_oracle_ps1_capture_snapshot_honors_per_step_observe_range(self) -> None:
        stateful_ps1 = (HERE / "stateful_oracle.ps1").resolve()
        ps = f"""
$ErrorActionPreference = 'Stop'
. '{str(stateful_ps1).replace("'", "''")}'

$ws = New-Object PSObject
$ws | Add-Member -NotePropertyName Name -NotePropertyValue 'S1'
$ws | Add-Member -MemberType ScriptMethod -Name Range -Value {{
    param($addr)
    $rObj = New-Object PSObject
    $rowsObj = [pscustomobject]@{{ Count = 1 }}
    $colsObj = [pscustomobject]@{{ Count = 1 }}
    $rObj | Add-Member -NotePropertyName Rows -NotePropertyValue $rowsObj
    $rObj | Add-Member -NotePropertyName Columns -NotePropertyValue $colsObj
    if ($addr -eq 'A1' -or $addr -eq 'A1:A1') {{
        $rObj | Add-Member -NotePropertyName Row -NotePropertyValue 1
        $rObj | Add-Member -NotePropertyName Column -NotePropertyValue 1
        $rObj | Add-Member -NotePropertyName Value2 -NotePropertyValue 11.0
        $rObj | Add-Member -NotePropertyName Formula2 -NotePropertyValue '11'
        $rObj | Add-Member -NotePropertyName Formula -NotePropertyValue '11'
    }} elseif ($addr -eq 'B1' -or $addr -eq 'B1:B1') {{
        $rObj | Add-Member -NotePropertyName Row -NotePropertyValue 1
        $rObj | Add-Member -NotePropertyName Column -NotePropertyValue 2
        $rObj | Add-Member -NotePropertyName Value2 -NotePropertyValue 22.0
        $rObj | Add-Member -NotePropertyName Formula2 -NotePropertyValue '22'
        $rObj | Add-Member -NotePropertyName Formula -NotePropertyValue '22'
    }} else {{
        throw "Unexpected range observed: $addr"
    }}
    return $rObj
}}
$sheetsObj = New-Object PSObject
$sheetsObj | Add-Member -NotePropertyName _ws -NotePropertyValue $ws
$sheetsObj | Add-Member -MemberType ScriptMethod -Name Item -Value {{ param($n) return $this._ws }}
$wb = New-Object PSObject
$wb | Add-Member -NotePropertyName Worksheets -NotePropertyValue $sheetsObj

$testPlan = [pscustomobject]@{{
    plan_id = 'P_OBS_COM'
    watches = @([pscustomobject]@{{ sheet = 'S1'; range = 'A1:A1' }})
    watch   = @()
}}
$step1 = [pscustomobject]@{{
    step = 1
    watches = @([pscustomobject]@{{ sheet = 'S1'; range = 'B1:B1' }})
}}
$snap0 = Capture-Snapshot -Workbook $wb -PlanObj $testPlan -EngineName 'excel' -StepNum 0 -StepName 'initial' -UseFormula2 $true -HasSpillSupported $false
$snap1 = Capture-Snapshot -Workbook $wb -PlanObj $testPlan -EngineName 'excel' -StepNum 1 -Step $step1 -StepName 'obs_b1' -UseFormula2 $true -HasSpillSupported $false

[ordered]@{{
    snap0_keys = @($snap0.cells.Keys)
    snap1_keys = @($snap1.cells.Keys)
    snap1_b1   = $snap1.cells['S1!B1'].result.value
}} | ConvertTo-Json -Depth 6
"""
        res = _run_ps_json(ps)
        self.assertEqual(res["snap0_keys"], ["S1!A1"])
        self.assertEqual(res["snap1_keys"], ["S1!B1"])
        self.assertEqual(res["snap1_b1"], 22.0)

    def test_diff_engine_reports_explicit_missing_observation_reasons(self) -> None:
        with tempfile.TemporaryDirectory(prefix="m5p3d1_32_diff_") as td:
            root = Path(td)
            plan_path = root / "single_plan.json"
            # Single-plan dict (not wrapped in a list!) with per-step watch
            write_json(
                plan_path,
                {
                    "plan_id": "P_OBS",
                    "watch": [{"sheet": "S1", "cell": "A1"}],
                    "steps": [
                        {"step": 1, "name": "obs_b1", "watch": [{"sheet": "S1", "cell": "B1"}], "ops": []},
                        {"step": 2, "name": "missing_snap", "watch": [{"sheet": "S1", "cell": "B1"}], "ops": []},
                    ],
                },
            )
            expected = planned_steps(plan_path)
            self.assertEqual(expected[("P_OBS", 0)], {"S1!A1"})
            self.assertEqual(expected[("P_OBS", 1)], {"S1!B1"})

            c_path = root / "snapshots_cellan.jsonl"
            e_path = root / "snapshots_excel.jsonl"
            write_jsonl(
                c_path,
                [
                    {
                        "plan_id": "P_OBS",
                        "engine": "cellan",
                        "step": 0,
                        "name": "initial",
                        "incremental_matches_full": True,
                        "incremental_diffs": [],
                        "cells": {"S1!A1": {"result": _num(10)}},
                    },
                    {
                        "plan_id": "P_OBS",
                        "engine": "cellan",
                        "step": 1,
                        "name": "obs_b1",
                        "incremental_matches_full": True,
                        "incremental_diffs": [],
                        "cells": {"S1!B1": {"result": _num(20)}},
                    },
                    {
                        "plan_id": "P_OBS",
                        "engine": "cellan",
                        "step": 2,
                        "name": "missing_snap",
                        "incremental_matches_full": True,
                        "incremental_diffs": [],
                        "cells": {"S1!B1": {"result": _num(30)}},
                    },
                ],
            )
            # Excel mistakenly observed S1!A1 instead of S1!B1 on step 1, and omitted step 2 completely!
            write_jsonl(
                e_path,
                [
                    {
                        "plan_id": "P_OBS",
                        "engine": "excel",
                        "step": 0,
                        "name": "initial",
                        "cells": {"S1!A1": {"result": _num(10)}},
                    },
                    {
                        "plan_id": "P_OBS",
                        "engine": "excel",
                        "step": 1,
                        "name": "obs_b1",
                        "cells": {"S1!A1": {"result": _num(10)}},
                    },
                ],
            )

            out_dir = root / "out"
            summary = run_stateful_diff(c_path, e_path, None, out_dir, plan_path=plan_path)
            self.assertEqual(summary["status"], "incomplete")
            self.assertTrue(summary["incomplete"])
            self.assertGreaterEqual(summary["missing_observation_count"], 3)

            obs_by_key = {
                (o["step"], o["engine"], o["cell"]): o["reason"]
                for o in summary["missing_observations"]
            }
            self.assertEqual(obs_by_key[(1, "cellan", "S1!A1")], "missing_cell")
            self.assertEqual(obs_by_key[(1, "excel", "S1!B1")], "missing_cell")
            self.assertEqual(obs_by_key[(2, "excel", "S1!B1")], "missing_snapshot")


class TestIssue1690StatefulRelativeWorkbook(unittest.TestCase):
    """#1690 (R12-coverage-stateful-relative-wb)."""

    def test_stateful_oracle_ps1_relative_workbook_priority_and_loud_failure(self) -> None:
        stateful_ps1 = (HERE / "stateful_oracle.ps1").resolve()
        with tempfile.TemporaryDirectory(prefix="m5p3d1_1690_") as td:
            root = Path(td)
            plan_dir = root / "plans"
            cwd_dir = root / "cwd"
            plan_dir.mkdir()
            cwd_dir.mkdir()

            plan_wb = plan_dir / "book.xlsx"
            cwd_wb = cwd_dir / "book.xlsx"
            cwd_only = cwd_dir / "cwd_only.xlsx"
            plan_wb.write_bytes(b"plan-wb")
            cwd_wb.write_bytes(b"cwd-wb")
            cwd_only.write_bytes(b"cwd-only")

            plan_file = plan_dir / "plan.json"
            plan_file.write_text("{}", encoding="utf-8")

            ps = f"""
$ErrorActionPreference = 'Stop'
. '{str(stateful_ps1).replace("'", "''")}'
$pPlan = Resolve-PlanWorkbookPath -PlanPath '{str(plan_file).replace("'", "''")}' -WorkbookSpec 'book.xlsx' -WorkingDirectory '{str(cwd_dir).replace("'", "''")}'
$pCwd  = Resolve-PlanWorkbookPath -PlanPath '{str(plan_file).replace("'", "''")}' -WorkbookSpec 'cwd_only.xlsx' -WorkingDirectory '{str(cwd_dir).replace("'", "''")}'
$pAbs  = Resolve-PlanWorkbookPath -PlanPath '{str(plan_file).replace("'", "''")}' -WorkbookSpec '{str(cwd_only).replace("'", "''")}' -WorkingDirectory '{str(cwd_dir).replace("'", "''")}'
$pNone = Resolve-PlanWorkbookPath -PlanPath '{str(plan_file).replace("'", "''")}' -WorkbookSpec '' -WorkingDirectory '{str(cwd_dir).replace("'", "''")}'
$missErr = ''
try {{
    $null = Resolve-PlanWorkbookPath -PlanPath '{str(plan_file).replace("'", "''")}' -WorkbookSpec 'no_such_book.xlsx' -WorkingDirectory '{str(cwd_dir).replace("'", "''")}'
}} catch {{
    $missErr = $_.Exception.Message
}}
[ordered]@{{
    plan_priority = $pPlan
    cwd_fallback  = $pCwd
    abs_direct    = $pAbs
    empty_spec    = $pNone
    missing_err   = $missErr
}} | ConvertTo-Json -Depth 4
"""
            res = _run_ps_json(ps)
            self.assertEqual(Path(res["plan_priority"]).resolve(), plan_wb.resolve())
            self.assertEqual(Path(res["cwd_fallback"]).resolve(), cwd_only.resolve())
            self.assertEqual(Path(res["abs_direct"]).resolve(), cwd_only.resolve())
            self.assertIsNone(res["empty_spec"])
            self.assertIn("no_such_book.xlsx", res["missing_err"])
            self.assertIn("plan directory", res["missing_err"])

            # Invoking stateful_oracle.ps1 directly with a missing workbook MUST fail loudly
            # before ever launching Excel COM!
            bad_plan = plan_dir / "bad_plan.json"
            write_json(
                bad_plan,
                {
                    "plan_id": "BAD-REL-WB",
                    "workbook": "missing_relative.xlsx",
                    "watch": [{"sheet": "Data", "cell": "A1"}],
                    "steps": [],
                },
            )
            out_dir = root / "out"
            proc = subprocess.run(
                [
                    "powershell.exe",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(stateful_ps1),
                    "-Engine",
                    "excel",
                    "-Plan",
                    str(bad_plan),
                    "-OutDir",
                    str(out_dir),
                ],
                cwd=str(cwd_dir),
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(proc.returncode, 0, "missing workbook must fail loudly")
            combined = proc.stdout + "\n" + proc.stderr
            self.assertIn("missing_relative.xlsx", combined)
            # Confirm no blank snapshot was silently produced
            self.assertFalse((out_dir / "snapshots_excel.jsonl").exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
