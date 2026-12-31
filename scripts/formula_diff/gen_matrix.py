#!/usr/bin/env python3
"""Full-function boundary & poison-value matrix generator (10,000+ cases).

Automatically parses all 500 functions from `crates/core/src/formula/fncat.rs`,
builds the shared fixture workbook (`fixture.xlsx`), and generates a comprehensive
deduplicated `cases.jsonl` across 3 layers:
  Layer 1: Systematic operator, coercion, broadcasting & implicit-intersection matrix
  Layer 2: Deep domain-specific boundary suites (Math, Rounding, Lookup, Conditional,
           Text/Regex/DBCS, Date/1900-Leap, Financial/Bonds, Dynamic Arrays/LAMBDA,
           Statistics/Distributions, Engineering, Database, Logic/Info)
  Layer 3: Universal signature-driven poison-injection sweep covering ALL 500 functions
"""
from __future__ import annotations

import argparse
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

from fixture_builder import build_fixture
from schema import (
    DYNAMIC_ARRAY_FUNCTIONS,
    DYNAMIC_REF_FUNCTIONS,
    EXTERNAL_OR_UI_FUNCTIONS,
    LOCALE_SENSITIVE_FUNCTIONS,
    VOLATILE_FUNCTIONS,
    ensure_leading_eq,
    extract_functions,
    is_position_sensitive_formula,
    parse_fncat_catalog,
    resolve_sweep_param_plan,
    tol_class_for_functions,
    validate_sweep_call,
    write_json,
    write_jsonl,
)


