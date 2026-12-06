#!/usr/bin/env python3
"""Generate dynamic stateful spreadsheet edit plans (`plan.json`) for step-by-step
3-Way differential testing across CELLAN (`formula_diff stateful-diff`), Excel COM,
and WPS COM (`stateful_oracle.ps1`).

Scenarios generated (4 comprehensive financial & engine plans):
  1. `fin_pnl_model`: Revenue/Cost/Profit model with upstream edits, row/col insert & delete,
     copy/paste (all, formulas, values) preserving relative vs `$` absolute refs, and cell clear.
  2. `sort_and_lookup_model`: Unique-key table sorting (ascending/descending numeric & text)
     with downstream VLOOKUP/INDEX-MATCH/RANK/SUM recomputation.
  3. `dynamic_array_spill_lifecycle`: FILTER/SORT/UNIQUE spill expansion, obstruction (#SPILL!),
     obstacle removal recovery, empty filter (#CALC!), and contraction cleanup.
  4. `hidden_rows_subtotal_lifecycle`: User hidden-row toggling verifying SUBTOTAL(9) vs
     SUBTOTAL(109) vs AGGREGATE(9,5,...) vs SUM under live value & visibility mutations.
"""
from __future__ import annotations

import argparse
from pathlib import Path
from typing import Any, Dict, List

from schema import write_json


def plan_fin_pnl_model() -> Dict[str, Any]:
    cells = [
        # Headers
        {"cell": "A1", "type": "string", "value": "Dept"},
        {"cell": "B1", "type": "string", "value": "Revenue"},
        {"cell": "C1", "type": "string", "value": "Cost"},
        {"cell": "D1", "type": "string", "value": "Profit"},
        {"cell": "E1", "type": "string", "value": "Margin"},
        {"cell": "F1", "type": "string", "value": "Taxed"},
        # Rows 2..6
        {"cell": "A2", "type": "string", "value": "North"},
        {"cell": "B2", "type": "number", "value": 1000},
        {"cell": "C2", "type": "number", "value": 600},
        {"cell": "D2", "formula": "=B2-C2"},
        {"cell": "E2", "formula": "=IFERROR(D2/B2,0)"},
        {"cell": "F2", "formula": "=ROUND(D2*(1-$B$10),2)"},

        {"cell": "A3", "type": "string", "value": "South"},
        {"cell": "B3", "type": "number", "value": 1500},
        {"cell": "C3", "type": "number", "value": 900},
        {"cell": "D3", "formula": "=B3-C3"},
        {"cell": "E3", "formula": "=IFERROR(D3/B3,0)"},
        {"cell": "F3", "formula": "=ROUND(D3*(1-$B$10),2)"},

        {"cell": "A4", "type": "string", "value": "East"},
        {"cell": "B4", "type": "number", "value": 2200},
        {"cell": "C4", "type": "number", "value": 1300},
        {"cell": "D4", "formula": "=B4-C4"},
        {"cell": "E4", "formula": "=IFERROR(D4/B4,0)"},
        {"cell": "F4", "formula": "=ROUND(D4*(1-$B$10),2)"},

        {"cell": "A5", "type": "string", "value": "West"},
        {"cell": "B5", "type": "number", "value": 800},
        {"cell": "C5", "type": "number", "value": 550},
        {"cell": "D5", "formula": "=B5-C5"},
        {"cell": "E5", "formula": "=IFERROR(D5/B5,0)"},
        {"cell": "F5", "formula": "=ROUND(D5*(1-$B$10),2)"},

        # Totals row 7
        {"cell": "A7", "type": "string", "value": "Total"},
        {"cell": "B7", "formula": "=SUM(B2:B5)"},
        {"cell": "C7", "formula": "=SUM(C2:C5)"},
        {"cell": "D7", "formula": "=SUM(D2:D5)"},
        {"cell": "E7", "formula": "=IFERROR(D7/B7,0)"},
        {"cell": "F7", "formula": "=SUM(F2:F5)"},

        # Summary metrics & tax rate parameter
        {"cell": "A9", "type": "string", "value": "EastProfit"},
        {"cell": "B9", "formula": '=VLOOKUP("East",A2:F5,4,FALSE)'},
        {"cell": "A10", "type": "string", "value": "TaxRate"},
        {"cell": "B10", "type": "number", "value": 0.25},
        {"cell": "A11", "type": "string", "value": "HighRevSum"},
        {"cell": "B11", "formula": '=SUMIF(B2:B5,">1000",D2:D5)'},
    ]

    return {
        "plan_id": "fin_pnl_model",
        "description": "Financial P&L model: value edits, formula edits, row/col insert & delete, copy/paste (formulas/values/all), clear",
        "sheets": [{"name": "Model", "cells": cells}],
        "watch": [],
        "watch_ranges": [{"sheet": "Model", "range": "A1:H14"}],
        "steps": [
            {
                "step": 1,
                "name": "update_upstream_revenue_and_tax",
                "ops": [
                    {"op": "set_value", "sheet": "Model", "cell": "B2", "value": {"type": "number", "value": 1800}},
                    {"op": "set_value", "sheet": "Model", "cell": "B10", "value": {"type": "number", "value": 0.20}},
                ],
            },
            {
                "step": 2,
                "name": "insert_two_rows_mid_table",
                "ops": [
                    {"op": "insert_rows", "sheet": "Model", "at": 4, "count": 2},
                ],
            },
            {
                "step": 3,
                "name": "populate_inserted_rows_and_copy_formulas",
                "ops": [
                    {"op": "set_value", "sheet": "Model", "cell": "A4", "value": {"type": "string", "value": "Central"}},
                    {"op": "set_value", "sheet": "Model", "cell": "B4", "value": {"type": "number", "value": 1400}},
                    {"op": "set_value", "sheet": "Model", "cell": "C4", "value": {"type": "number", "value": 850}},
                    {"op": "copy_paste", "src_sheet": "Model", "src_range": "D3:F3", "dst_sheet": "Model", "dst_cell": "D4", "mode": "formulas"},
                    {"op": "set_value", "sheet": "Model", "cell": "A5", "value": {"type": "string", "value": "Online"}},
                    {"op": "set_value", "sheet": "Model", "cell": "B5", "value": {"type": "number", "value": 3000}},
                    {"op": "set_value", "sheet": "Model", "cell": "C5", "value": {"type": "number", "value": 1200}},
                    {"op": "copy_paste", "src_sheet": "Model", "src_range": "D3:F3", "dst_sheet": "Model", "dst_cell": "D5", "mode": "all"},
                ],
            },
            {
                "step": 4,
                "name": "paste_values_snapshot_column",
                "ops": [
                    {"op": "copy_paste", "src_sheet": "Model", "src_range": "D2:D7", "dst_sheet": "Model", "dst_cell": "G2", "mode": "values"},
                    {"op": "set_value", "sheet": "Model", "cell": "B5", "value": {"type": "number", "value": 3500}},
                ],
            },
            {
                "step": 5,
                "name": "delete_row_and_verify_shrink",
                "ops": [
                    {"op": "delete_rows", "sheet": "Model", "at": 3, "count": 1},
                ],
            },
            {
                "step": 6,
                "name": "insert_and_delete_column",
                "ops": [
                    {"op": "insert_cols", "sheet": "Model", "at": 3, "count": 1},
                    {"op": "set_value", "sheet": "Model", "cell": "C1", "value": {"type": "string", "value": "Notes"}},
                    {"op": "set_formula", "sheet": "Model", "cell": "C2", "formula": '=A2&":"&TEXT(B2,"0")'},
                ],
            },
            {
                "step": 7,
                "name": "delete_inserted_column",
                "ops": [
                    {"op": "delete_cols", "sheet": "Model", "at": 3, "count": 1},
                ],
            },
            {
                "step": 8,
                "name": "clear_revenue_triggers_iferror_margin",
                "ops": [
                    {"op": "clear_range", "sheet": "Model", "range": "B2:B2"},
                ],
            },
        ],
    }


