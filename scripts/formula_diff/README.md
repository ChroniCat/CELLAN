# CELLAN 3-Way Formula Differential Testing Framework

Industrial-grade, reproducible 3-Way formula differential testing suite comparing **CELLAN (`sheetcore`)**, **Microsoft Excel (COM)**, and **Kingsoft WPS Spreadsheets (COM)**.

## Reading a run

The suite uses a fresh subdirectory for each pipeline invocation. The dashboard lists the directories. A failed run may leave diagnostic files. Accept results only after a zero exit and a current summary. A failed comparison or incomplete coverage cannot stand in for a measured match.

The frozen baseline checks the pinned manifest, reference files, comparison script, all result IDs and 14,737 registered core cases. The corpus report separates requested cells from successful observations. The stateful report counts local incremental checks, comparable cells, missing steps and missing anchors separately. A typed blank is a measured value. A missing record is a coverage gap.

For deterministic offline checks run `python -I -B scripts/formula_diff/test_reference_runs.py` and `powershell.exe -NoProfile -File scripts/test-office-session.ps1`.

## Architecture & Components

All scripts live in `scripts/formula_diff/` and write runtime artifacts exclusively under `work/formula_diff/` (ignored by `.gitignore`). Source acceptance files in the external `--acceptance-dir` (default `D:\CELLAN-acceptance`) are strictly **read-only**.

| File | Role |
|---|---|
| `schema.py` | Shared Schema v1 `ValueObj` normalization, canonical error codes, tiered tolerance classes, volatile/locale/dynamic-array metadata, `fncat.rs` parser, JSONL I/O. |
| `fixture_builder.py` | Builds the multi-sheet `fixture.xlsx` (`Data`, `HiddenRows`, `Sheet2`, `Eval`) and `fixture_map.json` containing 69 poison scalars (blank, `""`, `0`/`-0`, numeric strings, Unicode/CJK, wildcards, booleans, all errors, 1900 leap-year boundary serials `1/59/60/61`) and 37 structured ranges/matrices/tables. |
| `oracle_com.ps1` | High-speed bulk COM Oracle supporting `-Engine excel\|wps\|both`. Uses batched 2D `Range.Formula2` writes (auto-fallback `Range.Formula` + recursive bisection on syntax errors), `xlCalculationManual` + `CalculateFullRebuild`, witness-verified sticky-`xlPending` recovery for Excel 2021, bulk `Range.Value2` reads with CVErr decoding + zh-CN `#溢出!` rich-error `.Text` cross-check, automatic horizontal/vertical spill detection & isolated array-slot retry, and strict `Hwnd->PID` private-instance cleanup (never touches pre-existing user `et.exe` / `EXCEL.EXE`). |
| `gen_matrix.py` | Parses all 500 implemented functions from `crates/core/src/formula/fncat.rs` and generates **14,100+** boundary & poison-value cases covering 500/500 catalog functions across 3 layers (operator/coercion matrix, domain boundary suites, universal 500-function single-argument poison sweep). |
| `gen_fuzz.py` | Reproducible (`--seed`) AST grammar fuzzer generating **2,200+** multi-level nested formulas combining math, logic, lookups, text, dates, conditional aggregation, array broadcasting, `@` implicit intersection, `LET`/`LAMBDA`, and dynamic array combinators. |
| `gen_stateful.py` & `stateful_oracle.ps1` | Generates 4 realistic stateful financial & engine edit plans (`fin_pnl_model`, `sort_and_lookup_model`, `dynamic_array_spill_lifecycle`, `hidden_rows_subtotal_lifecycle`) and executes them step-by-step in Excel & WPS COM without clipboard races (`Copy(dest)`, `Value2`, `Formula2R1C1`). |
| `verify_corpus_com.ps1` | Opens a temporary copy of real acceptance workbooks (`.xlsx`/`.xls`) in private Excel/WPS COM (`ForceFullCalculation = $false`) to verify live recalculated values of flagged `scan-corpus` diff cells in their authentic multi-sheet workbook context. |
| `diff_engine.py` | 3-Way comparator & root-cause clusterer (`PASS`, `CELLAN_BUG`, `PRECISION_WARN`, `EXCEL_WPS_DIVERGENCE`, `VERSION_UNSUPPORTED`, `VOLATILE_SKIP`). Handles Excel 2021 vs WPS 29690 `#NAME?` function complementarity (`oracle_mode: consensus \| excel_only \| wps_only \| divergent \| none_supported`), strict typing (`blank != ""`), tiered tolerances (`exact: 0`, `default: abs=1e-12/rel=1e-9`, `iterative: abs=1e-9/rel=1e-7`), `-0.0` normalization, nonfinite interception, guard/truncation enforcement, and financial-priority root-cause bucketing. |
| `shrink.py` | Excel formula AST parser + batched delta-debugging shrinker that simplifies failing `CELLAN_BUG` formulas to shortest reproducers verified against both CELLAN and COM Oracle, and exports minimal regression fixtures (`--export-regression`) for `crates/core/tests/formula_diff_regression.rs`. |
| `run_suite.py` | One-command orchestrator chaining all 5 pipelines `(a)..(e)` into a unified `work/formula_diff/summary.json` and `work/formula_diff/REPORT.md`. |

