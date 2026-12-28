#!/usr/bin/env python3
"""Build the shared read-only fixture workbook (`fixture.xlsx`) and coordinate map
(`fixture_map.json`) used by `gen_matrix.py`, `gen_fuzz.py`, `formula_diff eval-batch`,
and `oracle_com.ps1`.

Sheets created:
- `Data`: comprehensive poison scalars, typed ranges, lookup tables, matrices,
  dates (including 1900 leap-year boundary serials 1/59/60/61), cashflows,
  database table + criteria ranges, and grouped tables.
- `HiddenRows`: rows 4 and 7 explicitly hidden for SUBTOTAL / AGGREGATE tests.
- `Sheet2`: cross-sheet reference targets & 3D reference data.
- `Eval`: clean empty worksheet for batch formula evaluation.
"""
from __future__ import annotations

import argparse
from pathlib import Path
from typing import Any, Dict

import openpyxl

from output_paths import FileOutputs, check_workbook, staged_files
from schema import read_json, write_json


def new_fixture(output_xlsx: Path) -> tuple[openpyxl.Workbook, Dict[str, Any]]:
    """Build in memory; the map always names the published workbook, not a stage."""
    wb = openpyxl.Workbook()
    ws = wb.active
    ws.title = "Data"

    # ------------------------------------------------------------------
    # Section 1: Poison & Boundary Scalars (Column A = label, Column B = value)
    # Every scalar coordinate is documented in `scalars` map.
    # ------------------------------------------------------------------
    ws["A1"] = "Label"
    ws["B1"] = "Value"

    scalar_defs = [
        ("blank", None),               # B2: true empty cell
        ("empty_str", '=""'),          # B3: formula returning ""
        ("zero", 0),                   # B4
        ("neg_zero", "=-0"),           # B5: negative zero formula
        ("one", 1),                    # B6
        ("neg_one", -1),               # B7
        ("pos_int", 42),               # B8
        ("neg_int", -17),              # B9
        ("pos_float", 3.14159265358979),  # B10
        ("neg_float", -2.5),           # B11
        ("half", 0.5),                 # B12
        ("neg_half", -0.5),            # B13
        ("big_num", 1e15),             # B14
        ("huge_num", 1e100),           # B15
        ("tiny_num", 1e-12),           # B16
        ("very_tiny", 1e-100),         # B17
        ("num_str_5", "5"),            # B18: numeric string
        ("num_str_neg", "-3.5"),       # B19
        ("num_str_zero", "0"),         # B20
        ("num_str_pad", "007"),        # B21
        ("num_str_comma", "1,234.50"), # B22
        ("text_abc", "abc"),           # B23
        ("text_ABC", "ABC"),           # B24
        ("text_hello", "Hello World"), # B25
        ("text_cjk", "中文测试"),       # B26
        ("text_fin", "财务报表2025"),   # B27
        ("text_fullwidth", "ＡＢＣ１２３"), # B28
        ("text_spaces", "  trim   me  "),  # B29
        ("text_wild_star", "a*b"),     # B30
        ("text_wild_q", "a?c"),        # B31
        ("text_wild_esc", "a~*b"),     # B32
        ("bool_true", True),           # B33
        ("bool_false", False),         # B34
        ("err_div0", "=1/0"),          # B35: #DIV/0!
        ("err_na", "=NA()"),           # B36: #N/A
        ("err_value", '="abc"+1'),     # B37: #VALUE!
        ("err_num", "=SQRT(-1)"),      # B38: #NUM!
        ("err_ref", "=#REF!"),         # B39: #REF!
        ("err_name", "=#NAME?"),       # B40: #NAME?
        ("err_null", "=#NULL!"),       # B41: #NULL!
        ("date_1900_01_01", 1),        # B42: 1900-01-01
        ("date_1900_02_28", 59),       # B43: 1900-02-28
        ("date_1900_02_29", 60),       # B44: Lotus 1900 leap day
        ("date_1900_03_01", 61),       # B45: 1900-03-01
        ("date_2024_01_15", 45306),    # B46: 2024-01-15 (Monday)
        ("date_2024_02_29", 45351),    # B47: 2024-02-29 (leap day)
        ("date_2024_06_30", 45473),    # B48: 2024-06-30
        ("date_2025_01_01", 45658),    # B49: 2025-01-01
        ("date_2026_12_31", 46387),    # B50: 2026-12-31
        ("time_quarter", 0.25),        # B51: 06:00:00
        ("time_noon", 0.5),            # B52: 12:00:00
        ("time_evening", 0.78125),     # B53: 18:45:00
        ("datetime_val", 45306.5625),  # B54: 2024-01-15 13:30:00
        ("date_str_iso", "2024-01-15"),# B55
        ("time_str", "14:30:15"),      # B56
        ("complex_a", "3+4i"),         # B57
        ("complex_b", "1-2i"),         # B58
        ("complex_j", "5j"),           # B59
        ("bin_str", "1010"),           # B60
        ("hex_str", "FF"),             # B61
        ("oct_str", "77"),             # B62
        ("roman_str", "XLII"),         # B63
        ("csv_text", "apple,banana,cherry,date"),  # B64
        ("multi_delim_text", "a,b;c,d;e,f"),       # B65
        ("regex_text", "Order-2025-0042 Total: 123.45 USD"),  # B66
        ("formula_cell", "=B6+B8"),    # B67: 43 (for ISFORMULA/FORMULATEXT)
        ("prob_05", 0.5),              # B68
        ("prob_095", 0.95),            # B69
        ("small_pos", 0.05),           # B70
    ]

    scalars: Dict[str, str] = {}
    for idx, (label, val) in enumerate(scalar_defs, start=2):
        ws.cell(row=idx, column=1, value=label)
        if val is not None:
            ws.cell(row=idx, column=2, value=val)
        scalars[label] = f"Data!$B${idx}"

    # ------------------------------------------------------------------
    # Section 2: Standard 1D Ranges (Columns D..M, Rows 1..11)
    # ------------------------------------------------------------------
    # D2:D11 - pure numeric (with negatives, zero, duplicates)
    ws["D1"] = "NumRange"
    num_range = [10, 20, 30, 40, 50, -10, 0, 20, 15.5, 25.5]
    for i, v in enumerate(num_range, start=2):
        ws.cell(row=i, column=4, value=v)

    # E2:E11 - strictly positive numbers (for GEOMEAN, HARMEAN, LOGEST, GROWTH)
    ws["E1"] = "PosNumRange"
    pos_range = [2, 4, 8, 16, 5, 10, 12, 6, 3, 9]
    for i, v in enumerate(pos_range, start=2):
        ws.cell(row=i, column=5, value=v)

    # F2:F11 - mixed types (numbers, text, numeric-text, bools, blank, "")
    ws["F1"] = "MixedRange"
    mixed_range = [10, "20", "abc", True, False, None, '=""', -5, 0, "中文"]
    for i, v in enumerate(mixed_range, start=2):
        if v is not None:
            ws.cell(row=i, column=6, value=v)

    # G2:G11 - numeric range containing an error (#DIV/0!)
    ws["G1"] = "ErrRange"
    err_range = [10, 20, "=1/0", 40, 50, 60, "=NA()", 80, 90, 100]
    for i, v in enumerate(err_range, start=2):
        ws.cell(row=i, column=7, value=v)

    # H2:H11 - sorted ascending keys (10..100)
    ws["H1"] = "SortedAsc"
    for i, v in enumerate([10, 20, 30, 40, 50, 60, 70, 80, 90, 100], start=2):
        ws.cell(row=i, column=8, value=v)

    # I2:I11 - sorted descending keys (100..10)
    ws["I1"] = "SortedDesc"
    for i, v in enumerate([100, 90, 80, 70, 60, 50, 40, 30, 20, 10], start=2):
        ws.cell(row=i, column=9, value=v)

    # J2:J11 - text keys (with duplicates, case variants, wildcards, CJK)
    ws["J1"] = "TextKeys"
    text_keys = ["Apple", "Banana", "apple", "Cherry", "Date", "Elder", "Fig", "中文", "a*b", "Banana"]
    for i, v in enumerate(text_keys, start=2):
        ws.cell(row=i, column=10, value=v)

    # K2:K11 - paired Y values for linear regression / correlation against H2:H11
    ws["K1"] = "PairedY"
    paired_y = [22, 41, 63, 79, 102, 118, 141, 162, 179, 201]
    for i, v in enumerate(paired_y, start=2):
        ws.cell(row=i, column=11, value=v)

    # L2:L11 - paired X values (1..10)
    ws["L1"] = "PairedX"
    for i in range(1, 11):
        ws.cell(row=i + 1, column=12, value=i)

    # M2:M11 - probabilities summing to 1.0 (for PROB)
    ws["M1"] = "Probs"
    probs = [0.05, 0.10, 0.15, 0.10, 0.10, 0.15, 0.10, 0.10, 0.10, 0.05]
    for i, v in enumerate(probs, start=2):
        ws.cell(row=i, column=13, value=v)

    # ------------------------------------------------------------------
    # Section 3: 2D Lookup Table (O1:R11) - Dept, Region, Sales, Cost
    # ------------------------------------------------------------------
    headers = ["Dept", "Region", "Sales", "Cost"]
    for c_off, h in enumerate(headers):
        ws.cell(row=1, column=15 + c_off, value=h)
    table_rows = [
        ("Sales", "North", 1200, 700),
        ("Sales", "South", 1500, 900),
        ("HR", "North", 800, 500),
        ("IT", "East", 2400, 1400),
        ("IT", "North", 2100, 1100),
        ("Finance", "South", 1800, 950),
        ("Finance", "East", 1600, 850),
        ("HR", "South", 950, 600),
        ("Sales", "East", 1350, 800),
        ("IT", "South", 2600, 1500),
    ]
    for r_off, row_vals in enumerate(table_rows, start=2):
        for c_off, val in enumerate(row_vals):
            ws.cell(row=r_off, column=15 + c_off, value=val)

    # ------------------------------------------------------------------
    # Section 4: Database Criteria Ranges (O13:R15)
    # ------------------------------------------------------------------
    ws["O13"] = "Dept"
    ws["P13"] = "Sales"
    ws["O14"] = "IT"
    ws["P14"] = ">2000"

    # Unique-match DB criteria for DGET (O16:P17)
    ws["O16"] = "Dept"
    ws["P16"] = "Region"
    ws["O17"] = "IT"
    ws["P17"] = "East"

    # ------------------------------------------------------------------
    # Section 5: Matrices (D14:F16 invertible 3x3, H14:I15 invertible 2x2, K14:L15 singular 2x2)
    # ------------------------------------------------------------------
    mat3 = [
        [2, 1, 1],
        [1, 3, 2],
        [1, 0, 0],
    ]
    for r_i, row_vals in enumerate(mat3):
        for c_i, v in enumerate(row_vals):
            ws.cell(row=14 + r_i, column=4 + c_i, value=v)

    mat2 = [[4, 7], [2, 6]]
    for r_i, row_vals in enumerate(mat2):
        for c_i, v in enumerate(row_vals):
            ws.cell(row=14 + r_i, column=8 + c_i, value=v)

    mat2_b = [[1, 2], [3, 4]]
    for r_i, row_vals in enumerate(mat2_b):
        for c_i, v in enumerate(row_vals):
            ws.cell(row=14 + r_i, column=11 + c_i, value=v)

    mat2_sing = [[1, 2], [2, 4]]
    for r_i, row_vals in enumerate(mat2_sing):
        for c_i, v in enumerate(row_vals):
            ws.cell(row=18 + r_i, column=8 + c_i, value=v)

    # ------------------------------------------------------------------
    # Section 6: Cashflows & Dates (D22:E27) + Holidays (G22:G24) + Bins (I22:I25)
    # + Chi-square actual/expected (D29:E31) + ETS timeline/values (G29:H36)
    # ------------------------------------------------------------------
    ws["D21"] = "Cashflow"
    ws["E21"] = "CFDate"
    cf_rows = [
        (-10000, 45292),  # 2024-01-01
        (2750, 45352),    # 2024-03-01
        (4250, 45595),    # 2024-10-30
        (3250, 45703),    # 2025-02-15
        (2750, 45748),    # 2025-04-01
    ]
    for i, (cf, dt) in enumerate(cf_rows, start=22):
        ws.cell(row=i, column=4, value=cf)
        ws.cell(row=i, column=5, value=dt)

    # Holidays for NETWORKDAYS / WORKDAY
    ws["G21"] = "Holidays"
    for i, hd in enumerate([45292, 45323, 45413], start=22):  # 2024-01-01, 2024-02-01, 2024-05-01
        ws.cell(row=i, column=7, value=hd)

    # Frequency bins
    ws["I21"] = "Bins"
    for i, b in enumerate([0, 15, 30, 50], start=22):
        ws.cell(row=i, column=9, value=b)

    # Schedule of rates for FVSCHEDULE
    ws["K21"] = "RateSched"
    for i, rt in enumerate([0.05, 0.08, 0.03, 0.06], start=22):
        ws.cell(row=i, column=11, value=rt)

    # Chi-square actual (D29:E31) vs expected (D33:E35)
    chi_act = [[58, 35], [11, 25], [10, 23]]
    chi_exp = [[45.35, 47.65], [17.56, 18.44], [16.09, 16.91]]
    for r_i in range(3):
        for c_i in range(2):
            ws.cell(row=29 + r_i, column=4 + c_i, value=chi_act[r_i][c_i])
            ws.cell(row=33 + r_i, column=4 + c_i, value=chi_exp[r_i][c_i])

    # ETS timeline (G29:G36) & values (H29:H36) - 8 uniform integer steps (fast in Excel ETS even under poison target_date=0)
    ets_dates = [1, 2, 3, 4, 5, 6, 7, 8]
    ets_vals = [100, 120, 115, 140, 130, 155, 148, 175]
    for i, (d, v) in enumerate(zip(ets_dates, ets_vals), start=29):
        ws.cell(row=i, column=7, value=d)
        ws.cell(row=i, column=8, value=v)

    # Horizontal lookup table (O20:S22)
    h_table = [
        ["Q1", "Q2", "Q3", "Q4", "Total"],
        [100, 200, 300, 400, 1000],
        [60, 110, 170, 220, 560],
    ]
    for r_i, row_vals in enumerate(h_table):
        for c_i, v in enumerate(row_vals):
            ws.cell(row=20 + r_i, column=15 + c_i, value=v)

    # Blank-only range (O25:O28 left intentionally empty)

    # ------------------------------------------------------------------
    # Sheet 2: HiddenRows (for SUBTOTAL / AGGREGATE hidden-row semantics)
    # ------------------------------------------------------------------
    ws_hid = wb.create_sheet("HiddenRows")
    ws_hid["A1"] = "Item"
    ws_hid["B1"] = "Val"
    for idx in range(2, 12):
        ws_hid.cell(row=idx, column=1, value=f"R{idx}")
        ws_hid.cell(row=idx, column=2, value=(idx - 1) * 10)
    ws_hid.row_dimensions[4].hidden = True  # Val=30 hidden
    ws_hid.row_dimensions[7].hidden = True  # Val=60 hidden

    # ------------------------------------------------------------------
    # Sheet 3: Sheet2 (cross-sheet & 3D ref targets)
    # ------------------------------------------------------------------
    ws2 = wb.create_sheet("Sheet2")
    ws2["A1"] = "CrossVal"
    ws2["B1"] = 100
    ws2["B2"] = 200
    ws2["B3"] = 300
    ws2["B4"] = "cross_text"
    ws2["B5"] = True

    # ------------------------------------------------------------------
    # Sheet 4: Eval (empty scratch sheet for formula batch evaluation)
    # ------------------------------------------------------------------
    wb.create_sheet("Eval")

    fixture_map: Dict[str, Any] = {
        "workbook": str(output_xlsx),
        "sheets": ["Data", "HiddenRows", "Sheet2", "Eval"],
        "scalars": scalars,
        "ranges": {
            "num": "Data!$D$2:$D$11",
            "num_small": "Data!$D$2:$D$6",
            "pos_num": "Data!$E$2:$E$11",
            "pos_small": "Data!$E$2:$E$6",
            "mixed": "Data!$F$2:$F$11",
            "with_err": "Data!$G$2:$G$11",
            "sorted_asc": "Data!$H$2:$H$11",
            "sorted_desc": "Data!$I$2:$I$11",
            "text_keys": "Data!$J$2:$J$11",
            "paired_y": "Data!$K$2:$K$11",
            "paired_x": "Data!$L$2:$L$11",
            "probs": "Data!$M$2:$M$11",
            "table_full": "Data!$O$1:$R$11",
            "table_data": "Data!$O$2:$R$11",
            "table_dept": "Data!$O$2:$O$11",
            "table_region": "Data!$P$2:$P$11",
            "table_sales": "Data!$Q$2:$Q$11",
            "table_cost": "Data!$R$2:$R$11",
            "db_criteria": "Data!$O$13:$P$14",
            "db_criteria_unique": "Data!$O$16:$P$17",
            "mat3": "Data!$D$14:$F$16",
            "mat2_a": "Data!$H$14:$I$15",
            "mat2_b": "Data!$K$14:$L$15",
            "mat2_singular": "Data!$H$18:$I$19",
            "cashflows": "Data!$D$22:$D$26",
            "cf_dates": "Data!$E$22:$E$26",
            "holidays": "Data!$G$22:$G$24",
            "bins": "Data!$I$22:$I$25",
            "rate_sched": "Data!$K$22:$K$25",
            "chi_actual": "Data!$D$29:$E$31",
            "chi_expected": "Data!$D$33:$E$35",
            "ets_timeline": "Data!$G$29:$G$36",
            "ets_values": "Data!$H$29:$H$36",
            "h_table": "Data!$O$20:$S$22",
            "blank_range": "Data!$O$25:$O$28",
            "hidden_vals": "HiddenRows!$B$2:$B$11",
            "sheet2_nums": "Sheet2!$B$1:$B$3",
        },
    }
    return wb, fixture_map