def plan_sort_and_lookup_model() -> Dict[str, Any]:
    # Strictly unique keys in every sortable column to prevent tie-breaking ambiguity!
    cells = [
        {"cell": "A1", "type": "string", "value": "Code"},
        {"cell": "B1", "type": "string", "value": "Name"},
        {"cell": "C1", "type": "string", "value": "Score"},
        {"cell": "D1", "type": "string", "value": "Bonus"},

        {"cell": "A2", "type": "string", "value": "E03"},
        {"cell": "B2", "type": "string", "value": "Gamma"},
        {"cell": "C2", "type": "number", "value": 88},
        {"cell": "D2", "formula": "=C2*10"},

        {"cell": "A3", "type": "string", "value": "E01"},
        {"cell": "B3", "type": "string", "value": "Alpha"},
        {"cell": "C3", "type": "number", "value": 95},
        {"cell": "D3", "formula": "=C3*10"},

        {"cell": "A4", "type": "string", "value": "E05"},
        {"cell": "B4", "type": "string", "value": "Epsilon"},
        {"cell": "C4", "type": "number", "value": 72},
        {"cell": "D4", "formula": "=C4*10"},

        {"cell": "A5", "type": "string", "value": "E02"},
        {"cell": "B5", "type": "string", "value": "Beta"},
        {"cell": "C5", "type": "number", "value": 81},
        {"cell": "D5", "formula": "=C5*10"},

        {"cell": "A6", "type": "string", "value": "E04"},
        {"cell": "B6", "type": "string", "value": "Delta"},
        {"cell": "C6", "type": "number", "value": 91},
        {"cell": "D6", "formula": "=C6*10"},

        # Downstream queries referencing the sorted range
        {"cell": "F1", "type": "string", "value": "TopRowCode"},
        {"cell": "G1", "formula": "=A2"},
        {"cell": "F2", "type": "string", "value": "LookupE04"},
        {"cell": "G2", "formula": '=VLOOKUP("E04",A2:D6,4,FALSE)'},
        {"cell": "F3", "type": "string", "value": "MatchDelta"},
        {"cell": "G3", "formula": '=MATCH("Delta",B2:B6,0)'},
        {"cell": "F4", "type": "string", "value": "TotalBonus"},
        {"cell": "G4", "formula": "=SUM(D2:D6)"},
        {"cell": "F5", "type": "string", "value": "RankOf91"},
        {"cell": "G5", "formula": "=RANK.EQ(91,C2:C6,0)"},
    ]

    return {
        "plan_id": "sort_and_lookup_model",
        "description": "Unique-key table sorting (asc/desc numeric & text) with downstream VLOOKUP/MATCH/SUM/RANK",
        "sheets": [{"name": "Data", "cells": cells}],
        "watch": [],
        "watch_ranges": [{"sheet": "Data", "range": "A1:G7"}],
        "steps": [
            {
                "step": 1,
                "name": "sort_by_score_desc",
                "ops": [
                    {"op": "sort_range", "sheet": "Data", "range": "A1:D6", "key_col": "C", "ascending": False, "has_header": True},
                ],
            },
            {
                "step": 2,
                "name": "sort_by_code_asc",
                "ops": [
                    {"op": "sort_range", "sheet": "Data", "range": "A1:D6", "key_col": "A", "ascending": True, "has_header": True},
                ],
            },
            {
                "step": 3,
                "name": "edit_score_and_resort_asc",
                "ops": [
                    {"op": "set_value", "sheet": "Data", "cell": "C5", "value": {"type": "number", "value": 99}},
                    {"op": "sort_range", "sheet": "Data", "range": "A2:D6", "key_col": "C", "ascending": True, "has_header": False},
                ],
            },
        ],
    }