## Quick Start (Windows PowerShell 5.1)

Run from the repository root:

```powershell
# Full 5-pipeline end-to-end run (auto-builds release formula_diff.exe)
python scripts\formula_diff\run_suite.py --pipelines a,b,c,d,e --engine both

# Run selected pipelines (e.g., matrix + fuzz + stateful only)
python scripts\formula_diff\run_suite.py --pipelines c,d,e --engine both --skip-build

# Run standalone components
python scripts\formula_diff\gen_matrix.py --out-dir work\formula_diff\matrix
python scripts\formula_diff\gen_fuzz.py --out-dir work\formula_diff\fuzz --count 2200 --seed 20261206
powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts\formula_diff\oracle_com.ps1 -Engine both -Cases work\formula_diff\fuzz\cases.jsonl -Fixture work\formula_diff\fuzz\fixture.xlsx -OutDir work\formula_diff\fuzz
python scripts\formula_diff\gen_stateful.py --out work\formula_diff\stateful\plan.json
powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts\formula_diff\stateful_oracle.ps1 -Engine both -Plan work\formula_diff\stateful\plan.json -OutDir work\formula_diff\stateful
python scripts\formula_diff\diff_engine.py --mode batch --cases work\formula_diff\fuzz\cases.jsonl --cellan work\formula_diff\fuzz\actual.jsonl --excel work\formula_diff\fuzz\oracle_excel.jsonl --wps work\formula_diff\fuzz\oracle_wps.jsonl --out-dir work\formula_diff\fuzz
```

## 3-Way Arbitration & Tolerance Policy

- **Excel 2021 vs WPS 29690 Complementarity**: When only one COM engine returns `#NAME?` (not caused by intentional `#NAME?` poison input) while the other produces a valid result, CELLAN is graded strictly against the supporting engine (`excel_only` or `wps_only`) rather than misclassifying as `EXCEL_WPS_DIVERGENCE`. Only when neither engine supports a function (e.g. `REGEX*`) is the case marked `VERSION_UNSUPPORTED`.
- **Tolerances**:
  - `exact`: `abs=0, rel=0`
  - `default`: `abs=1e-12, rel=1e-9` (warn band up to `1e-8 / 1e-6`)
  - `iterative` (IRR/XIRR/RATE/YIELD, inverse distributions, BESSEL, ETS, matrix inversion): `abs=1e-9, rel=1e-7` (warn band up to `1e-6 / 1e-5`)
- **Strict Guards**: `nonfinite` (`NaN`/`Inf`), `spill_truncated: true`, and `guard_clean: false` are never allowed to pass silently. Locale-sensitive functions (`TEXT`, `VALUE`, `DATEVALUE`, `DOLLAR`, `FIXED`, `RMB`, `NUMBERSTRING`, `DATESTRING`, DBCS `*B`) are tracked separately alongside non-locale bugs.
- **Process Safety**: Every PowerShell COM script snapshots pre-existing `EXCEL` / `et` / `wps` PIDs and validates `$hwnd -> GetWindowThreadProcessId` + `Workbooks.Count == 0` before claiming instance ownership; `Quit()` is called only on owned private instances, and processes are never killed by name.