def stage_fixture(files: FileOutputs, output_xlsx: Path, map_json: Path | None) -> Dict[str, Any]:
    wb, fixture_map = new_fixture(output_xlsx)
    wb.save(files.stages[output_xlsx])
    files.record(output_xlsx)
    check_workbook(files.stages[output_xlsx])
    if map_json is not None:
        write_json(files.stages[map_json], fixture_map)
        files.record(map_json)
        if read_json(files.stages[map_json]) != fixture_map:
            raise ValueError(f"生成的夹具映射与本轮工作簿不符：{map_json}")
    return fixture_map


def build_fixture(output_xlsx: Path, map_json: Path | None = None) -> Dict[str, Any]:
    outputs = [output_xlsx] if map_json is None else [output_xlsx, map_json]
    with staged_files([], outputs) as files:
        return stage_fixture(files, output_xlsx, map_json)


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--output", type=Path, required=True, help="Path to write fixture.xlsx")
    p.add_argument("--map", type=Path, default=None, help="Path to write fixture_map.json")
    args = p.parse_args()
    try:
        fmap = build_fixture(args.output, args.map)
    except (ValueError, OSError) as exc:
        p.error(str(exc))
    print(f"Built fixture workbook {args.output} with {len(fmap['scalars'])} scalars and {len(fmap['ranges'])} ranges.")


if __name__ == "__main__":
    main()