def plan_dynamic_array_spill_lifecycle() -> Dict[str, Any]:
    cells = [
        {"cell": "A1", "type": "string", "value": "Cat"},
        {"cell": "B1", "type": "string", "value": "Amt"},
        {"cell": "A2", "type": "string", "value": "B"},
        {"cell": "B2", "type": "number", "value": 150},
        {"cell": "A3", "type": "string", "value": "A"},
        {"cell": "B3", "type": "number", "value": 80},
        {"cell": "A4", "type": "string", "value": "C"},
        {"cell": "B4", "type": "number", "value": 200},
        {"cell": "A5", "type": "string", "value": "A"},
        {"cell": "B5", "type": "number", "value": 50},
        {"cell": "A6", "type": "string", "value": "B"},
        {"cell": "B6", "type": "number", "value": 300},

        # Dynamic array formulas
        {"cell": "D1", "type": "string", "value": "Filtered"},
        {"cell": "D2", "formula": "=FILTER(A2:B6,B2:B6>100)"},
        {"cell": "G1", "type": "string", "value": "SortedUnique"},
        {"cell": "G2", "formula": "=SORT(UNIQUE(A2:A6))"},

        # Downstream consumers
        {"cell": "I1", "type": "string", "value": "FilteredAmtSum"},
        {"cell": "I2", "formula": "=SUM(E2:E7)"},
        {"cell": "I3", "type": "string", "value": "UniqueCount"},
        {"cell": "I4", "formula": "=COUNTA(G2:G7)"},
    ]

    return {
        "plan_id": "dynamic_array_spill_lifecycle",
        "description": "Dynamic array spill expansion, #SPILL! obstruction, recovery, #CALC! empty result, and contraction",
        "sheets": [{"name": "Spill", "cells": cells}],
        "watch": [
            {"sheet": "Spill", "cell": "D2", "is_array": True, "max_rows": 8, "max_cols": 3},
            {"sheet": "Spill", "cell": "G2", "is_array": True, "max_rows": 8, "max_cols": 2},
        ],
        "watch_ranges": [{"sheet": "Spill", "range": "D1:I8"}],
        "steps": [
            {
                "step": 1,
                "name": "expand_spill_by_upstream_edit",
                "ops": [
                    {"op": "set_value", "sheet": "Spill", "cell": "B3", "value": {"type": "number", "value": 180}},
                ],
            },
            {
                "step": 2,
                "name": "obstruct_spill_triggers_spill_error",
                "ops": [
                    {"op": "set_value", "sheet": "Spill", "cell": "D4", "value": {"type": "string", "value": "BLOCK"}},
                ],
            },
            {
                "step": 3,
                "name": "clear_obstacle_recovers_spill",
                "ops": [
                    {"op": "clear_range", "sheet": "Spill", "range": "D4:D4"},
                ],
            },
            {
                "step": 4,
                "name": "empty_filter_triggers_calc_error",
                "ops": [
                    {"op": "set_value", "sheet": "Spill", "cell": "B2", "value": {"type": "number", "value": 10}},
                    {"op": "set_value", "sheet": "Spill", "cell": "B3", "value": {"type": "number", "value": 20}},
                    {"op": "set_value", "sheet": "Spill", "cell": "B4", "value": {"type": "number", "value": 30}},
                    {"op": "set_value", "sheet": "Spill", "cell": "B6", "value": {"type": "number", "value": 40}},
                ],
            },
            {
                "step": 5,
                "name": "contract_spill_to_two_rows",
                "ops": [
                    {"op": "set_value", "sheet": "Spill", "cell": "B2", "value": {"type": "number", "value": 250}},
                    {"op": "set_value", "sheet": "Spill", "cell": "B6", "value": {"type": "number", "value": 400}},
                ],
            },
        ],
    }