class MatrixBuilder:
    def __init__(self, fmap: Dict[str, Any], catalog: List[Dict[str, Any]]) -> None:
        self.fmap = fmap
        self.S = fmap["scalars"]
        self.R = fmap["ranges"]
        self.catalog = catalog
        self.cat_by_name = {c["name"]: c for c in catalog}
        self.cases: List[Dict[str, Any]] = []
        self.seen_keys: Set[Tuple[str, str, str, bool]] = set()
        self.counters: Dict[str, int] = {}

    def add(
        self,
        primary_fn: str,
        formula: str,
        *,
        tags: Optional[Sequence[str]] = None,
        is_array: Optional[bool] = None,
        max_rows: Optional[int] = None,
        max_cols: Optional[int] = None,
        sheet: str = "Eval",
        cell: str = "A1",
        isolated: bool = False,
        setup: Optional[List[Dict[str, Any]]] = None,
        hidden_rows: Optional[List[Dict[str, Any]]] = None,
        date_system: Optional[str] = None,
        cse_range: Optional[str] = None,
        tol_class: Optional[str] = None,
    ) -> None:
        f = ensure_leading_eq(formula)
        fn_up = primary_fn.upper()
        funcs = extract_functions(f)
        if fn_up not in funcs and fn_up in self.cat_by_name:
            funcs = [fn_up] + funcs

        has_extra = bool(setup or hidden_rows or date_system or cse_range)
        pos_sensitive = is_position_sensitive_formula(f)
        norm_cell = cell.strip().upper().replace("$", "")
        has_pinned_coord = (sheet.strip().lower() != "eval") or (norm_cell != "A1")
        iso = bool(isolated or has_extra or pos_sensitive or has_pinned_coord)
        dedup_key = (f, sheet if iso else "", norm_cell if iso else "", iso)
        if not has_extra and dedup_key in self.seen_keys:
            return
        self.seen_keys.add(dedup_key)

        if is_array is None:
            is_array = any(x in DYNAMIC_ARRAY_FUNCTIONS for x in funcs)
        mr = max_rows if max_rows is not None else (16 if is_array else 1)
        mc = max_cols if max_cols is not None else (10 if is_array else 1)
        volatile = any(x in VOLATILE_FUNCTIONS for x in funcs)
        t_class = tol_class or tol_class_for_functions(funcs if funcs else [fn_up])

        tag_list = list(tags) if tags else []
        if any(x in LOCALE_SENSITIVE_FUNCTIONS for x in funcs) and "locale_sensitive" not in tag_list:
            tag_list.append("locale_sensitive")
        if volatile and "volatile" not in tag_list:
            tag_list.append("volatile")
        if any(x in EXTERNAL_OR_UI_FUNCTIONS for x in funcs) and "external_or_ui" not in tag_list:
            tag_list.append("external_or_ui")
        if is_array and "dynamic_array" not in tag_list:
            tag_list.append("dynamic_array")
        if pos_sensitive and "position_sensitive" not in tag_list:
            tag_list.append("position_sensitive")
        if any(x in DYNAMIC_REF_FUNCTIONS for x in funcs) and "dynamic_ref" not in tag_list:
            tag_list.append("dynamic_ref")

        seq = self.counters.get(fn_up, 0) + 1
        self.counters[fn_up] = seq
        safe_fn = fn_up.replace(".", "_")
        cid = f"MAT-{safe_fn}-{seq:04d}"

        rec: Dict[str, Any] = {
            "id": cid,
            "category": "matrix",
            "function": fn_up,
            "functions": funcs if funcs else [fn_up],
            "formula": f,
            "is_array": bool(is_array),
            "max_rows": int(mr),
            "max_cols": int(mc),
            "sheet": sheet,
            "cell": cell,
            "isolated": bool(iso),
            "position_sensitive": bool(pos_sensitive),
            "volatile": bool(volatile),
            "tol_class": t_class,
            "tags": tag_list,
            "setup": setup,
        }
        if hidden_rows:
            rec["hidden_rows"] = hidden_rows
        if date_system:
            rec["date_system"] = date_system
        if cse_range:
            rec["cse_range"] = cse_range
        self.cases.append(rec)

    # ------------------------------------------------------------------
    # Layer 1: Systematic Operators, Coercion, Array Broadcast & `@`
    # ------------------------------------------------------------------
    def gen_operators_and_coercion(self) -> None:
        S = self.S
        poison_10 = [
            S["blank"],
            S["empty_str"],
            S["zero"],
            S["neg_zero"],
            S["one"],
            S["neg_one"],
            S["num_str_5"],
            S["text_abc"],
            S["bool_true"],
            S["bool_false"],
        ]
        # All binary operators across poison pairs (12 * 100 = 1,200 cases)
        ops = [
            ("OP_ADD", "+"),
            ("OP_SUB", "-"),
            ("OP_MUL", "*"),
            ("OP_DIV", "/"),
            ("OP_POW", "^"),
            ("OP_CONCAT", "&"),
            ("OP_EQ", "="),
            ("OP_NE", "<>"),
            ("OP_LT", "<"),
            ("OP_LE", "<="),
            ("OP_GT", ">"),
            ("OP_GE", ">="),
        ]
        for op_name, sym in ops:
            for a in poison_10:
                for b in poison_10:
                    self.add(op_name, f"={a}{sym}{b}", tags=["operator", "coercion"])

        # Case-insensitive string comparisons & Unicode & errors
        extra_cmp_pairs = [
            (S["text_abc"], S["text_ABC"]),
            (S["text_cjk"], S["text_fin"]),
            (S["num_str_5"], S["pos_int"]),
            (S["num_str_zero"], S["zero"]),
            (S["empty_str"], S["blank"]),
            (S["err_div0"], S["err_na"]),
            (S["err_na"], S["one"]),
            (S["one"], S["err_value"]),
            (S["huge_num"], S["huge_num"]),
            (S["tiny_num"], S["neg_zero"]),
        ]
        for op_name, sym in [("OP_ADD", "+"), ("OP_DIV", "/"), ("OP_CONCAT", "&"), ("OP_EQ", "="), ("OP_LT", "<")]:
            for a, b in extra_cmp_pairs:
                self.add(op_name, f"={a}{sym}{b}", tags=["operator", "edge"])

        # Unary operators & precedence
        for k in ["blank", "empty_str", "zero", "neg_zero", "one", "neg_one", "num_str_5", "num_str_neg", "text_abc", "bool_true", "bool_false", "err_div0"]:
            ref = S[k]
            self.add("OP_UNARY", f"=-{ref}", tags=["operator", "unary"])
            self.add("OP_UNARY", f"=+{ref}", tags=["operator", "unary"])
            self.add("OP_UNARY", f"=--{ref}", tags=["operator", "unary"])
            self.add("OP_UNARY", f"={ref}%", tags=["operator", "percent"])
        for expr in [
            "=-2^2", "=(-2)^2", "=2^3^2", "=2^(3^2)", "=10-3-2", "=10/2/5",
            "=-0", "=1/-0", "=0^0", "=(-1)^0.5", "=(-8)^(1/3)", "=0^(-1)",
            f"={S['blank']}", f"={S['empty_str']}", f"={S['neg_zero']}",
        ]:
            self.add("OP_PREC", expr, tags=["operator", "precedence"])

        # Array literals, broadcasting & implicit intersection
        arr_exprs = [
            "={1,2,3}+{10,20,30}",
            "={1,2,3}+{10;20}",
            "={1;2;3}*{10,20}",
            "={1,2,3}*{1,2}",
            "={1;2}+{1;2;3}",
            "={1,2;3,4}+10",
            '={"a","b"}&{1;2}',
            "={1,2,3}>2",
            "={1,0,TRUE,FALSE,\"5\"}+0",
            f"={self.R['num_small']}+1",
            f"={self.R['num_small']}*{self.R['pos_small']}",
            f"={self.R['num_small']}>20",
            f"=IF({self.R['num_small']}>20,{self.R['num_small']},0)",
            f"=SUM({self.R['num_small']}*2)",
            f"=SUM(({self.R['table_dept']}=\"IT\")*{self.R['table_sales']})",
            f"=@{self.R['num_small']}",
            "=@SEQUENCE(3,1)",
            "=@{10,20,30}",
            "=@{10;20;30}",
        ]
        for expr in arr_exprs:
            is_arr = not (expr.startswith("=SUM(") or expr.startswith("=@"))
            self.add("ARRAY_OPS", expr, is_array=is_arr, tags=["array_broadcast"])
        # Explicit row-2 pinned implicit-intersection case (intersects Data!$D$2:$D$6 at row 2 -> 10)
        self.add(
            "ARRAY_OPS",
            f"=@{self.R['num_small']}",
            is_array=False,
            sheet="Eval",
            cell="A2",
            isolated=True,
            tags=["array_broadcast", "position_sensitive"],
        )

    # ------------------------------------------------------------------
    # Layer 2: Deep Domain-Specific Boundary Suites
    # ------------------------------------------------------------------
    def gen_rounding_and_math_suite(self) -> None:
        S, R = self.S, self.R
        nums = ["-10.5", "-2.5", "-1.5", "-0.5", "-0.05", "0", "0.05", "0.5", "1.5", "2.5", "10.5", "1234.5678", S["blank"], S["empty_str"], S["num_str_5"], S["bool_true"]]
        digits = ["-2", "-1", "0", "1", "2", "1.9", "-1.9"]
        for fn in ["ROUND", "ROUNDUP", "ROUNDDOWN", "TRUNC"]:
            for n in nums[:12]:
                for d in digits:
                    self.add(fn, f"={fn}({n},{d})", tags=["rounding", "boundary"])
            for n in nums[12:]:
                self.add(fn, f"={fn}({n},1)", tags=["rounding", "poison"])
            self.add(fn, f"={fn}(12.34,{S['err_div0']})", tags=["rounding", "poison"])

        sigs = ["-2", "-0.5", "-0.1", "0", "0.1", "0.5", "2", "5"]
        for fn in ["CEILING", "FLOOR", "MROUND"]:
            for n in ["-10.5", "-2.5", "-0.3", "0", "0.3", "2.5", "10.5"]:
                for sg in sigs:
                    self.add(fn, f"={fn}({n},{sg})", tags=["rounding", "sign_edge"])

        for fn in ["CEILING.MATH", "FLOOR.MATH"]:
            for n in ["-10.5", "-2.5", "-0.3", "0", "0.3", "2.5", "10.5"]:
                self.add(fn, f"={fn}({n})", tags=["rounding", "optional"])
                for sg in ["-2", "-0.5", "0", "0.5", "2"]:
                    self.add(fn, f"={fn}({n},{sg})", tags=["rounding"])
                    for mode in ["0", "1", "-1"]:
                        self.add(fn, f"={fn}({n},{sg},{mode})", tags=["rounding", "mode"])

        for fn in ["CEILING.PRECISE", "FLOOR.PRECISE", "ISO.CEILING"]:
            for n in ["-10.5", "-2.5", "0", "2.5", "10.5"]:
                self.add(fn, f"={fn}({n})", tags=["rounding"])
                for sg in ["-2", "-0.5", "0", "0.5", "2"]:
                    self.add(fn, f"={fn}({n},{sg})", tags=["rounding"])

        for fn in ["INT", "EVEN", "ODD", "ABS", "SIGN"]:
            for n in nums + [S["neg_zero"], S["text_abc"], S["err_na"], "-0.0001", "0.0001", "-2", "2", "-3", "3"]:
                self.add(fn, f"={fn}({n})", tags=["math", "boundary"])

        for a in ["-10", "-7", "-1", "0", "1", "7", "10", "5.5", "-5.5"]:
            for b in ["-3", "-1", "0", "1", "3", "2.5", "-2.5"]:
                self.add("MOD", f"=MOD({a},{b})", tags=["math", "sign_edge"])
                self.add("QUOTIENT", f"=QUOTIENT({a},{b})", tags=["math", "sign_edge"])

        # Trig / Log / Exp / Combinatorics
        for fn in ["SIN", "COS", "TAN", "SINH", "COSH", "TANH", "COT", "COTH", "CSC", "CSCH", "SEC", "SECH", "ATAN", "ASINH"]:
            for v in ["-3.14159265358979", "-1", "-0.5", "0", "0.5", "1", "1.5707963267949", "3.14159265358979"]:
                self.add(fn, f"={fn}({v})", tags=["trig"])
        for fn in ["ASIN", "ACOS", "ATANH", "ACOSH", "ACOT", "ACOTH"]:
            for v in ["-2", "-1.0001", "-1", "-0.5", "0", "0.5", "1", "1.0001", "2"]:
                self.add(fn, f"={fn}({v})", tags=["trig", "domain_edge"])
        for x in ["-1", "0", "1"]:
            for y in ["-1", "0", "1"]:
                self.add("ATAN2", f"=ATAN2({x},{y})", tags=["trig", "domain_edge"])
        for v in ["-1", "0", "0.5", "1", "10", "100", "1e-10"]:
            self.add("LN", f"=LN({v})", tags=["log"])
            self.add("LOG10", f"=LOG10({v})", tags=["log"])
            self.add("SQRT", f"=SQRT({v})", tags=["math"])
            self.add("SQRTPI", f"=SQRTPI({v})", tags=["math"])
            for base in ["-2", "0", "1", "2", "10"]:
                self.add("LOG", f"=LOG({v},{base})", tags=["log", "domain_edge"])
        for n in ["-1", "0", "1", "5", "10", "170", "171", "5.9"]:
            self.add("FACT", f"=FACT({n})", tags=["math", "overflow"])
            self.add("FACTDOUBLE", f"=FACTDOUBLE({n})", tags=["math"])
        for fn in ["COMBIN", "COMBINA", "PERMUT", "PERMUTATIONA"]:
            for n in ["-1", "0", "1", "5", "10"]:
                for k in ["-1", "0", "1", "5", "6"]:
                    self.add(fn, f"={fn}({n},{k})", tags=["combinatorics"])
        for fn in ["GCD", "LCM"]:
            for args in ["0,0", "0,5", "12,18", "12,18,24", "-4,6", "4.9,6.9", R["pos_small"], R["num_small"]]:
                self.add(fn, f"={fn}({args})", tags=["math"])
        for fn in ["ROMAN", "ARABIC", "BASE", "DECIMAL"]:
            if fn == "ROMAN":
                for n in ["-1", "0", "1", "4", "42", "999", "1999", "3999", "4000"]:
                    self.add("ROMAN", f"=ROMAN({n})", tags=["math"])
                for fm in ["0", "1", "2", "3", "4", "TRUE", "FALSE", "5"]:
                    self.add("ROMAN", f"=ROMAN(499,{fm})", tags=["math"])
            elif fn == "ARABIC":
                for s in ['""', '"I"', '"IV"', '"XLII"', '"-XLII"', '"MCMXCIX"', '" xlii "', '"INVALID"']:
                    self.add("ARABIC", f"=ARABIC({s})", tags=["math"])
            elif fn == "BASE":
                for n in ["0", "15", "255", "-1"]:
                    for rad in ["1", "2", "8", "16", "36", "37"]:
                        self.add("BASE", f"=BASE({n},{rad})", tags=["math"])
                self.add("BASE", "=BASE(15,2,8)", tags=["math"])
                self.add("BASE", "=BASE(15,2,2)", tags=["math"])
            elif fn == "DECIMAL":
                for t, rad in [('"FF"', "16"), ('"1010"', "2"), ('"z"', "36"), ('""', "10"), ('"GG"', "16"), ('"10"', "1")]:
                    self.add("DECIMAL", f"=DECIMAL({t},{rad})", tags=["math"])

    def gen_lookup_and_ref_suite(self) -> None:
        S, R = self.S, self.R
        # VLOOKUP comprehensive
        vkeys = ['"Sales"', '"sales"', '"IT"', '"Missing"', '"S*"', '"?T"', '"a~*b"', '""', S["blank"], "10", '"10"', S["err_na"]]
        for k in vkeys:
            for col_i in ["-1", "0", "1", "3", "4", "5"]:
                self.add("VLOOKUP", f"=VLOOKUP({k},{R['table_data']},{col_i},FALSE)", tags=["lookup", "exact"])
        for k in ["5", "10", "25", "100", "150", '"abc"', S["blank"]]:
            self.add("VLOOKUP", f"=VLOOKUP({k},Data!$H$2:$I$11,2,TRUE)", tags=["lookup", "approx"])
            self.add("VLOOKUP", f"=VLOOKUP({k},Data!$H$2:$I$11,2,FALSE)", tags=["lookup", "exact"])

        # HLOOKUP comprehensive
        for k in ['"Q1"', '"q3"', '"Total"', '"Q*"', '"Miss"', S["blank"], "100"]:
            for row_i in ["-1", "0", "1", "2", "3", "4"]:
                self.add("HLOOKUP", f"=HLOOKUP({k},{R['h_table']},{row_i},FALSE)", tags=["lookup"])
        for k in ['"Q0"', '"Q2"', '"Q9"']:
            self.add("HLOOKUP", f"=HLOOKUP({k},{R['h_table']},2,TRUE)", tags=["lookup", "approx"])

        # MATCH & XMATCH
        for k in ["5", "10", "25", "100", "150", '"10"', S["blank"]]:
            for mt in ["-1", "0", "1"]:
                self.add("MATCH", f"=MATCH({k},{R['sorted_asc']},{mt})", tags=["lookup"])
                self.add("MATCH", f"=MATCH({k},{R['sorted_desc']},{mt})", tags=["lookup"])
        for k in ['"Apple"', '"apple"', '"Banana"', '"B*"', '"?ig"', '"a~*b"', '"Missing"', '""', S["blank"]]:
            self.add("MATCH", f"=MATCH({k},{R['text_keys']},0)", tags=["lookup", "wildcard"])
            for mm in ["-1", "0", "1", "2"]:
                for sm in ["1", "-1"]:
                    self.add("XMATCH", f"=XMATCH({k},{R['text_keys']},{mm},{sm})", tags=["lookup", "xmatch"])
        for k in ["5", "20", "25", "100", "150"]:
            for mm in ["-1", "0", "1"]:
                for sm in ["1", "-1", "2"]:
                    self.add("XMATCH", f"=XMATCH({k},{R['sorted_asc']},{mm},{sm})", tags=["lookup", "xmatch"])
                self.add("XMATCH", f"=XMATCH({k},{R['sorted_desc']},{mm},-2)", tags=["lookup", "xmatch"])

        # XLOOKUP
        for k in ['"IT"', '"Sales"', '"Missing"', '"S*"', '"H?"', '""', S["blank"], "1200"]:
            self.add("XLOOKUP", f'=XLOOKUP({k},{R["table_dept"]},{R["table_sales"]})', tags=["lookup", "xlookup"])
            self.add("XLOOKUP", f'=XLOOKUP({k},{R["table_dept"]},{R["table_sales"]},"NOT_FOUND")', tags=["lookup", "xlookup"])
            for mm in ["0", "2"]:
                for sm in ["1", "-1"]:
                    self.add("XLOOKUP", f'=XLOOKUP({k},{R["table_dept"]},{R["table_sales"]},"NF",{mm},{sm})', tags=["lookup", "xlookup"])
        for k in ["5", "25", "50", "150"]:
            for mm in ["-1", "0", "1"]:
                self.add("XLOOKUP", f'=XLOOKUP({k},{R["sorted_asc"]},{R["paired_y"]},"NF",{mm})', tags=["lookup", "xlookup"])
        # Multi-column XLOOKUP return (dynamic array!)
        self.add("XLOOKUP", f'=XLOOKUP("IT",{R["table_dept"]},{R["table_data"]})', is_array=True, tags=["lookup", "xlookup", "multi_col"])
        self.add("XLOOKUP", f'=XLOOKUP("IT",{R["table_dept"]},{R["table_data"]},"NF",0,-1)', is_array=True, tags=["lookup", "xlookup", "multi_col"])

        # INDEX, LOOKUP, CHOOSE, OFFSET, INDIRECT, ADDRESS
        for r_i in ["-1", "0", "1", "5", "11"]:
            for c_i in ["-1", "0", "1", "3", "5"]:
                is_arr = (r_i == "0" and c_i in ("1", "3")) or (c_i == "0" and r_i in ("1", "5")) or (r_i == "0" and c_i == "0")
                self.add("INDEX", f"=INDEX({R['table_data']},{r_i},{c_i})", is_array=is_arr, tags=["lookup", "index"])
        for r_i in ["0", "1", "5", "11"]:
            self.add("INDEX", f"=INDEX({R['num']},{r_i})", is_array=(r_i == "0"), tags=["lookup", "index"])
        for k in ["5", "10", "25", "100", "150"]:
            self.add("LOOKUP", f"=LOOKUP({k},{R['sorted_asc']},{R['paired_y']})", tags=["lookup"])
            self.add("LOOKUP", f"=LOOKUP({k},Data!$H$2:$I$11)", tags=["lookup"])
        for idx in ["-1", "0", "1", "2", "3", "4", "2.9", S["blank"], '"2"', S["err_na"]]:
            self.add("CHOOSE", f'=CHOOSE({idx},"A","B","C")', tags=["lookup"])
        self.add("CHOOSE", '=CHOOSE({1,3},"A","B","C")', is_array=True, tags=["lookup", "array"])
        for dr in ["0", "1", "5", "-1"]:
            for dc in ["0", "1", "2"]:
                self.add("OFFSET", f"=OFFSET(Data!$O$2,{dr},{dc})", tags=["ref"])
                self.add("OFFSET", f"=SUM(OFFSET(Data!$D$2,{dr},0,3,1))", tags=["ref"])
        self.add("OFFSET", "=OFFSET(Data!$O$2,0,0,3,2)", is_array=True, tags=["ref", "array"])
        self.add("OFFSET", "=OFFSET(Data!$O$2,0,0,0,1)", tags=["ref", "error"])
        for ref_txt in ['"Data!D2"', '"Data!$D$2:$D$6"', '"Sheet2!B1"', '"R2C4"', '""', '"INVALID!"', '"Data!D9999999"']:
            self.add("INDIRECT", f"=SUM(INDIRECT({ref_txt}))", tags=["ref"])
            self.add("INDIRECT", f"=INDIRECT({ref_txt})", is_array=(":" in ref_txt), tags=["ref"])
        self.add("INDIRECT", '=INDIRECT("R2C4",FALSE)', tags=["ref", "r1c1"])
        for r_n in ["1", "10", "0", "-1"]:
            for c_n in ["1", "27", "16384", "0"]:
                for abs_n in ["1", "2", "3", "4", "5"]:
                    self.add("ADDRESS", f"=ADDRESS({r_n},{c_n},{abs_n})", tags=["ref"])
                self.add("ADDRESS", f'=ADDRESS({r_n},{c_n},1,FALSE,"My Sheet")', tags=["ref"])

        # Position-sensitive isolated tests for ROW / COLUMN / FORMULATEXT / ISFORMULA / SHEET / SHEETS
        self.add("ROW", "=ROW()", sheet="Eval", cell="C7", isolated=True, tags=["position"])
        self.add("COLUMN", "=COLUMN()", sheet="Eval", cell="E4", isolated=True, tags=["position"])
        self.add("ROW", f"=ROW({R['num_small']})", is_array=True, tags=["ref"])
        self.add("COLUMN", f"=COLUMN({R['h_table']})", is_array=True, tags=["ref"])
        self.add("ROWS", f"=ROWS({R['table_data']})", tags=["ref"])
        self.add("COLUMNS", f"=COLUMNS({R['table_data']})", tags=["ref"])
        self.add("AREAS", f"=AREAS({R['num']})", tags=["ref"])
        self.add("AREAS", f"=AREAS(({R['num']},{R['pos_num']}))", tags=["ref"])
        self.add("SHEET", "=SHEET(Data!$A$1)", tags=["ref"])
        self.add("SHEET", "=SHEET(Sheet2!$A$1)", tags=["ref"])
        self.add("SHEETS", "=SHEETS(Data!$A$1)", tags=["ref"])
        self.add("SHEETS", "=SHEETS(Data:Sheet2!$A$1)", tags=["ref"])
        self.add("ISFORMULA", f"=ISFORMULA({S['formula_cell']})", tags=["info"])
        self.add("ISFORMULA", f"=ISFORMULA({S['pos_int']})", tags=["info"])
        self.add("ISFORMULA", f"=ISFORMULA({S['blank']})", tags=["info"])
        self.add("FORMULATEXT", f"=FORMULATEXT({S['formula_cell']})", tags=["info"])
        self.add("FORMULATEXT", f"=FORMULATEXT({S['pos_int']})", tags=["info"])

    def gen_conditional_and_agg_suite(self) -> None:
        S, R = self.S, self.R
        # Core aggregations across all range shapes
        agg_fns = ["SUM", "AVERAGE", "AVERAGEA", "COUNT", "COUNTA", "COUNTBLANK", "MAX", "MAXA", "MIN", "MINA", "PRODUCT", "SUMSQ"]
        test_ranges = [R["num"], R["pos_num"], R["mixed"], R["with_err"], R["blank_range"], R["text_keys"], S["blank"], S["empty_str"], S["bool_true"], S["num_str_5"]]
        for fn in agg_fns:
            for rg in test_ranges:
                if fn == "COUNTBLANK" and rg.startswith("Data!$B$"):
                    self.add(fn, f"={fn}({rg}:{rg.split('!')[1]})", tags=["agg"])
                else:
                    self.add(fn, f"={fn}({rg})", tags=["agg", "coercion"])
            if fn != "COUNTBLANK":
                # Direct literal vs cell ref coercion difference!
                self.add(fn, f'={fn}(1,"2",TRUE,FALSE)', tags=["agg", "literal_coercion"])
                self.add(fn, f'={fn}({S["pos_int"]},{S["num_str_5"]},{S["bool_true"]},{S["blank"]},{S["empty_str"]})', tags=["agg", "ref_coercion"])

        # Criteria functions (COUNTIF, SUMIF, AVERAGEIF, COUNTIFS, SUMIFS, AVERAGEIFS, MAXIFS, MINIFS)
        crits = [
            '">20"', '">=20"', '"<20"', '"<=0"', '"<>20"', '"=20"', '20', '"20"',
            '""', '"="', '"<>"', '"<>*"', '"*"', '"?*"', '"a*"', '"*a*"', '"a~*b"',
            '"Apple"', '"apple"', '"中文"', 'TRUE', 'FALSE', S["blank"], S["empty_str"],
            '"#DIV/0!"', '"#N/A"',
        ]
        for cr in crits:
            self.add("COUNTIF", f"=COUNTIF({R['mixed']},{cr})", tags=["criteria"])
            self.add("COUNTIF", f"=COUNTIF({R['num']},{cr})", tags=["criteria"])
            self.add("COUNTIF", f"=COUNTIF({R['text_keys']},{cr})", tags=["criteria"])
            self.add("SUMIF", f"=SUMIF({R['num']},{cr})", tags=["criteria"])
            self.add("SUMIF", f"=SUMIF({R['text_keys']},{cr},{R['num']})", tags=["criteria"])
            self.add("AVERAGEIF", f"=AVERAGEIF({R['num']},{cr})", tags=["criteria"])
            self.add("AVERAGEIF", f"=AVERAGEIF({R['text_keys']},{cr},{R['num']})", tags=["criteria"])

        for fn in ["COUNTIFS", "SUMIFS", "AVERAGEIFS", "MAXIFS", "MINIFS"]:
            for dept_c in ['"IT"', '"Sales"', '"S*"', '"<>HR"', '"Missing"']:
                for reg_c in ['"North"', '"South"', '"<>East"', '"*"']:
                    if fn == "COUNTIFS":
                        self.add(fn, f"={fn}({R['table_dept']},{dept_c},{R['table_region']},{reg_c})", tags=["criteria"])
                    else:
                        self.add(fn, f"={fn}({R['table_sales']},{R['table_dept']},{dept_c},{R['table_region']},{reg_c})", tags=["criteria"])
            if fn != "COUNTIFS":
                self.add(fn, f"={fn}({R['table_sales']},{R['table_dept']},\"IT\",{R['table_sales']},\">2000\")", tags=["criteria"])
                self.add(fn, f"={fn}({R['table_sales']},{R['table_dept']},\"None\",{R['table_sales']},\">0\")", tags=["criteria", "empty_match"])

        # SUMPRODUCT
        for expr in [
            f"=SUMPRODUCT({R['num_small']},{R['pos_small']})",
            f"=SUMPRODUCT(({R['table_dept']}=\"IT\")*1,{R['table_sales']})",
            f"=SUMPRODUCT(--({R['table_dept']}=\"Sales\"),--({R['table_sales']}>1200),{R['table_cost']})",
            f"=SUMPRODUCT({R['mixed']})",
            f"=SUMPRODUCT({R['num_small']},{R['num']})",  # mismatched size -> #VALUE!
            f"=SUMPRODUCT({R['with_err']})",
        ]:
            self.add("SUMPRODUCT", expr, tags=["agg", "sumproduct"])

        # SUBTOTAL & AGGREGATE (with HiddenRows and ErrRange)
        for code in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 0, 12, 112]:
            self.add("SUBTOTAL", f"=SUBTOTAL({code},{R['hidden_vals']})", tags=["visibility", "hidden_rows"])
        for fn_num in [1, 2, 3, 4, 5, 6, 7, 9, 12, 14, 15, 16, 17, 18, 19]:
            for opt in [0, 1, 2, 3, 4, 5, 6, 7]:
                if fn_num in (14, 15):
                    self.add("AGGREGATE", f"=AGGREGATE({fn_num},{opt},{R['hidden_vals']},2)", tags=["visibility", "aggregate"])
                elif fn_num in (16, 18):
                    self.add("AGGREGATE", f"=AGGREGATE({fn_num},{opt},{R['hidden_vals']},0.5)", tags=["visibility", "aggregate"])
                elif fn_num in (17, 19):
                    self.add("AGGREGATE", f"=AGGREGATE({fn_num},{opt},{R['hidden_vals']},2)", tags=["visibility", "aggregate"])
                else:
                    self.add("AGGREGATE", f"=AGGREGATE({fn_num},{opt},{R['hidden_vals']})", tags=["visibility", "aggregate"])
                    if opt in (4, 6):
                        self.add("AGGREGATE", f"=AGGREGATE({fn_num},{opt},{R['with_err']})", tags=["aggregate", "ignore_error"])

    def gen_text_suite(self) -> None:
        S, R = self.S, self.R
        texts = ['""', '"abc"', '"ABC"', '"Hello World"', '"中文测试123"', '"  a   b  "', '"a,b,c,d"', S["blank"], S["empty_str"], S["pos_int"], S["bool_true"]]
        for t in texts:
            self.add("LEN", f"=LEN({t})", tags=["text"])
            self.add("LENB", f"=LENB({t})", tags=["text", "dbcs"])
            self.add("TRIM", f"=TRIM({t})", tags=["text"])
            self.add("CLEAN", f"=CLEAN({t})", tags=["text"])
            self.add("LOWER", f"=LOWER({t})", tags=["text"])
            self.add("UPPER", f"=UPPER({t})", tags=["text"])
            self.add("PROPER", f"=PROPER({t})", tags=["text"])
            self.add("T", f"=T({t})", tags=["text"])
            for n in ["-1", "0", "1", "3", "20"]:
                self.add("LEFT", f"=LEFT({t},{n})", tags=["text"])
                self.add("RIGHT", f"=RIGHT({t},{n})", tags=["text"])
                self.add("LEFTB", f"=LEFTB({t},{n})", tags=["text", "dbcs"])
                self.add("RIGHTB", f"=RIGHTB({t},{n})", tags=["text", "dbcs"])
            for st in ["0", "1", "2", "10"]:
                for ln in ["-1", "0", "2", "10"]:
                    self.add("MID", f"=MID({t},{st},{ln})", tags=["text"])
            self.add("MIDB", f"=MIDB({t},1,4)", tags=["text", "dbcs"])

        # FIND / SEARCH / SUBSTITUTE / REPLACE
        for fn in ["FIND", "SEARCH"]:
            for needle in ['""', '"a"', '"A"', '"b*d"', '"?b"', '"~*"', '"中文"', '"missing"']:
                for hay in ['"abcde"', '"a*b*c"', '"中文测试"', '""']:
                    self.add(fn, f"={fn}({needle},{hay})", tags=["text", "search"])
                    self.add(fn, f"={fn}({needle},{hay},2)", tags=["text", "search"])
            self.add(fn, f'={fn}("a","abc",0)', tags=["text", "edge"])
            self.add(fn, f'={fn}("a","abc",5)', tags=["text", "edge"])

        for inst in [None, "0", "1", "2", "5", "-1"]:
            if inst is None:
                self.add("SUBSTITUTE", '=SUBSTITUTE("a-b-a-b","a","X")', tags=["text"])
                self.add("SUBSTITUTE", '=SUBSTITUTE("abc","","X")', tags=["text", "edge"])
            else:
                self.add("SUBSTITUTE", f'=SUBSTITUTE("a-b-a-b","a","X",{inst})', tags=["text"])
        for st in ["0", "1", "3", "10"]:
            for nc in ["-1", "0", "2", "10"]:
                self.add("REPLACE", f'=REPLACE("abcdef",{st},{nc},"XY")', tags=["text"])
        self.add("REPLACEB", '=REPLACEB("中文abc",1,4,"X")', tags=["text", "dbcs"])

        # TEXTJOIN / TEXTBEFORE / TEXTAFTER / TEXTSPLIT / CONCAT
        for ign in ["TRUE", "FALSE"]:
            self.add("TEXTJOIN", f'=TEXTJOIN(",",{ign},{R["mixed"]})', tags=["text"])
            self.add("TEXTJOIN", f'=TEXTJOIN("-",{ign},"a","","b",{S["blank"]},"c")', tags=["text"])
            self.add("TEXTJOIN", f'=TEXTJOIN("",{ign},{R["text_keys"]})', tags=["text"])
        self.add("CONCAT", f"=CONCAT({R['mixed']})", tags=["text"])
        self.add("CONCATENATE", f'=CONCATENATE("A",1,TRUE,{S["blank"]},{S["empty_str"]},"中")', tags=["text"])

        for fn in ["TEXTBEFORE", "TEXTAFTER"]:
            for src in ['"a-b-c-d"', '""', '"nodelim"', '"A-b-C"']:
                for delim in ['"-"', '""', '{"-","_"}']:
                    self.add(fn, f"={fn}({src},{delim})", tags=["text", "365"])
                    for inst in ["1", "2", "-1", "-2", "0", "5"]:
                        self.add(fn, f"={fn}({src},{delim},{inst})", tags=["text", "365"])
                    self.add(fn, f'={fn}({src},{delim},1,1,1,"NF")', tags=["text", "365"])

        for expr in [
            '=TEXTSPLIT("a,b,c",",")',
            '=TEXTSPLIT("a,b;c,d",",",";")',
            '=TEXTSPLIT("a,,b;c,d,e",",",";",TRUE)',
            '=TEXTSPLIT("a,,b;c,d,e",",",";",FALSE,0,"PAD")',
            '=TEXTSPLIT("a,b;c",",",";",FALSE,0,"PAD")',
            '=TEXTSPLIT("one-two-three","-")',
        ]:
            self.add("TEXTSPLIT", expr, is_array=True, tags=["text", "365"])

        # TEXT formatting, VALUE, NUMBERVALUE, CHAR, CODE, UNICHAR, UNICODE, REPT
        fmt_codes = ['"0"', '"0.00"', '"#,##0.00"', '"0.0%"', '"0.00E+00"', '"yyyy-mm-dd"', '"yyyy/mm/dd hh:mm"', '"+0;-0;0"', '"@"', '"00000"']
        for v in ["0", "1234.567", "-42.5", "0.125", "45306", "45306.5625", '"abc"']:
            for fmt in fmt_codes:
                self.add("TEXT", f"=TEXT({v},{fmt})", tags=["text", "format"])
        for s in ['"123"', '"-45.67"', '"1,234.50"', '"50%"', '"1.5E3"', '" 42 "', '""', '"abc"', '"$100"']:
            self.add("VALUE", f"=VALUE({s})", tags=["text", "coercion"])
        for expr in [
            '=NUMBERVALUE("1,234.56",".",",")',
            '=NUMBERVALUE("1.234,56",",",".")',
            '=NUMBERVALUE("50%%")',
            '=NUMBERVALUE("")',
            '=NUMBERVALUE("abc")',
            '=NUMBERVALUE("1 234,5",","," ")',
        ]:
            self.add("NUMBERVALUE", expr, tags=["text"])
        for n in ["0", "1", "65", "97", "122", "255", "256", "-1"]:
            self.add("CHAR", f"=CHAR({n})", tags=["text"])
        for n in ["0", "65", "20013", "65535", "128512", "-1"]:
            self.add("UNICHAR", f"=UNICHAR({n})", tags=["text", "unicode"])
        for s in ['"A"', '"a"', '"中"', '""']:
            self.add("CODE", f"=CODE({s})", tags=["text"])
            self.add("UNICODE", f"=UNICODE({s})", tags=["text", "unicode"])
        for n in ["-1", "0", "1", "5", "2.9"]:
            self.add("REPT", f'=REPT("ab",{n})', tags=["text"])
        # REGEX* (365)
        for expr in [
            '=REGEXTEST("Order-2025-0042","[0-9]{4}")',
            '=REGEXTEST("Hello","hello",1)',
            '=REGEXTEST("Hello","hello",0)',
            '=REGEXEXTRACT("Order-2025-0042","[0-9]+")',
            '=REGEXEXTRACT("a1 b2 c3","[a-z][0-9]",1)',
            '=REGEXREPLACE("2025-12-06","-","/")',
            '=REGEXREPLACE("a1b2c3","[0-9]","X",2)',
        ]:
            fn = extract_functions(expr)[0]
            self.add(fn, expr, is_array=(fn == "REGEXEXTRACT" and ",1)" in expr), tags=["text", "regex", "365"])

        # East-Asian / regional text
        for expr in [
            '=ASC("ＡＢＣ１２３")', '=DBCS("ABC123")', '=WIDECHAR("ABC123")', '=JIS("ABC123")',
            '=FIXED(1234.567,2,FALSE)', '=FIXED(1234.567,-1,TRUE)',
            '=DOLLAR(1234.567,2)', '=DOLLAR(-1234.5,0)',
            '=RMB(1234.56,2)', '=NUMBERSTRING(12345,1)', '=NUMBERSTRING(12345,2)', '=NUMBERSTRING(12345,3)',
            '=BAHTTEXT(1234.5)', '=ENCODEURL("a b&c=中文")',
            '=VALUETOTEXT("abc",0)', '=VALUETOTEXT("abc",1)', '=VALUETOTEXT(TRUE,1)',
            '=ARRAYTOTEXT({1,2;"a","b"},0)', '=ARRAYTOTEXT({1,2;"a","b"},1)',
        ]:
            fn = extract_functions(expr)[0]
            self.add(fn, expr, tags=["text", "regional"])

    def gen_date_time_suite(self) -> None:
        S, R = self.S, self.R
        # 1900 leap-year boundary & rollover!
        date_tuples = [
            (1900, 1, 1), (1900, 2, 28), (1900, 2, 29), (1900, 3, 1),
            (1900, 1, 0), (1900, 0, 1), (0, 1, 1), (99, 12, 31), (1899, 12, 31),
            (2024, 2, 29), (2023, 2, 29), (2024, 0, 15), (2024, 13, 32), (2024, 1, -5),
            (9999, 12, 31), (10000, 1, 1), (-1, 1, 1),
        ]
        for y, m, d in date_tuples:
            self.add("DATE", f"=DATE({y},{m},{d})", tags=["date", "1900_boundary"])

        serials = ["0", "1", "59", "60", "61", "45306", "45351", "45658", "45306.5625", "-1", S["blank"], S["empty_str"]]
        for ser in serials:
            for fn in ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND", "ISOWEEKNUM"]:
                self.add(fn, f"={fn}({ser})", tags=["date"])
        for ser in ["1", "59", "60", "61", "45306", "45351"]:
            for rt in ["1", "2", "3", "11", "12", "13", "14", "15", "16", "17"]:
                self.add("WEEKDAY", f"=WEEKDAY({ser},{rt})", tags=["date"])
            for rt in ["1", "2", "11", "12", "13", "14", "15", "16", "17", "21"]:
                self.add("WEEKNUM", f"=WEEKNUM({ser},{rt})", tags=["date"])

        # EDATE / EOMONTH month-end & leap-day edges
        for base in ["DATE(2024,1,31)", "DATE(2024,2,29)", "DATE(2023,1,31)", "DATE(1900,1,31)", "60"]:
            for mon in ["-13", "-1", "0", "1", "2", "12", "1.9", "-1.9"]:
                self.add("EDATE", f"=EDATE({base},{mon})", tags=["date", "month_end"])
                self.add("EOMONTH", f"=EOMONTH({base},{mon})", tags=["date", "month_end"])

        # DATEDIF all 6 units across tricky date pairs
        dif_pairs = [
            ("DATE(2020,2,29)", "DATE(2024,2,28)"),
            ("DATE(2020,2,29)", "DATE(2024,2,29)"),
            ("DATE(2023,1,31)", "DATE(2023,3,1)"),
            ("DATE(2024,1,15)", "DATE(2024,1,15)"),
            ("DATE(2024,6,30)", "DATE(2024,1,15)"),  # start > end -> #NUM!
            ("DATE(1900,1,1)", "DATE(1900,3,1)"),
            ("DATE(2023,8,31)", "DATE(2024,2,29)"),
        ]
        for s_d, e_d in dif_pairs:
            for unit in ['"Y"', '"M"', '"D"', '"MD"', '"YM"', '"YD"', '"X"']:
                self.add("DATEDIF", f"=DATEDIF({s_d},{e_d},{unit})", tags=["date", "datedif"])

        # YEARFRAC / DAYS360 / DAYS / NETWORKDAYS / WORKDAY
        for s_d, e_d in [("DATE(2024,1,1)", "DATE(2024,12,31)"), ("DATE(2023,1,31)", "DATE(2024,2,29)"), ("DATE(2024,3,31)", "DATE(2024,6,30)"), ("DATE(2024,1,15)", "DATE(2024,1,15)")]:
            self.add("DAYS", f"=DAYS({e_d},{s_d})", tags=["date"])
            for meth in ["FALSE", "TRUE"]:
                self.add("DAYS360", f"=DAYS360({s_d},{e_d},{meth})", tags=["date"])
            for basis in ["0", "1", "2", "3", "4", "5", "-1"]:
                self.add("YEARFRAC", f"=YEARFRAC({s_d},{e_d},{basis})", tags=["date", "financial"])

        for wk in ["1", "2", "7", "11", "17", '"0000011"', '"1010101"', '"1111111"']:
            self.add("NETWORKDAYS.INTL", f"=NETWORKDAYS.INTL(DATE(2024,1,1),DATE(2024,1,31),{wk},{R['holidays']})", tags=["date"])
            self.add("WORKDAY.INTL", f"=WORKDAY.INTL(DATE(2024,1,1),15,{wk},{R['holidays']})", tags=["date"])
        for d in ["-10", "0", "1", "10", "25"]:
            self.add("WORKDAY", f"=WORKDAY(DATE(2024,1,1),{d},{R['holidays']})", tags=["date"])
        self.add("NETWORKDAYS", f"=NETWORKDAYS(DATE(2024,1,1),DATE(2024,5,31),{R['holidays']})", tags=["date"])
        self.add("NETWORKDAYS", "=NETWORKDAYS(DATE(2024,5,31),DATE(2024,1,1))", tags=["date"])

        # TIME / TIMEVALUE / DATEVALUE / DATESTRING
        for h, m, s in [(0, 0, 0), (12, 30, 45), (25, 0, 0), (0, 90, 0), (23, 59, 59), (-1, 0, 0)]:
            self.add("TIME", f"=TIME({h},{m},{s})", tags=["time"])
        for ds in ['"2024-01-15"', '"2024/02/29"', '"1900-03-01"', '"invalid"']:
            self.add("DATEVALUE", f"=DATEVALUE({ds})", tags=["date"])
        for ts in ['"14:30:15"', '"00:00:00"', '"23:59:59"', '"2:30 PM"', '"invalid"']:
            self.add("TIMEVALUE", f"=TIMEVALUE({ts})", tags=["time"])
        for ser in ["45306", "45351", "60"]:
            self.add("DATESTRING", f"=DATESTRING({ser})", tags=["date", "regional"])

    def gen_financial_suite(self) -> None:
        S, R = self.S, self.R
        # TVM functions: PMT, PV, FV, NPER, IPMT, PPMT, RATE
        for rate in ["0", "0.05/12", "-0.02", "0.1"]:
            for ty in ["0", "1"]:
                self.add("PMT", f"=PMT({rate},12,10000,0,{ty})", tags=["financial"])
                self.add("PV", f"=PV({rate},12,-900,0,{ty})", tags=["financial"])
                self.add("FV", f"=FV({rate},12,-900,-1000,{ty})", tags=["financial"])
                self.add("NPER", f"=NPER({rate},-900,10000,0,{ty})", tags=["financial"])
                for per in ["0", "1", "6", "12", "13"]:
                    self.add("IPMT", f"=IPMT({rate},{per},12,10000,0,{ty})", tags=["financial"])
                    self.add("PPMT", f"=PPMT({rate},{per},12,10000,0,{ty})", tags=["financial"])
                self.add("RATE", f"=RATE(12,-900,10000,0,{ty})", tags=["financial"])

        # CUMIPMT / CUMPRINC
        for sp, ep in [(1, 12), (1, 1), (6, 12), (0, 6), (6, 3)]:
            for ty in ["0", "1"]:
                self.add("CUMIPMT", f"=CUMIPMT(0.06/12,12,10000,{sp},{ep},{ty})", tags=["financial"])
                self.add("CUMPRINC", f"=CUMPRINC(0.06/12,12,10000,{sp},{ep},{ty})", tags=["financial"])

        # NPV, IRR, MIRR, XNPV, XIRR
        for r in ["-0.5", "0", "0.08", "0.25", "-1"]:
            self.add("NPV", f"=NPV({r},{R['cashflows']})", tags=["financial"])
            self.add("XNPV", f"=XNPV({r},{R['cashflows']},{R['cf_dates']})", tags=["financial"])
        for g in ["-0.1", "0.1", "0.5"]:
            self.add("IRR", f"=IRR({R['cashflows']},{g})", tags=["financial"])
            self.add("XIRR", f"=XIRR({R['cashflows']},{R['cf_dates']},{g})", tags=["financial"])
        self.add("IRR", "=IRR({-100,50,60,30})", tags=["financial"])
        self.add("IRR", "=IRR({100,50,60})", tags=["financial", "no_sign_change"])
        self.add("MIRR", f"=MIRR({R['cashflows']},0.08,0.12)", tags=["financial"])

        # Depreciation: SLN, SYD, DB, DDB, VDB, AMORLINC, AMORDEGRC
        self.add("SLN", "=SLN(10000,1000,5)", tags=["financial"])
        self.add("SLN", "=SLN(10000,1000,0)", tags=["financial"])
        for per in ["0", "1", "3", "5", "6"]:
            self.add("SYD", f"=SYD(10000,1000,5,{per})", tags=["financial"])
            self.add("DB", f"=DB(10000,1000,5,{per},7)", tags=["financial"])
            self.add("DDB", f"=DDB(10000,1000,5,{per},2)", tags=["financial"])
        for sp, ep in [(0, 1), (0, 2.5), (1, 3), (0, 5)]:
            for ns in ["FALSE", "TRUE"]:
                self.add("VDB", f"=VDB(10000,1000,5,{sp},{ep},2,{ns})", tags=["financial"])
        for basis in ["0", "1", "3", "4"]:
            self.add("AMORLINC", f"=AMORLINC(2400,DATE(2024,8,19),DATE(2024,12,31),300,1,0.15,{basis})", tags=["financial"])
            self.add("AMORDEGRC", f"=AMORDEGRC(2400,DATE(2024,8,19),DATE(2024,12,31),300,1,0.15,{basis})", tags=["financial"])

        # Rates & Conversion
        for r in ["0", "0.06", "0.12", "-0.05"]:
            for n in ["1", "4", "12", "0"]:
                self.add("EFFECT", f"=EFFECT({r},{n})", tags=["financial"])
                self.add("NOMINAL", f"=NOMINAL({r},{n})", tags=["financial"])
        self.add("PDURATION", "=PDURATION(0.025,2000,2200)", tags=["financial"])
        self.add("RRI", "=RRI(8,10000,11000)", tags=["financial"])
        self.add("DOLLARDE", "=DOLLARDE(1.02,16)", tags=["financial"])
        self.add("DOLLARFR", "=DOLLARFR(1.125,16)", tags=["financial"])
        self.add("FVSCHEDULE", f"=FVSCHEDULE(1000,{R['rate_sched']})", tags=["financial"])

        # Bonds across basis 0..4 and frequency 1/2/4
        s_dt = "DATE(2024,2,15)"
        m_dt = "DATE(2028,11,15)"
        i_dt = "DATE(2023,11,15)"
        fc_dt = "DATE(2024,5,15)"
        li_dt = "DATE(2028,5,15)"
        for basis in ["0", "1", "2", "3", "4"]:
            for freq in ["1", "2", "4"]:
                self.add("PRICE", f"=PRICE({s_dt},{m_dt},0.0575,0.065,100,{freq},{basis})", tags=["financial", "bond"])
                self.add("YIELD", f"=YIELD({s_dt},{m_dt},0.0575,95.04287,100,{freq},{basis})", tags=["financial", "bond"])
                self.add("DURATION", f"=DURATION({s_dt},{m_dt},0.08,0.09,{freq},{basis})", tags=["financial", "bond"])
                self.add("MDURATION", f"=MDURATION({s_dt},{m_dt},0.08,0.09,{freq},{basis})", tags=["financial", "bond"])
                for cfn in ["COUPDAYBS", "COUPDAYS", "COUPDAYSNC", "COUPNCD", "COUPNUM", "COUPPCD"]:
                    self.add(cfn, f"={cfn}({s_dt},{m_dt},{freq},{basis})", tags=["financial", "bond"])
            self.add("ACCRINT", f"=ACCRINT({i_dt},{fc_dt},{s_dt},0.1,1000,2,{basis})", tags=["financial", "bond"])
            self.add("ACCRINTM", f"=ACCRINTM({i_dt},{s_dt},0.1,1000,{basis})", tags=["financial", "bond"])
            self.add("DISC", f"=DISC({s_dt},DATE(2024,8,15),97.975,100,{basis})", tags=["financial", "bond"])
            self.add("PRICEDISC", f"=PRICEDISC({s_dt},DATE(2024,8,15),0.0525,100,{basis})", tags=["financial", "bond"])
            self.add("YIELDDISC", f"=YIELDDISC({s_dt},DATE(2024,8,15),97.975,100,{basis})", tags=["financial", "bond"])
            self.add("PRICEMAT", f"=PRICEMAT({s_dt},DATE(2024,8,15),{i_dt},0.061,0.061,{basis})", tags=["financial", "bond"])
            self.add("YIELDMAT", f"=YIELDMAT({s_dt},DATE(2024,8,15),{i_dt},0.061,99.98,{basis})", tags=["financial", "bond"])
            self.add("INTRATE", f"=INTRATE({s_dt},DATE(2024,8,15),1000000,1014420,{basis})", tags=["financial", "bond"])
            self.add("RECEIVED", f"=RECEIVED({s_dt},DATE(2024,8,15),1000000,0.0575,{basis})", tags=["financial", "bond"])
            self.add("ODDFPRICE", f"=ODDFPRICE({s_dt},{m_dt},{i_dt},{fc_dt},0.0785,0.0625,100,2,{basis})", tags=["financial", "bond"])
            self.add("ODDFYIELD", f"=ODDFYIELD({s_dt},{m_dt},{i_dt},{fc_dt},0.0785,113.6,100,2,{basis})", tags=["financial", "bond"])
            self.add("ODDLPRICE", f"=ODDLPRICE(DATE(2028,8,15),{m_dt},{li_dt},0.0375,0.0405,100,2,{basis})", tags=["financial", "bond"])
            self.add("ODDLYIELD", f"=ODDLYIELD(DATE(2028,8,15),{m_dt},{li_dt},0.0375,99.875,100,2,{basis})", tags=["financial", "bond"])
        self.add("TBILLEQ", "=TBILLEQ(DATE(2024,3,31),DATE(2024,6,1),0.0914)", tags=["financial", "bond"])
        self.add("TBILLPRICE", "=TBILLPRICE(DATE(2024,3,31),DATE(2024,6,1),0.09)", tags=["financial", "bond"])
        self.add("TBILLYIELD", "=TBILLYIELD(DATE(2024,3,31),DATE(2024,6,1),98.45)", tags=["financial", "bond"])

    def gen_dynamic_array_and_functional_suite(self) -> None:
        S, R = self.S, self.R
        # SEQUENCE
        for expr in [
            "=SEQUENCE(1)", "=SEQUENCE(4)", "=SEQUENCE(3,4)", "=SEQUENCE(3,2,10,-2)",
            "=SEQUENCE(2,3,1.5,0.5)", "=SEQUENCE(0,3)", "=SEQUENCE(-1,2)", "=SEQUENCE(2,0)",
        ]:
            self.add("SEQUENCE", expr, is_array=True, tags=["dynamic_array"])

        # FILTER
        for expr in [
            f'=FILTER({R["table_data"]},{R["table_dept"]}="IT")',
            f'=FILTER({R["table_data"]},({R["table_dept"]}="IT")*({R["table_sales"]}>2200))',
            f'=FILTER({R["table_data"]},{R["table_dept"]}="None")',
            f'=FILTER({R["table_data"]},{R["table_dept"]}="None","EMPTY")',
            f'=FILTER({R["num"]},{R["num"]}>25)',
            f'=FILTER({R["h_table"]},{R["h_table"]}="Q2")',
        ]:
            self.add("FILTER", expr, is_array=True, tags=["dynamic_array"])

        # SORT & SORTBY
        for idx in ["1", "3", "4"]:
            for order in ["1", "-1"]:
                self.add("SORT", f"=SORT({R['table_data']},{idx},{order})", is_array=True, tags=["dynamic_array"])
        self.add("SORT", f"=SORT({R['num']})", is_array=True, tags=["dynamic_array"])
        self.add("SORT", f"=SORT({R['h_table']},2,-1,TRUE)", is_array=True, tags=["dynamic_array"])
        self.add("SORTBY", f"=SORTBY({R['table_data']},{R['table_dept']},1,{R['table_sales']},-1)", is_array=True, tags=["dynamic_array"])
        self.add("SORTBY", f"=SORTBY({R['text_keys']},{R['num']},-1)", is_array=True, tags=["dynamic_array"])

        # UNIQUE
        for bc in ["FALSE", "TRUE"]:
            for eo in ["FALSE", "TRUE"]:
                self.add("UNIQUE", f"=UNIQUE({R['table_dept']},{bc},{eo})", is_array=True, tags=["dynamic_array"])
                self.add("UNIQUE", f"=UNIQUE({R['text_keys']},{bc},{eo})", is_array=True, tags=["dynamic_array"])
        self.add("UNIQUE", f"=UNIQUE({R['mixed']})", is_array=True, tags=["dynamic_array"])

        # TAKE / DROP / CHOOSEROWS / CHOOSECOLS / VSTACK / HSTACK / EXPAND / TOCOL / TOROW / WRAPROWS / WRAPCOLS
        for n in ["1", "3", "-1", "-3", "0", "20", "-20"]:
            self.add("TAKE", f"=TAKE({R['table_data']},{n})", is_array=True, tags=["dynamic_array", "365"])
            self.add("DROP", f"=DROP({R['table_data']},{n})", is_array=True, tags=["dynamic_array", "365"])
        self.add("TAKE", f"=TAKE({R['table_data']},3,-2)", is_array=True, tags=["dynamic_array", "365"])
        self.add("DROP", f"=DROP({R['table_data']},-2,1)", is_array=True, tags=["dynamic_array", "365"])
        for expr in [
            f"=CHOOSEROWS({R['table_data']},1,3,-1)",
            f"=CHOOSEROWS({R['table_data']},0)",
            f"=CHOOSEROWS({R['table_data']},99)",
            f"=CHOOSECOLS({R['table_data']},1,4,-1)",
            f"=CHOOSECOLS({R['table_data']},0)",
            f"=VSTACK({R['mat2_a']},{R['mat2_b']})",
            f"=VSTACK({R['mat2_a']},{R['mat3']})",
            f"=HSTACK({R['mat2_a']},{R['mat2_b']})",
            f"=HSTACK({R['mat2_a']},{R['mat3']})",
            f"=EXPAND({R['mat2_a']},4,4,0)",
            f'=EXPAND({R["mat2_a"]},3,3,"X")',
            f"=EXPAND({R['mat2_a']},1,1)",
            "=WRAPROWS(SEQUENCE(1,7),3,\"-\")",
            "=WRAPROWS(SEQUENCE(1,6),2)",
            "=WRAPCOLS(SEQUENCE(7,1),3,\"-\")",
            "=WRAPCOLS(SEQUENCE(6,1),2)",
        ]:
            fn = extract_functions(expr)[0]
            self.add(fn, expr, is_array=True, tags=["dynamic_array", "365"])

        for fn in ["TOCOL", "TOROW"]:
            for ign in ["0", "1", "2", "3"]:
                for scan in ["FALSE", "TRUE"]:
                    self.add(fn, f"={fn}({R['mixed']},{ign},{scan})", is_array=True, tags=["dynamic_array", "365"])
                    self.add(fn, f"={fn}({R['with_err']},{ign},{scan})", is_array=True, tags=["dynamic_array", "365"])

        # Matrix functions
        self.add("TRANSPOSE", f"=TRANSPOSE({R['mat3']})", is_array=True, tags=["matrix"])
        self.add("TRANSPOSE", f"=TRANSPOSE({R['num_small']})", is_array=True, tags=["matrix"])
        self.add("MUNIT", "=MUNIT(3)", is_array=True, tags=["matrix"])
        self.add("MUNIT", "=MUNIT(0)", is_array=True, tags=["matrix"])
        self.add("MMULT", f"=MMULT({R['mat2_a']},{R['mat2_b']})", is_array=True, tags=["matrix"])
        self.add("MMULT", f"=MMULT({R['mat2_a']},{R['mat3']})", is_array=True, tags=["matrix", "dim_mismatch"])
        self.add("MINVERSE", f"=MINVERSE({R['mat2_a']})", is_array=True, tags=["matrix"])
        self.add("MINVERSE", f"=MINVERSE({R['mat3']})", is_array=True, tags=["matrix"])
        self.add("MINVERSE", f"=MINVERSE({R['mat2_singular']})", is_array=True, tags=["matrix", "singular"])
        self.add("MDETERM", f"=MDETERM({R['mat2_a']})", tags=["matrix"])
        self.add("MDETERM", f"=MDETERM({R['mat3']})", tags=["matrix"])
        self.add("MDETERM", f"=MDETERM({R['mat2_singular']})", tags=["matrix"])

        # LET / LAMBDA / MAP / REDUCE / SCAN / BYROW / BYCOL / MAKEARRAY / ISOMITTED / GROUPBY / PIVOTBY / PERCENTOF
        func_exprs = [
            ("LET", "=LET(x,10,y,20,x*y+5)", False),
            ("LET", f"=LET(a,{R['num_small']},SUM(a)/COUNT(a))", False),
            ("LET", "=LET(x,SEQUENCE(3,1),x*2+1)", True),
            ("LAMBDA", "=LAMBDA(x,x*x)(7)", False),
            ("LAMBDA", "=LAMBDA(x,y,IF(ISOMITTED(y),x*10,x+y))(5)", False),
            ("LAMBDA", "=LAMBDA(x,y,IF(ISOMITTED(y),x*10,x+y))(5,3)", False),
            ("LAMBDA", "=LET(f,LAMBDA(a,LAMBDA(b,a+b)),f(10)(5))", False),
            ("LAMBDA", "=LET(fact,LAMBDA(self,n,IF(n<=1,1,n*self(self,n-1))),fact(fact,6))", False),
            ("MAP", "=MAP(SEQUENCE(3,2),LAMBDA(x,x*10))", True),
            ("MAP", f"=MAP({R['num_small']},{R['pos_small']},LAMBDA(a,b,a+b*2))", True),
            ("REDUCE", "=REDUCE(0,SEQUENCE(5),LAMBDA(acc,v,acc+v*v))", False),
            ("REDUCE", f'=REDUCE("",{R["table_dept"]},LAMBDA(a,v,IF(a="",v,a&"|"&v)))', False),
            ("SCAN", "=SCAN(0,SEQUENCE(5),LAMBDA(acc,v,acc+v))", True),
            ("SCAN", f"=SCAN(1,{R['pos_small']},LAMBDA(acc,v,acc*v))", True),
            ("BYROW", f"=BYROW({R['mat3']},LAMBDA(rw,SUM(rw)))", True),
            ("BYROW", f"=BYROW({R['mat2_a']},LAMBDA(rw,MAX(rw)-MIN(rw)))", True),
            ("BYCOL", f"=BYCOL({R['mat3']},LAMBDA(cl,SUM(cl)))", True),
            ("BYCOL", f"=BYCOL({R['mat2_a']},LAMBDA(cl,AVERAGE(cl)))", True),
            ("MAKEARRAY", "=MAKEARRAY(3,4,LAMBDA(rw,cl,rw*10+cl))", True),
            ("MAKEARRAY", "=MAKEARRAY(2,2,LAMBDA(rw,cl,IF(rw=cl,1,0)))", True),
            ("GROUPBY", f"=GROUPBY({R['table_dept']},{R['table_sales']},SUM)", True),
            ("GROUPBY", f"=GROUPBY({R['table_dept']},{R['table_sales']},AVERAGE,0,0)", True),
            ("PIVOTBY", f"=PIVOTBY({R['table_dept']},{R['table_region']},{R['table_sales']},SUM)", True),
            ("PERCENTOF", f"=PERCENTOF({R['num_small']},{R['num']})", False),
        ]
        for fn, expr, arr in func_exprs:
            self.add(fn, expr, is_array=arr, tags=["functional", "365"])

    def gen_stats_eng_db_logic_suite(self) -> None:
        S, R = self.S, self.R
        # Statistics & Regression
        for fn in ["MEDIAN", "MODE", "MODE.SNGL", "STDEV", "STDEV.S", "STDEV.P", "STDEVP", "STDEVA", "STDEVPA", "VAR", "VAR.S", "VAR.P", "VARP", "VARA", "VARPA", "AVEDEV", "DEVSQ", "SKEW", "SKEW.P", "KURT", "GEOMEAN", "HARMEAN"]:
            for rg in [R["num"], R["pos_num"], R["mixed"], R["blank_range"]]:
                self.add(fn, f"={fn}({rg})", tags=["stats"])
        self.add("MODE.MULT", f"=MODE.MULT({R['num']})", is_array=True, tags=["stats"])
        for k in ["0", "1", "2", "5", "10", "11"]:
            self.add("LARGE", f"=LARGE({R['num']},{k})", tags=["stats"])
            self.add("SMALL", f"=SMALL({R['num']},{k})", tags=["stats"])
        for p in ["-0.1", "0", "0.25", "0.5", "0.75", "1", "1.1"]:
            for fn in ["PERCENTILE", "PERCENTILE.INC", "PERCENTILE.EXC"]:
                self.add(fn, f"={fn}({R['num']},{p})", tags=["stats"])
        for q in ["-1", "0", "1", "2", "3", "4", "5"]:
            for fn in ["QUARTILE", "QUARTILE.INC", "QUARTILE.EXC"]:
                self.add(fn, f"={fn}({R['num']},{q})", tags=["stats"])
        for x in ["-20", "-10", "10", "20", "25", "50", "100"]:
            for fn in ["RANK", "RANK.EQ", "RANK.AVG"]:
                self.add(fn, f"={fn}({x},{R['num']},0)", tags=["stats"])
                self.add(fn, f"={fn}({x},{R['num']},1)", tags=["stats"])
            for fn in ["PERCENTRANK", "PERCENTRANK.INC", "PERCENTRANK.EXC"]:
                self.add(fn, f"={fn}({R['num']},{x},3)", tags=["stats"])
        for fn in ["CORREL", "PEARSON", "RSQ", "SLOPE", "INTERCEPT", "STEYX", "COVAR", "COVARIANCE.P", "COVARIANCE.S"]:
            self.add(fn, f"={fn}({R['paired_y']},{R['paired_x']})", tags=["stats", "regression"])
        self.add("FORECAST", f"=FORECAST(12,{R['paired_y']},{R['paired_x']})", tags=["stats"])
        self.add("FORECAST.LINEAR", f"=FORECAST.LINEAR(12,{R['paired_y']},{R['paired_x']})", tags=["stats"])
        self.add("LINEST", f"=LINEST({R['paired_y']},{R['paired_x']},TRUE,TRUE)", is_array=True, tags=["stats", "regression"])
        self.add("LOGEST", f"=LOGEST({R['pos_num']},{R['paired_x']},TRUE,FALSE)", is_array=True, tags=["stats", "regression"])
        self.add("TREND", f"=TREND({R['paired_y']},{R['paired_x']},{{11;12}})", is_array=True, tags=["stats", "regression"])
        self.add("GROWTH", f"=GROWTH({R['pos_num']},{R['paired_x']},{{11;12}})", is_array=True, tags=["stats", "regression"])
        self.add("FREQUENCY", f"=FREQUENCY({R['num']},{R['bins']})", is_array=True, tags=["stats"])
        self.add("PROB", f"=PROB({R['paired_x']},{R['probs']},2,5)", tags=["stats"])
        for pct in ["0", "0.2", "0.5", "1", "-0.1"]:
            self.add("TRIMMEAN", f"=TRIMMEAN({R['num']},{pct})", tags=["stats"])
        self.add("STANDARDIZE", "=STANDARDIZE(42,40,1.5)", tags=["stats"])
        self.add("FISHER", "=FISHER(0.75)", tags=["stats"])
        self.add("FISHER", "=FISHER(1)", tags=["stats"])
        self.add("FISHERINV", "=FISHERINV(0.972955)", tags=["stats"])
        self.add("SUMX2MY2", f"=SUMX2MY2({R['num_small']},{R['pos_small']})", tags=["stats"])
        self.add("SUMX2PY2", f"=SUMX2PY2({R['num_small']},{R['pos_small']})", tags=["stats"])
        self.add("SUMXMY2", f"=SUMXMY2({R['num_small']},{R['pos_small']})", tags=["stats"])
        self.add("SERIESSUM", "=SERIESSUM(2,1,2,{1,2,3})", tags=["math"])
        self.add("MULTINOMIAL", "=MULTINOMIAL(2,3,4)", tags=["math"])

        # Statistical distributions & hypothesis tests
        dist_cases = [
            ("NORM.DIST", "=NORM.DIST(1.5,0,1,TRUE)"), ("NORM.DIST", "=NORM.DIST(1.5,0,1,FALSE)"),
            ("NORMDIST", "=NORMDIST(1.5,0,1,TRUE)"), ("NORM.INV", "=NORM.INV(0.95,0,1)"),
            ("NORMINV", "=NORMINV(0.05,10,2)"), ("NORM.S.DIST", "=NORM.S.DIST(1.96,TRUE)"),
            ("NORM.S.DIST", "=NORM.S.DIST(1.96,FALSE)"), ("NORMSDIST", "=NORMSDIST(1.96)"),
            ("NORM.S.INV", "=NORM.S.INV(0.975)"), ("NORMSINV", "=NORMSINV(0.975)"),
            ("PHI", "=PHI(0)"), ("PHI", "=PHI(1.5)"), ("GAUSS", "=GAUSS(1.96)"), ("GAUSS", "=GAUSS(-1)"),
            ("T.DIST", "=T.DIST(1.5,10,TRUE)"), ("T.DIST", "=T.DIST(1.5,10,FALSE)"),
            ("T.DIST.2T", "=T.DIST.2T(1.5,10)"), ("T.DIST.RT", "=T.DIST.RT(1.5,10)"),
            ("TDIST", "=TDIST(1.5,10,2)"), ("T.INV", "=T.INV(0.95,10)"),
            ("T.INV.2T", "=T.INV.2T(0.05,10)"), ("TINV", "=TINV(0.05,10)"),
            ("F.DIST", "=F.DIST(2.5,5,10,TRUE)"), ("F.DIST", "=F.DIST(2.5,5,10,FALSE)"),
            ("F.DIST.RT", "=F.DIST.RT(2.5,5,10)"), ("FDIST", "=FDIST(2.5,5,10)"),
            ("F.INV", "=F.INV(0.95,5,10)"), ("F.INV.RT", "=F.INV.RT(0.05,5,10)"), ("FINV", "=FINV(0.05,5,10)"),
            ("CHISQ.DIST", "=CHISQ.DIST(5,3,TRUE)"), ("CHISQ.DIST", "=CHISQ.DIST(5,3,FALSE)"),
            ("CHISQ.DIST.RT", "=CHISQ.DIST.RT(5,3)"), ("CHIDIST", "=CHIDIST(5,3)"),
            ("CHISQ.INV", "=CHISQ.INV(0.95,3)"), ("CHISQ.INV.RT", "=CHISQ.INV.RT(0.05,3)"), ("CHIINV", "=CHIINV(0.05,3)"),
            ("BETA.DIST", "=BETA.DIST(0.4,2,5,TRUE)"), ("BETA.DIST", "=BETA.DIST(0.4,2,5,FALSE,0,1)"),
            ("BETADIST", "=BETADIST(0.4,2,5)"), ("BETA.INV", "=BETA.INV(0.5,2,5)"), ("BETAINV", "=BETAINV(0.5,2,5)"),
            ("GAMMA", "=GAMMA(5)"), ("GAMMA", "=GAMMA(2.5)"), ("GAMMA", "=GAMMA(0)"),
            ("GAMMALN", "=GAMMALN(4.5)"), ("GAMMALN.PRECISE", "=GAMMALN.PRECISE(4.5)"),
            ("GAMMA.DIST", "=GAMMA.DIST(10,9,2,TRUE)"), ("GAMMA.DIST", "=GAMMA.DIST(10,9,2,FALSE)"),
            ("GAMMADIST", "=GAMMADIST(10,9,2,TRUE)"), ("GAMMA.INV", "=GAMMA.INV(0.5,9,2)"), ("GAMMAINV", "=GAMMAINV(0.5,9,2)"),
            ("BINOM.DIST", "=BINOM.DIST(6,10,0.5,FALSE)"), ("BINOM.DIST", "=BINOM.DIST(6,10,0.5,TRUE)"),
            ("BINOMDIST", "=BINOMDIST(6,10,0.5,TRUE)"), ("BINOM.DIST.RANGE", "=BINOM.DIST.RANGE(10,0.5,3,6)"),
            ("BINOM.INV", "=BINOM.INV(10,0.5,0.75)"), ("CRITBINOM", "=CRITBINOM(10,0.5,0.75)"),
            ("POISSON.DIST", "=POISSON.DIST(2,5,TRUE)"), ("POISSON.DIST", "=POISSON.DIST(2,5,FALSE)"),
            ("POISSON", "=POISSON(2,5,TRUE)"),
            ("EXPON.DIST", "=EXPON.DIST(0.2,10,TRUE)"), ("EXPON.DIST", "=EXPON.DIST(0.2,10,FALSE)"),
            ("EXPONDIST", "=EXPONDIST(0.2,10,TRUE)"),
            ("WEIBULL.DIST", "=WEIBULL.DIST(105,20,100,TRUE)"), ("WEIBULL.DIST", "=WEIBULL.DIST(105,20,100,FALSE)"),
            ("WEIBULL", "=WEIBULL(105,20,100,TRUE)"),
            ("LOGNORM.DIST", "=LOGNORM.DIST(4,3.5,1.2,TRUE)"), ("LOGNORM.DIST", "=LOGNORM.DIST(4,3.5,1.2,FALSE)"),
            ("LOGNORMDIST", "=LOGNORMDIST(4,3.5,1.2)"), ("LOGNORM.INV", "=LOGNORM.INV(0.5,3.5,1.2)"), ("LOGINV", "=LOGINV(0.5,3.5,1.2)"),
            ("HYPGEOM.DIST", "=HYPGEOM.DIST(1,4,8,20,FALSE)"), ("HYPGEOM.DIST", "=HYPGEOM.DIST(1,4,8,20,TRUE)"),
            ("HYPGEOMDIST", "=HYPGEOMDIST(1,4,8,20)"),
            ("NEGBINOM.DIST", "=NEGBINOM.DIST(10,5,0.25,FALSE)"), ("NEGBINOM.DIST", "=NEGBINOM.DIST(10,5,0.25,TRUE)"),
            ("NEGBINOMDIST", "=NEGBINOMDIST(10,5,0.25)"),
            ("CONFIDENCE", "=CONFIDENCE(0.05,2.5,50)"), ("CONFIDENCE.NORM", "=CONFIDENCE.NORM(0.05,2.5,50)"),
            ("CONFIDENCE.T", "=CONFIDENCE.T(0.05,2.5,50)"),
            ("Z.TEST", f"=Z.TEST({R['pos_num']},6)"), ("ZTEST", f"=ZTEST({R['pos_num']},6)"),
            ("T.TEST", f"=T.TEST({R['num_small']},{R['pos_small']},2,1)"),
            ("TTEST", f"=TTEST({R['num_small']},{R['pos_small']},2,2)"),
            ("F.TEST", f"=F.TEST({R['num_small']},{R['pos_small']})"),
            ("FTEST", f"=FTEST({R['num_small']},{R['pos_small']})"),
            ("CHISQ.TEST", f"=CHISQ.TEST({R['chi_actual']},{R['chi_expected']})"),
            ("CHITEST", f"=CHITEST({R['chi_actual']},{R['chi_expected']})"),
            ("FORECAST.ETS", f"=FORECAST.ETS(9,{R['ets_values']},{R['ets_timeline']})"),
            ("FORECAST.ETS.CONFINT", f"=FORECAST.ETS.CONFINT(9,{R['ets_values']},{R['ets_timeline']},0.95)"),
            ("FORECAST.ETS.SEASONALITY", f"=FORECAST.ETS.SEASONALITY({R['ets_values']},{R['ets_timeline']})"),
            ("FORECAST.ETS.STAT", f"=FORECAST.ETS.STAT({R['ets_values']},{R['ets_timeline']},1)"),
        ]
        for fn, expr in dist_cases:
            self.add(fn, expr, tags=["stats", "distribution"])

        # Database functions (all 12)
        for fn in ["DSUM", "DAVERAGE", "DCOUNT", "DCOUNTA", "DMAX", "DMIN", "DPRODUCT", "DSTDEV", "DSTDEVP", "DVAR", "DVARP"]:
            for fld in ['"Sales"', "3", '"Cost"', "4", '"Dept"', '"BadField"', "0"]:
                self.add(fn, f"={fn}({R['table_full']},{fld},{R['db_criteria']})", tags=["database"])
        self.add("DGET", f'=DGET({R["table_full"]},"Sales",{R["db_criteria_unique"]})', tags=["database"])
        self.add("DGET", f'=DGET({R["table_full"]},"Sales",{R["db_criteria"]})', tags=["database", "multi_match_num"])

        # Engineering (Base conversions, Bitwise, Complex, Bessel, Erf, Convert)
        for expr in [
            '=BIN2DEC("1010")', '=BIN2DEC("1111111111")', '=BIN2HEX("1111",4)', '=BIN2OCT("1010",4)',
            '=DEC2BIN(10,8)', '=DEC2BIN(-1)', '=DEC2HEX(255,4)', '=DEC2HEX(-1)', '=DEC2OCT(64,4)', '=DEC2OCT(-1)',
            '=HEX2BIN("F",8)', '=HEX2DEC("FF")', '=HEX2DEC("FFFFFFFFFF")', '=HEX2OCT("FF",4)',
            '=OCT2BIN("77",8)', '=OCT2DEC("77")', '=OCT2HEX("77",4)',
            "=BITAND(13,25)", "=BITOR(13,25)", "=BITXOR(13,25)", "=BITLSHIFT(4,2)", "=BITRSHIFT(16,2)",
            "=BITAND(-1,5)", "=BITLSHIFT(1,54)",
            "=DELTA(5,5)", "=DELTA(5,4)", "=DELTA(0)", "=GESTEP(5,4)", "=GESTEP(-1)",
            "=ERF(0.745)", "=ERF(0.5,1.5)", "=ERF(-0.5)", "=ERF.PRECISE(0.745)", "=ERFC(1)", "=ERFC.PRECISE(1)",
            "=BESSELI(1.5,1)", "=BESSELJ(1.9,2)", "=BESSELK(1.5,1)", "=BESSELY(2.5,1)",
            '=CONVERT(1,"m","ft")', '=CONVERT(100,"C","F")', '=CONVERT(1,"kg","lbm")', '=CONVERT(1,"hr","sec")',
            '=CONVERT(1,"byte","bit")', '=CONVERT(1,"km","mi")', '=CONVERT(1,"m","kg")',
            '=COMPLEX(3,4)', '=COMPLEX(3,-4,"j")', '=COMPLEX(0,0)',
            '=IMABS("3+4i")', '=IMAGINARY("3+4i")', '=IMREAL("3+4i")', '=IMARGUMENT("3+4i")',
            '=IMCONJUGATE("3+4i")', '=IMSUM("3+4i","1-2i")', '=IMSUB("3+4i","1-2i")',
            '=IMPRODUCT("3+4i","1-2i")', '=IMDIV("3+4i","1-2i")', '=IMPOWER("2+3i",2)',
            '=IMSQRT("3+4i")', '=IMEXP("1+2i")', '=IMLN("3+4i")', '=IMLOG10("3+4i")', '=IMLOG2("3+4i")',
            '=IMSIN("1+2i")', '=IMCOS("1+2i")', '=IMTAN("1+2i")',
        ]:
            fn = extract_functions(expr)[0]
            self.add(fn, expr, tags=["engineering"])

        # Logic & Info across ALL poison scalars
        all_poison_keys = [
            "blank", "empty_str", "zero", "neg_zero", "one", "neg_one", "pos_float",
            "num_str_5", "text_abc", "bool_true", "bool_false",
            "err_div0", "err_na", "err_value", "err_num", "err_ref", "err_name", "err_null",
        ]
        for k in all_poison_keys:
            ref = S[k]
            for fn in ["ISBLANK", "ISNUMBER", "ISTEXT", "ISNONTEXT", "ISLOGICAL", "ISERROR", "ISERR", "ISNA", "ISEVEN", "ISODD", "ISREF", "TYPE", "N", "ERROR.TYPE", "NOT"]:
                self.add(fn, f"={fn}({ref})", tags=["info_logic", "poison"])
            self.add("IF", f'=IF({ref},"T","F")', tags=["logic", "poison"])
            self.add("IFERROR", f'=IFERROR({ref},"CAUGHT")', tags=["logic", "poison"])
            self.add("IFNA", f'=IFNA({ref},"CAUGHT_NA")', tags=["logic", "poison"])
        for expr in [
            "=IF(TRUE,1)", "=IF(FALSE,1)", "=IF(TRUE,,2)", "=IF(FALSE,1,)",
            '=IFS(FALSE,1,TRUE,2)', '=IFS(FALSE,1,FALSE,2)',
            '=SWITCH(2,1,"a",2,"b","def")', '=SWITCH(9,1,"a",2,"b","def")', '=SWITCH(9,1,"a",2,"b")',
            f"=AND({R['mixed']})", f"=OR({R['mixed']})", f"=XOR({R['mixed']})",
            f"=AND({R['blank_range']})", f"=OR({R['blank_range']})", f"=XOR({R['blank_range']})",
            "=AND(TRUE,1,0)", "=OR(FALSE,0,2)", "=XOR(TRUE,TRUE,TRUE)", "=XOR(TRUE,FALSE)",
            "=TRUE()", "=FALSE()", "=NA()",
            "=TYPE({1,2})", "=ISREF(Data!$A$1)", "=ISREF(123)", "=ISREF(INDIRECT(\"Data!A1\"))",
        ]:
            fn = extract_functions(expr)[0]
            self.add(fn, expr, tags=["logic_info"])

    # ------------------------------------------------------------------
    # Layer 3: Universal Signature-Driven Poison Sweeper Across ALL 500 Functions
    # ------------------------------------------------------------------
    def _default_arg_for_param(
        self,
        fn: str,
        p_name: str,
        idx: int,
        *,
        total_args: Optional[int] = None,
    ) -> str:
        """Synthesize a semantically valid default argument expression for any parameter name."""
        S, R = self.S, self.R
        p = p_name.lower().replace("'", "")
        # Function-specific overrides for tricky signatures
        if fn in ("DAVERAGE", "DCOUNT", "DCOUNTA", "DGET", "DMAX", "DMIN", "DPRODUCT", "DSTDEV", "DSTDEVP", "DSUM", "DVAR", "DVARP"):
            if idx == 0:
                return R["table_full"]
            if idx == 1:
                return '"Sales"'
            return R["db_criteria_unique"] if fn == "DGET" else R["db_criteria"]
        if fn in ("CHISQ.TEST", "CHITEST"):
            return R["chi_actual"] if idx == 0 else R["chi_expected"]
        if fn.startswith("FORECAST.ETS"):
            if "target" in p:
                return "9"
            if "value" in p:
                return R["ets_values"]
            if "timeline" in p:
                return R["ets_timeline"]
            if "statistic" in p:
                return "1"
            if "confidence" in p:
                return "0.95"
            return "1"
        if fn in ("GROUPBY",):
            return [R["table_dept"], R["table_sales"], "SUM", "0", "0", "1"][min(idx, 5)]
        if fn in ("PIVOTBY",):
            return [R["table_dept"], R["table_region"], R["table_sales"], "SUM", "0"][min(idx, 4)]
        if fn == "PERCENTOF":
            return R["num_small"] if idx == 0 else R["num"]
        if fn in ("BYROW", "BYCOL"):
            if "lambda" in p:
                return "LAMBDA(rw,SUM(rw))"
            return R["mat2_a"] if idx == 0 else "LAMBDA(rw,SUM(rw))"
        if fn == "MAP":
            if "lambda" in p:
                if total_args is not None and total_args >= 3:
                    return "LAMBDA(a,b,a+b)"
                return "LAMBDA(x,x+1)"
            if "array2" in p or idx == 1:
                return R["pos_small"]
            return R["num_small"]
        if fn in ("REDUCE", "SCAN"):
            if "initial" in p:
                return "0"
            if "array" in p:
                return R["num_small"]
            if "lambda" in p:
                return "LAMBDA(acc,v,acc+v)"
            return ["0", R["num_small"], "LAMBDA(acc,v,acc+v)"][min(idx, 2)]
        if fn == "MAKEARRAY":
            if "lambda" in p:
                return "LAMBDA(rw,cl,rw+cl)"
            return ["2", "2", "LAMBDA(rw,cl,rw+cl)"][min(idx, 2)]
        if fn == "LAMBDA":
            return "x" if idx == 0 else "x+1"
        if fn == "LET":
            return ["x", "5", "x*2"][min(idx, 2)]
        if fn == "CONVERT":
            return ["1", '"m"', '"ft"'][min(idx, 2)]
        if fn == "DATEDIF":
            return ["DATE(2024,1,1)", "DATE(2024,6,30)", '"D"'][min(idx, 2)]
        if fn == "TEXT":
            return ["1234.5", '"0.00"'][min(idx, 1)]
        if fn == "CELL":
            return ['"address"', "Data!$B$6"][min(idx, 1)]
        if fn == "INFO":
            return '"numfile"'
        if fn == "SUBTOTAL":
            return ["9", R["num"]][min(idx, 1)]
        if fn == "AGGREGATE":
            return ["9", "4", R["num"], "1"][min(idx, 3)]
        if fn == "VLOOKUP":
            return ['"IT"', R["table_data"], "3", "FALSE"][min(idx, 3)]
        if fn == "HLOOKUP":
            return ['"Q2"', R["h_table"], "2", "FALSE"][min(idx, 3)]
        if fn == "XLOOKUP":
            return ['"IT"', R["table_dept"], R["table_sales"], '"NF"', "0", "1"][min(idx, 5)]
        if fn in ("MATCH", "XMATCH"):
            return ["30", R["sorted_asc"], "0"][min(idx, 2)]
        if fn == "LOOKUP":
            return ["30", R["sorted_asc"], R["paired_y"]][min(idx, 2)]
        if fn == "INDEX":
            return [R["table_data"], "2", "3"][min(idx, 2)]
        if fn == "CHOOSE":
            return ["2", '"A"', '"B"'][min(idx, 2)]
        if fn == "SWITCH":
            return ["1", "1", '"one"', '"other"'][min(idx, 3)]
        if fn == "IFS":
            return ["TRUE", "1"][min(idx, 1)]
        if fn == "OFFSET":
            return ["Data!$D$2", "1", "0", "2", "1"][min(idx, 4)]
        if fn == "INDIRECT":
            return ['"Data!$D$2"', "TRUE"][min(idx, 1)]
        if fn in ("SUMIF", "AVERAGEIF"):
            return [R["num"], '">15"', R["num"]][min(idx, 2)]
        if fn == "COUNTIF":
            return [R["num"], '">15"'][min(idx, 1)]
        if fn in ("SUMIFS", "AVERAGEIFS", "MAXIFS", "MINIFS"):
            return [R["table_sales"], R["table_dept"], '"IT"'][min(idx, 2)]
        if fn == "COUNTIFS":
            return [R["table_dept"], '"IT"'][min(idx, 1)]
        if fn in ("MMULT",):
            return R["mat2_a"] if idx == 0 else R["mat2_b"]
        if fn in ("MINVERSE", "MDETERM"):
            return R["mat2_a"]
        if fn == "FILTER":
            return [R["num_small"], f"{R['num_small']}>15", '"NONE"'][min(idx, 2)]
        if fn == "SORTBY":
            return [R["num_small"], R["pos_small"], "1"][min(idx, 2)]
        if fn in ("TAKE", "DROP"):
            return [R["mat3"], "2", "2"][min(idx, 2)]
        if fn in ("CHOOSEROWS", "CHOOSECOLS"):
            return [R["mat3"], "1", "2"][min(idx, 2)]
        if fn == "EXPAND":
            return [R["mat2_a"], "3", "3", "0"][min(idx, 3)]
        if fn in ("WRAPROWS", "WRAPCOLS"):
            return ["SEQUENCE(1,6)" if fn == "WRAPROWS" else "SEQUENCE(6,1)", "2", '"-"'][min(idx, 2)]
        if fn in ("VSTACK", "HSTACK"):
            return R["mat2_a"] if idx == 0 else R["mat2_b"]
        if fn == "FREQUENCY":
            return R["num"] if idx == 0 else R["bins"]
        if fn == "PROB":
            return [R["paired_x"], R["probs"], "2", "5"][min(idx, 3)]
        if fn in ("XNPV", "XIRR"):
            if fn == "XNPV":
                return ["0.1", R["cashflows"], R["cf_dates"]][min(idx, 2)]
            return [R["cashflows"], R["cf_dates"], "0.1"][min(idx, 2)]
        if fn in ("IRR", "MIRR"):
            return [R["cashflows"], "0.1", "0.12"][min(idx, 2)]
        if fn == "FVSCHEDULE":
            return ["1000", R["rate_sched"]][min(idx, 1)]
        if fn in ("BIN2DEC", "BIN2HEX", "BIN2OCT"):
            return ['"1010"', "4"][min(idx, 1)]
        if fn in ("HEX2BIN", "HEX2DEC", "HEX2OCT"):
            return ['"1F"', "4"][min(idx, 1)]
        if fn in ("OCT2BIN", "OCT2DEC", "OCT2HEX"):
            return ['"17"', "4"][min(idx, 1)]
        if fn in ("TEXTBEFORE", "TEXTAFTER"):
            return ['"a-b-c"', '"-"', "1"][min(idx, 2)]
        if fn == "TEXTSPLIT":
            return ['"a,b;c,d"', '","', '";"'][min(idx, 2)]
        if fn == "TEXTJOIN":
            return ['","', "TRUE", R["text_keys"]][min(idx, 2)]
        if fn in ("REGEXTEST", "REGEXEXTRACT", "REGEXREPLACE"):
            return ['"abc123"', '"[0-9]+"', '"X"'][min(idx, 2)]
        if fn == "SUBSTITUTE":
            return ['"a-b-a"', '"a"', '"X"', "1"][min(idx, 3)]
        if fn in ("REPLACE", "REPLACEB"):
            return ['"abcdef"', "2", "2", '"XY"'][min(idx, 3)]
        if fn in ("FIND", "FINDB", "SEARCH", "SEARCHB"):
            return ['"b"', '"abc"', "1"][min(idx, 2)]
        if fn == "SERIESSUM":
            return ["2", "1", "2", "{1,2,3}"][min(idx, 3)]
        if fn == "ARABIC":
            return '"XLII"'
        if fn == "DECIMAL":
            return ['"FF"', "16"][min(idx, 1)]
        if fn == "BASE":
            return ["255", "16", "4"][min(idx, 2)]
        if fn in ("GETPIVOTDATA",):
            return ['"Sales"', "Data!$O$1"][min(idx, 1)]
        if fn in ("IMAGE", "DISPIMG"):
            return ['"invalid_local_img"', '"alt"'][min(idx, 1)]
        if fn == "HYPERLINK":
            return ['"https://example.com"', '"link"'][min(idx, 1)]
        if fn == "ISOMITTED":
            return "1"
        if fn == "ISFORMULA" or fn == "FORMULATEXT":
            return S["formula_cell"]
        if fn == "ERROR.TYPE":
            return S["err_div0"]
        if fn in ("BINOM.DIST", "BINOMDIST"):
            return ["3", "10", "0.5", "TRUE"][min(idx, 3)]
        if fn == "BINOM.DIST.RANGE":
            return ["10", "0.5", "3", "6"][min(idx, 3)]
        if fn in ("BINOM.INV", "CRITBINOM"):
            return ["10", "0.5", "0.75"][min(idx, 2)]
        if fn in ("HYPGEOM.DIST", "HYPGEOMDIST"):
            return ["1", "4", "8", "20", "TRUE"][min(idx, 4)]
        if fn in ("NEGBINOM.DIST", "NEGBINOMDIST"):
            return ["5", "3", "0.4", "TRUE"][min(idx, 3)]
        if fn in ("BETA.DIST", "BETADIST"):
            return ["0.4", "2", "5", "TRUE"][min(idx, 3)]
        if fn in ("BETA.INV", "BETAINV"):
            return ["0.5", "2", "5"][min(idx, 2)]
        if fn in ("WEIBULL", "WEIBULL.DIST"):
            return ["50", "2", "100", "TRUE"][min(idx, 3)]
        if fn in ("GAMMA.DIST", "GAMMADIST"):
            return ["5", "2", "2", "TRUE"][min(idx, 3)]
        if fn in ("GAMMA.INV", "GAMMAINV"):
            return ["0.5", "2", "2"][min(idx, 2)]
        if fn in ("EXPON.DIST", "EXPONDIST"):
            return ["0.5", "2", "TRUE"][min(idx, 2)]
        if fn in ("POISSON", "POISSON.DIST"):
            return ["2", "5", "TRUE"][min(idx, 2)]
        if fn in ("LOGNORM.DIST", "LOGNORMDIST"):
            return ["4", "1", "0.5", "TRUE"][min(idx, 3)]
        if fn in ("LOGNORM.INV", "LOGINV"):
            return ["0.5", "1", "0.5"][min(idx, 2)]
        if fn in ("T.TEST", "TTEST"):
            return [R["num_small"], R["pos_small"], "2", "1"][min(idx, 3)]
        if fn in ("F.TEST", "FTEST"):
            return R["num_small"] if idx == 0 else R["pos_small"]
        if fn in ("Z.TEST", "ZTEST"):
            return [R["pos_num"], "6"][min(idx, 1)]
        if fn in ("T.DIST", "T.DIST.2T", "T.DIST.RT", "TDIST"):
            if fn == "TDIST":
                return ["1.5", "10", "2"][min(idx, 2)]
            return ["1.5", "10", "TRUE"][min(idx, 2)]
        if fn in ("F.DIST", "F.DIST.RT", "FDIST"):
            return ["2", "5", "10", "TRUE"][min(idx, 3)]
        if fn in ("CHISQ.DIST", "CHISQ.DIST.RT", "CHIDIST"):
            return ["5", "3", "TRUE"][min(idx, 2)]
        if fn in ("CHISQ.INV", "CHISQ.INV.RT", "CHIINV", "T.INV", "T.INV.2T", "TINV"):
            return ["0.5", "5"][min(idx, 1)]
        if fn in ("F.INV", "F.INV.RT", "FINV"):
            return ["0.5", "5", "10"][min(idx, 2)]
        if fn in ("ODDFPRICE", "ODDFYIELD"):
            vals = ["DATE(2024,2,15)", "DATE(2028,11,15)", "DATE(2023,11,15)", "DATE(2024,5,15)", "0.07", "0.06" if fn == "ODDFPRICE" else "102", "100", "2", "0"]
            return vals[min(idx, len(vals) - 1)]
        if fn in ("ODDLPRICE", "ODDLYIELD"):
            vals = ["DATE(2028,8,15)", "DATE(2028,11,15)", "DATE(2028,5,15)", "0.04", "0.045" if fn == "ODDLPRICE" else "99.8", "100", "2", "0"]
            return vals[min(idx, len(vals) - 1)]
        if fn in ("AMORDEGRC", "AMORLINC"):
            vals = ["2400", "DATE(2024,8,19)", "DATE(2024,12,31)", "300", "1", "0.15", "1"]
            return vals[min(idx, len(vals) - 1)]
        if fn in ("CUMIPMT", "CUMPRINC"):
            vals = ["0.005", "12", "10000", "1", "6", "0"]
            return vals[min(idx, len(vals) - 1)]
        if fn in ("DB", "DDB", "VDB"):
            if fn == "VDB":
                return ["10000", "1000", "5", "0", "2", "2", "FALSE"][min(idx, 6)]
            return ["10000", "1000", "5", "2", "2"][min(idx, 4)]
        if fn in ("SLN", "SYD"):
            return ["10000", "1000", "5", "2"][min(idx, 3)]
        if fn in ("PMT", "PV", "FV", "NPER", "IPMT", "PPMT", "RATE"):
            m = {
                "rate": "0.05", "nper": "12", "pmt": "-900", "pv": "10000",
                "fv": "0", "type": "0", "per": "3", "guess": "0.1",
            }
            return m.get(p, "1")
        if fn in ("ACCRINT",):
            return ["DATE(2023,11,15)", "DATE(2024,5,15)", "DATE(2024,2,15)", "0.08", "1000", "2", "0"][min(idx, 6)]
        if fn in ("ACCRINTM",):
            return ["DATE(2023,11,15)", "DATE(2024,5,15)", "0.08", "1000", "0"][min(idx, 4)]
        if fn in ("PRICEMAT", "YIELDMAT"):
            return ["DATE(2024,2,15)", "DATE(2024,8,15)", "DATE(2023,11,15)", "0.06", "0.06" if fn == "PRICEMAT" else "99.9", "0"][min(idx, 5)]
        if fn in ("TBILLEQ", "TBILLPRICE", "TBILLYIELD"):
            return ["DATE(2024,3,31)", "DATE(2024,6,1)", "0.05" if fn != "TBILLYIELD" else "98.5"][min(idx, 2)]

        # Generic parameter-name heuristics
        if "inumber" in p:
            return '"3+4i"'
        if "lambda" in p:
            return "LAMBDA(x,x+1)"
        if "known_y" in p:
            return R["paired_y"]
        if "known_x" in p:
            return R["paired_x"]
        if "array" in p or "ref" in p or "range" in p or "vector" in p or "values" in p:
            if "2" in p:
                return R["pos_num"]
            return R["pos_num"]
        if "criteria" in p:
            return '">5"'
        if "prob" in p or p == "alpha":
            return "0.5"
        if "deg_freedom" in p or "trials" in p or "size" in p:
            return "10"
        if "mean" in p:
            return "5"
        if "standard_dev" in p or "sigma" in p:
            return "2"
        if "cumulative" in p or "logical" in p or "no_commas" in p or "by_col" in p or "a1" in p:
            return "TRUE"
        if "settlement" in p or "start_date" in p or "issue" in p:
            return "DATE(2024,2,15)"
        if "maturity" in p or "end_date" in p:
            return "DATE(2024,8,15)"
        if "serial" in p or "date" in p:
            return "45306"
        if "time_text" in p:
            return '"14:30:00"'
        if "date_text" in p:
            return '"2024-01-15"'
        if "text" in p or "delim" in p:
            return '"hello"'
        if "rate" in p or "yld" in p or "coupon" in p or "discount" in p:
            return "0.05"
        if "frequency" in p:
            return "2"
        if "basis" in p:
            return "0"
        if "redemption" in p or "par" in p or "pr" in p or "investment" in p:
            return "100"
        if "percent" in p or p == "k":
            return "0.5"
        if "quart" in p:
            return "2"
        if "order" in p or "mode" in p or "type" in p:
            return "1"
        if "significance" in p or "multiple" in p or "divisor" in p or "denominator" in p:
            return "2"
        if "year" in p:
            return "2024"
        if "month" in p:
            return "6"
        if "day" in p:
            return "15"
        if "hour" in p:
            return "12"
        if "minute" in p or "second" in p:
            return "30"
        if "number_chosen" in p:
            return "2"
        if "number" in p or p in ("x", "y", "z", "n", "m", "angle"):
            if fn in ("ASIN", "ACOS", "ATANH", "FISHER"):
                return "0.5"
            if fn in ("ACOSH", "ACOTH"):
                return "2"
            return "4"
        return "2"

    def gen_universal_500_poison_sweep(self) -> None:
        S = self.S
        # Core poison set injected into argument positions of EVERY single function
        poison_values = [
            ("blank", S["blank"]),
            ("empty_str", S["empty_str"]),
            ("zero", S["zero"]),
            ("neg_one", S["neg_one"]),
            ("num_str", S["num_str_5"]),
            ("text", S["text_abc"]),
            ("bool_true", S["bool_true"]),
            ("bool_false", S["bool_false"]),
            ("err_div0", S["err_div0"]),
            ("err_na", S["err_na"]),
        ]

        for entry in self.catalog:
            fn = entry["name"]
            params = entry["params"]

            # Zero-arg functions (PI, TRUE, FALSE, NA, RAND, NOW, TODAY)
            if not params:
                self.add(fn, f"={fn}()", tags=["sweep", "baseline"])
                continue

            # Special-syntax LAMBDA / ISOMITTED / CELL / INFO / GETPIVOTDATA / IMAGE / DISPIMG
            if fn == "LAMBDA":
                for p_lbl, p_ref in poison_values[:6]:
                    self.add(fn, f"=LAMBDA(x,x+1)({p_ref})", tags=["sweep", f"poison_{p_lbl}"])
                continue
            if fn == "ISOMITTED":
                self.add(fn, "=LAMBDA(x,ISOMITTED(x))()", tags=["sweep", "baseline"])
                for p_lbl, p_ref in poison_values[:6]:
                    self.add(fn, f"=LAMBDA(x,ISOMITTED(x))({p_ref})", tags=["sweep", f"poison_{p_lbl}"])
                continue
            if fn == "LET":
                for p_lbl, p_ref in poison_values:
                    self.add(fn, f"=LET(x,{p_ref},x)", tags=["sweep", f"poison_{p_lbl}"])
                continue
            if fn in ("ROW", "COLUMN"):
                self.add(fn, f"={fn}(Data!$C$5)", tags=["sweep", "baseline"])
                self.add(fn, f"={fn}()", sheet="Eval", cell="D6", isolated=True, tags=["sweep", "position"])
                continue
            if fn in ("CELL", "INFO"):
                if fn == "CELL":
                    for it in ['"row"', '"col"', '"type"', '"contents"', '"address"']:
                        self.add(fn, f"=CELL({it},Data!$B$8)", sheet="Eval", cell="A1", isolated=True, tags=["sweep", "volatile"])
                else:
                    self.add(fn, '=INFO("numfile")', sheet="Eval", cell="A1", isolated=True, tags=["sweep", "volatile"])
                continue
            if fn in ("RANDARRAY",):
                self.add(fn, "=RANDARRAY(2,2,1,10,TRUE)", is_array=True, tags=["sweep", "volatile"])
                self.add(fn, "=RANDARRAY(0,2)", is_array=True, tags=["sweep", "volatile", "error"])
                continue
            if fn == "RANDBETWEEN":
                self.add(fn, "=RANDBETWEEN(1,10)", tags=["sweep", "volatile"])
                self.add(fn, "=RANDBETWEEN(10,1)", tags=["sweep", "volatile", "error"])
                self.add(fn, f"=RANDBETWEEN({S['err_div0']},10)", tags=["sweep", "volatile", "poison"])
                continue

            plan = resolve_sweep_param_plan(entry)
            baseline_slots = plan["baseline_slots"]
            base_args = [
                self._default_arg_for_param(
                    fn,
                    slot["name"],
                    i,
                    total_args=len(baseline_slots),
                )
                for i, slot in enumerate(baseline_slots)
            ]

            def emit_validated_sweep(expr: str, tags_list: List[str]) -> None:
                err = validate_sweep_call(entry, expr)
                if err is not None:
                    raise ValueError(f"Invalid sweep formula generated for {fn}: {err}")
                self.add(fn, expr, tags=tags_list)

            # 1) Required baseline call (preserves leading optional prefix + trailing required callbacks)
            emit_validated_sweep(f"={fn}({','.join(base_args)})", ["sweep", "baseline"])

            # 1b) For leading-optional-prefix functions (e.g. REDUCE/SCAN), also test omitted leading slot
            if plan["omitted_prefix_slots"]:
                omitted_args = list(base_args)
                omitted_args[0] = ""
                emit_validated_sweep(
                    f"={fn}({','.join(omitted_args)})",
                    ["sweep", "omitted_optional_prefix"],
                )

            # 2) Also test with first optional arg if available (skip paired variadics like IFS/GETPIVOTDATA)
            if plan["optional_slots"]:
                opt_slots = plan["optional_slots"]
                opt_args = [
                    self._default_arg_for_param(
                        fn,
                        slot["name"],
                        i,
                        total_args=len(opt_slots),
                    )
                    for i, slot in enumerate(opt_slots)
                ]
                emit_validated_sweep(f"={fn}({','.join(opt_args)})", ["sweep", "with_optional"])

            # 3) Single-argument poison injection across non-callback argument positions!
            # Inject full 10-poison set into first injectable slot (arg 0), and key subset into later slots
            for arg_idx in plan["injectable_indices"]:
                chosen_poisons = poison_values if arg_idx == 0 else poison_values[:5]
                for p_lbl, p_ref in chosen_poisons:
                    mut = list(base_args)
                    mut[arg_idx] = p_ref
                    emit_validated_sweep(
                        f"={fn}({','.join(mut)})",
                        ["sweep", f"arg{arg_idx}", f"poison_{p_lbl}"],
                    )

    def build_all(self) -> List[Dict[str, Any]]:
        self.gen_operators_and_coercion()
        self.gen_rounding_and_math_suite()
        self.gen_lookup_and_ref_suite()
        self.gen_conditional_and_agg_suite()
        self.gen_text_suite()
        self.gen_date_time_suite()
        self.gen_financial_suite()
        self.gen_dynamic_array_and_functional_suite()
        self.gen_stats_eng_db_logic_suite()
        self.gen_universal_500_poison_sweep()
        return self.cases


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parents[2],
        help="Path to worktree repo root containing crates/core/src/formula/fncat.rs",
    )
    p.add_argument("--out-dir", type=Path, required=True, help="Output directory for fixture.xlsx and cases.jsonl")
    args = p.parse_args()

    out_dir: Path = args.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)
    fixture_xlsx = out_dir / "fixture.xlsx"
    fixture_map_path = out_dir / "fixture_map.json"
    cases_path = out_dir / "cases.jsonl"
    stats_path = out_dir / "matrix_stats.json"

    fmap = build_fixture(fixture_xlsx, fixture_map_path)
    catalog = parse_fncat_catalog(args.repo_root)
    builder = MatrixBuilder(fmap, catalog)
    cases = builder.build_all()
    write_jsonl(cases_path, cases)

    covered_fns = {c["function"] for c in cases}
    catalog_names = {e["name"] for e in catalog}
    missing_fns = sorted(catalog_names - covered_fns)

    stats = {
        "total_cases": len(cases),
        "catalog_functions": len(catalog_names),
        "covered_catalog_functions": len(catalog_names & covered_fns),
        "missing_catalog_functions": missing_fns,
        "scalar_cases": sum(1 for c in cases if not c["is_array"] and not c["isolated"]),
        "array_cases": sum(1 for c in cases if c["is_array"] and not c["isolated"]),
        "isolated_cases": sum(1 for c in cases if c["isolated"]),
        "volatile_cases": sum(1 for c in cases if c["volatile"]),
        "locale_sensitive_cases": sum(1 for c in cases if "locale_sensitive" in c["tags"]),
    }
    write_json(stats_path, stats)
    print(
        f"[gen_matrix] Generated {stats['total_cases']} cases covering "
        f"{stats['covered_catalog_functions']}/{stats['catalog_functions']} catalog functions "
        f"(scalar={stats['scalar_cases']}, array={stats['array_cases']}, isolated={stats['isolated_cases']}, "
        f"volatile={stats['volatile_cases']}). Missing: {len(missing_fns)}"
    )


if __name__ == "__main__":
    main()