def plan_hidden_rows_subtotal_lifecycle() -> Dict[str, Any]:
    cells = [
        {"cell": "A1", "type": "string", "value": "Item"},
        {"cell": "B1", "type": "string", "value": "Value"},
        {"cell": "A2", "type": "string", "value": "R1"},
        {"cell": "B2", "type": "number", "value": 100},
        {"cell": "A3", "type": "string", "value": "R2"},
        {"cell": "B3", "type": "number", "value": 200},
        {"cell": "A4", "type": "string", "value": "R3"},
        {"cell": "B4", "type": "number", "value": 300},
        {"cell": "A5", "type": "string", "value": "R4"},
        {"cell": "B5", "type": "number", "value": 400},
        {"cell": "A6", "type": "string", "value": "R5"},
        {"cell": "B6", "type": "number", "value": 500},

        {"cell": "D2", "formula": "=SUM(B2:B6)"},
        {"cell": "D3", "formula": "=SUBTOTAL(9,B2:B6)"},
        {"cell": "D4", "formula": "=SUBTOTAL(109,B2:B6)"},
        {"cell": "D5", "formula": "=SUBTOTAL(103,B2:B6)"},
        {"cell": "D6", "formula": "=AGGREGATE(9,5,B2:B6)"},
        {"cell": "D7", "formula": "=AGGREGATE(9,4,B2:B6)"},
    ]

    return {
        "plan_id": "hidden_rows_subtotal_lifecycle",
        "description": "User hidden-row visibility toggling with SUBTOTAL(9/109/103) and AGGREGATE(9,5/4)",
        "sheets": [{"name": "Vis", "cells": cells}],
        "watch": [],
        "watch_ranges": [{"sheet": "Vis", "range": "B2:D7"}],
        "steps": [
            {
                "step": 1,
                "name": "hide_rows_3_and_5",
                "ops": [
                    {"op": "set_row_hidden", "sheet": "Vis", "rows": [3, 5], "hidden": True, "kind": "user"},
                ],
            },
            {
                "step": 2,
                "name": "edit_hidden_row_value",
                "ops": [
                    {"op": "set_value", "sheet": "Vis", "cell": "B3", "value": {"type": "number", "value": 250}},
                ],
            },
            {
                "step": 3,
                "name": "unhide_row_3_only",
                "ops": [
                    {"op": "set_row_hidden", "sheet": "Vis", "rows": [3], "hidden": False, "kind": "user"},
                ],
            },
            {
                "step": 4,
                "name": "unhide_all_rows",
                "ops": [
                    {"op": "set_row_hidden", "sheet": "Vis", "rows": [5], "hidden": False, "kind": "user"},
                ],
            },
        ],
    }


def generate_plans() -> List[Dict[str, Any]]:
    return [
        plan_fin_pnl_model(),
        plan_sort_and_lookup_model(),
        plan_dynamic_array_spill_lifecycle(),
        plan_hidden_rows_subtotal_lifecycle(),
    ]


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--out", type=Path, required=True, help="Output path for plan.json")
    args = p.parse_args()
    plans = generate_plans()
    write_json(args.out, plans)
    total_steps = sum(len(pl["steps"]) + 1 for pl in plans)
    print(f"[gen_stateful] Wrote {len(plans)} stateful plans ({total_steps} total snapshots incl. step 0) to {args.out}")


if __name__ == "__main__":
    main()
