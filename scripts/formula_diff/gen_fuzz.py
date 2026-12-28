#!/usr/bin/env python3
"""Grammar-driven reproducible random Excel formula Fuzzer (`--seed`, 2,000+ cases).

Generates multi-level nested AST formulas combining:
  - Arithmetic, rounding, unary ops & type coercion
  - Conditional logic & error trapping (IF / IFS / SWITCH / IFERROR / IFNA / AND / OR / XOR)
  - Lookups & indexing (VLOOKUP / XLOOKUP / INDEX / MATCH / XMATCH / CHOOSE)
  - Text manipulation & coercion (LEFT / RIGHT / MID / SUBSTITUTE / TEXTJOIN / TEXT / VALUE / LEN / FIND / SEARCH)
  - Date & time arithmetic (DATE / EDATE / EOMONTH / DATEDIF / YEARFRAC / YEAR / MONTH / DAY / WEEKDAY)
  - Conditional aggregation & SUMPRODUCT (SUM / AVERAGE / COUNT / SUMIFS / COUNTIFS / AVERAGEIFS / MAXIFS / SUBTOTAL)
  - Array broadcasting, implicit intersection `@`, LET / LAMBDA / MAP / REDUCE / SCAN / BYROW / BYCOL / FILTER / SORT / UNIQUE / TAKE / DROP / VSTACK / HSTACK

Guarantees balanced valid syntax, controlled output sizes, and deterministic reproducibility.
"""
from __future__ import annotations

import argparse
import json
import random
from pathlib import Path
from typing import Any, Dict, List, Set, Tuple

from fixture_builder import stage_fixture
from output_paths import staged_files
from schema import (
    DYNAMIC_ARRAY_FUNCTIONS,
    LOCALE_SENSITIVE_FUNCTIONS,
    VOLATILE_FUNCTIONS,
    ensure_leading_eq,
    extract_functions,
    read_json,
    tol_class_for_functions,
    write_json,
    write_jsonl,
)


class FormulaFuzzer:
    def __init__(self, fmap: Dict[str, Any], seed: int = 20261206) -> None:
        self.fmap = fmap
        self.S = fmap["scalars"]
        self.R = fmap["ranges"]
        self.rng = random.Random(seed)
        self.seed = seed

        self.num_refs = [
            self.S["zero"], self.S["neg_zero"], self.S["one"], self.S["neg_one"],
            self.S["pos_int"], self.S["neg_int"], self.S["pos_float"], self.S["neg_float"],
            self.S["half"], self.S["neg_half"], self.S["blank"], self.S["num_str_5"],
            self.S["bool_true"], self.S["bool_false"],
        ]
        self.poison_refs = [
            self.S["blank"], self.S["empty_str"], self.S["zero"], self.S["neg_zero"],
            self.S["one"], self.S["neg_one"], self.S["num_str_5"], self.S["text_abc"],
            self.S["bool_true"], self.S["bool_false"], self.S["err_div0"], self.S["err_na"],
            self.S["err_value"], self.S["text_cjk"],
        ]
        self.text_refs = [
            self.S["empty_str"], self.S["text_abc"], self.S["text_ABC"], self.S["text_hello"],
            self.S["text_cjk"], self.S["text_fin"], self.S["text_spaces"], self.S["num_str_5"],
            self.S["csv_text"], self.S["blank"],
        ]
        self.date_refs = [
            self.S["date_1900_01_01"], self.S["date_1900_02_28"], self.S["date_1900_02_29"],
            self.S["date_1900_03_01"], self.S["date_2024_01_15"], self.S["date_2024_02_29"],
            self.S["date_2024_06_30"], self.S["date_2025_01_01"],
        ]
        self.num_ranges = [
            self.R["num"], self.R["num_small"], self.R["pos_num"], self.R["pos_small"],
            self.R["mixed"], self.R["sorted_asc"], self.R["sorted_desc"], self.R["paired_y"],
            self.R["table_sales"], self.R["table_cost"], self.R["hidden_vals"],
        ]

    # ------------------------------------------------------------------
    # Typed AST generators (num, bool, text, date, array)
    # ------------------------------------------------------------------
    def gen_num(self, depth: int) -> str:
        if depth <= 0 or self.rng.random() < 0.25:
            choice = self.rng.randint(0, 4)
            if choice == 0:
                return str(self.rng.choice([-10, -2.5, -1, -0.5, 0, 0.5, 1, 2, 3, 5, 10, 42, 100]))
            if choice == 1:
                return self.rng.choice(self.num_refs)
            if choice == 2:
                return self.rng.choice(self.poison_refs)
            if choice == 3:
                rg = self.rng.choice(self.num_ranges)
                fn = self.rng.choice(["SUM", "AVERAGE", "MAX", "MIN", "COUNT", "COUNTA", "MEDIAN", "STDEV.S", "PRODUCT"])
                return f"{fn}({rg})"
            return f"LEN({self.gen_text(0)})"

        kind = self.rng.choice([
            "binop", "unary", "round", "math", "agg_cond", "lookup_num",
            "if_num", "iferror_num", "date_part", "text_to_num", "sumproduct",
            "let_num", "reduce_num", "subtotal", "intersect", "info_num",
        ])

        if kind == "binop":
            op = self.rng.choice(["+", "-", "*", "/", "^"])
            a = self.gen_num(depth - 1)
            b = self.gen_num(depth - 1) if op != "^" else str(self.rng.choice([-1, 0, 0.5, 1, 2, 3]))
            return f"({a}{op}{b})"

        if kind == "unary":
            u = self.rng.choice(["-", "--", "+"])
            return f"({u}{self.gen_num(depth - 1)})"

        if kind == "round":
            fn = self.rng.choice(["ROUND", "ROUNDUP", "ROUNDDOWN", "TRUNC", "MROUND", "CEILING.MATH", "FLOOR.MATH", "MOD", "QUOTIENT"])
            a = self.gen_num(depth - 1)
            if fn in ("MOD", "QUOTIENT", "MROUND", "CEILING.MATH", "FLOOR.MATH"):
                b = self.rng.choice(["0.5", "2", "3", "-2", "0", self.gen_num(0)])
            else:
                b = self.rng.choice(["-1", "0", "1", "2"])
            return f"{fn}({a},{b})"

        if kind == "math":
            fn = self.rng.choice(["ABS", "SIGN", "INT", "EVEN", "ODD", "SQRT", "LN", "LOG10", "SIN", "COS"])
            return f"{fn}({self.gen_num(depth - 1)})"

        if kind == "agg_cond":
            sub = self.rng.choice(["SUMIF", "COUNTIF", "AVERAGEIF", "SUMIFS", "COUNTIFS", "MAXIFS", "MINIFS"])
            dept = self.rng.choice(['"IT"', '"Sales"', '"HR"', '"Finance"', '"S*"', '"<>HR"'])
            reg = self.rng.choice(['"North"', '"South"', '"East"', '"<>East"'])
            if sub == "COUNTIF":
                cr = self.rng.choice(['">15"', '"<=20"', '"<>0"', '""', '"*"', dept])
                rg = self.R["table_dept"] if cr == dept else self.rng.choice([self.R["num"], self.R["mixed"]])
                return f"COUNTIF({rg},{cr})"
            if sub in ("SUMIF", "AVERAGEIF"):
                return f"{sub}({self.R['table_dept']},{dept},{self.R['table_sales']})"
            if sub == "COUNTIFS":
                return f"COUNTIFS({self.R['table_dept']},{dept},{self.R['table_region']},{reg})"
            return f"{sub}({self.R['table_sales']},{self.R['table_dept']},{dept},{self.R['table_region']},{reg})"

        if kind == "lookup_num":
            sub = self.rng.choice(["VLOOKUP", "XLOOKUP", "INDEX_MATCH", "XMATCH", "CHOOSE"])
            if sub == "VLOOKUP":
                k = self.rng.choice(['"IT"', '"Sales"', '"HR"', '"Missing"', '"S*"'])
                col = self.rng.choice(["3", "4"])
                return f"VLOOKUP({k},{self.R['table_data']},{col},FALSE)"
            if sub == "XLOOKUP":
                k = self.rng.choice(['"IT"', '"Sales"', '"Missing"', '"F*"'])
                mm = self.rng.choice(["0", "2"])
                sm = self.rng.choice(["1", "-1"])
                return f"XLOOKUP({k},{self.R['table_dept']},{self.R['table_sales']},{self.gen_num(depth - 1)},{mm},{sm})"
            if sub == "INDEX_MATCH":
                k = self.rng.choice(["20", "35", "50", "100", "5"])
                mt = self.rng.choice(["0", "1"])
                return f"INDEX({self.R['paired_y']},MATCH({k},{self.R['sorted_asc']},{mt}))"
            if sub == "XMATCH":
                k = self.rng.choice(["25", "50", "100", "5"])
                mm = self.rng.choice(["-1", "0", "1"])
                return f"XMATCH({k},{self.R['sorted_asc']},{mm})"
            idx = self.rng.choice(["1", "2", "3", "MOD(ABS(INT(" + self.gen_num(0) + ")),3)+1"])
            return f"CHOOSE({idx},{self.gen_num(depth - 1)},{self.gen_num(depth - 1)},{self.gen_num(depth - 1)})"

        if kind == "if_num":
            if self.rng.random() < 0.7:
                return f"IF({self.gen_bool(depth - 1)},{self.gen_num(depth - 1)},{self.gen_num(depth - 1)})"
            return f"IFS({self.gen_bool(depth - 1)},{self.gen_num(depth - 1)},{self.gen_bool(depth - 1)},{self.gen_num(depth - 1)},TRUE,{self.gen_num(0)})"

        if kind == "iferror_num":
            fn = self.rng.choice(["IFERROR", "IFNA"])
            return f"{fn}({self.gen_num(depth - 1)},{self.gen_num(depth - 1)})"

        if kind == "date_part":
            d = self.gen_date(depth - 1)
            fn = self.rng.choice(["YEAR", "MONTH", "DAY", "WEEKDAY", "WEEKNUM", "ISOWEEKNUM"])
            return f"{fn}({d})"

        if kind == "text_to_num":
            sub = self.rng.choice(["LEN", "FIND", "SEARCH", "VALUE", "CODE", "UNICODE"])
            if sub in ("FIND", "SEARCH"):
                needle = self.rng.choice(['"a"', '"e"', '"-"', '"中文"', '""', '"z"'])
                return f"{sub}({needle},{self.gen_text(depth - 1)})"
            if sub == "VALUE":
                return f"VALUE({self.rng.choice([self.S['num_str_5'], self.S['num_str_neg'], self.S['num_str_comma'], '\"12.5\"', self.gen_text(0)])})"
            return f"{sub}({self.gen_text(depth - 1)})"

        if kind == "sumproduct":
            op = self.rng.choice([">", "<=", "<>"])
            thresh = self.rng.choice(["1000", "1500", "2000"])
            return f"SUMPRODUCT(--({self.R['table_sales']}{op}{thresh}),{self.R['table_cost']})"

        if kind == "let_num":
            e1 = self.gen_num(depth - 1)
            e2 = self.gen_num(depth - 1)
            op = self.rng.choice(["+", "-", "*"])
            return f"LET(a,{e1},b,{e2},IFERROR(a{op}b,a))"

        if kind == "reduce_num":
            rg = self.rng.choice([self.R["num_small"], self.R["pos_small"], "SEQUENCE(4)"])
            op = self.rng.choice(["acc+v", "acc+v*2", "MAX(acc,v)"])
            return f"REDUCE(0,{rg},LAMBDA(acc,v,{op}))"

        if kind == "subtotal":
            code = self.rng.choice(["1", "2", "3", "4", "5", "9", "101", "103", "104", "105", "109"])
            return f"SUBTOTAL({code},{self.R['hidden_vals']})"

        if kind == "intersect":
            return f"(@{self.rng.choice([self.R['num_small'], 'SEQUENCE(3,1)', '{10,20,30}'])}+1)"

        # info_num
        return f"N({self.gen_bool(depth - 1)})"

    def gen_bool(self, depth: int) -> str:
        if depth <= 0 or self.rng.random() < 0.25:
            choice = self.rng.randint(0, 3)
            if choice == 0:
                return self.rng.choice(["TRUE", "FALSE", self.S["bool_true"], self.S["bool_false"]])
            if choice == 1:
                fn = self.rng.choice(["ISBLANK", "ISNUMBER", "ISTEXT", "ISLOGICAL", "ISERROR", "ISERR", "ISNA", "ISNONTEXT"])
                return f"{fn}({self.rng.choice(self.poison_refs)})"
            if choice == 2:
                op = self.rng.choice(["=", "<>", "<", "<=", ">", ">="])
                return f"({self.gen_num(0)}{op}{self.gen_num(0)})"
            return f"EXACT({self.gen_text(0)},{self.gen_text(0)})"

        kind = self.rng.choice(["cmp_num", "cmp_text", "and_or", "not", "is_check"])
        if kind == "cmp_num":
            op = self.rng.choice(["=", "<>", "<", "<=", ">", ">="])
            return f"({self.gen_num(depth - 1)}{op}{self.gen_num(depth - 1)})"
        if kind == "cmp_text":
            op = self.rng.choice(["=", "<>", "<", ">"])
            return f"({self.gen_text(depth - 1)}{op}{self.gen_text(depth - 1)})"
        if kind == "and_or":
            fn = self.rng.choice(["AND", "OR", "XOR"])
            return f"{fn}({self.gen_bool(depth - 1)},{self.gen_bool(depth - 1)})"
        if kind == "not":
            return f"NOT({self.gen_bool(depth - 1)})"
        fn = self.rng.choice(["ISERROR", "ISNA", "ISNUMBER", "ISTEXT", "ISBLANK"])
        return f"{fn}({self.gen_num(depth - 1)})"

    def gen_text(self, depth: int) -> str:
        if depth <= 0 or self.rng.random() < 0.25:
            return self.rng.choice([
                '""', '"abc"', '"ABC"', '"Hello-World"', '"中文测试"', '"2025-Q1"', '"  hi  "',
                *self.text_refs,
            ])
        kind = self.rng.choice([
            "concat", "slice", "case", "subst", "text_fmt", "textjoin",
            "if_text", "textbefore_after", "rept", "lookup_text",
        ])
        if kind == "concat":
            return f"({self.gen_text(depth - 1)}&{self.rng.choice(['\"-\"', '\"_\"', '\"\"'])}&{self.gen_text(depth - 1)})"
        if kind == "slice":
            fn = self.rng.choice(["LEFT", "RIGHT", "MID"])
            t = self.gen_text(depth - 1)
            if fn == "MID":
                return f"MID({t},{self.rng.choice(['1','2','3'])},{self.rng.choice(['0','2','4'])})"
            return f"{fn}({t},{self.rng.choice(['0','1','2','4'])})"
        if kind == "case":
            fn = self.rng.choice(["LOWER", "UPPER", "PROPER", "TRIM", "CLEAN", "T"])
            return f"{fn}({self.gen_text(depth - 1)})"
        if kind == "subst":
            if self.rng.random() < 0.5:
                return f'SUBSTITUTE({self.gen_text(depth - 1)},"-","_")'
            return f'REPLACE({self.gen_text(depth - 1)},1,2,"XY")'
        if kind == "text_fmt":
            fmt = self.rng.choice(['"0.00"', '"#,##0"', '"0%"', '"yyyy-mm-dd"'])
            return f"TEXT({self.gen_num(depth - 1)},{fmt})"
        if kind == "textjoin":
            ign = self.rng.choice(["TRUE", "FALSE"])
            return f'TEXTJOIN(",",{ign},{self.gen_text(depth - 1)},{self.S["blank"]},{self.S["empty_str"]},{self.gen_text(0)})'
        if kind == "if_text":
            return f"IF({self.gen_bool(depth - 1)},{self.gen_text(depth - 1)},{self.gen_text(depth - 1)})"
        if kind == "textbefore_after":
            fn = self.rng.choice(["TEXTBEFORE", "TEXTAFTER"])
            return f'{fn}({self.gen_text(depth - 1)},"-",1,0,1,"NF")'
        if kind == "rept":
            return f"REPT({self.rng.choice(['\"a\"','\"中\"','\"\"'])},{self.rng.choice(['0','1','2','3'])})"
        return f"XLOOKUP({self.rng.choice(['\"IT\"','\"HR\"','\"Miss\"'])},{self.R['table_dept']},{self.R['table_region']},\"NONE\")"

    def gen_date(self, depth: int) -> str:
        if depth <= 0 or self.rng.random() < 0.3:
            if self.rng.random() < 0.5:
                return self.rng.choice(self.date_refs)
            y = self.rng.choice([1900, 2023, 2024, 2025])
            m = self.rng.choice([1, 2, 3, 6, 12, 0, 13])
            d = self.rng.choice([1, 15, 28, 29, 31, 0])
            return f"DATE({y},{m},{d})"
        kind = self.rng.choice(["edate", "eomonth", "workday", "add_days"])
        base = self.gen_date(depth - 1)
        if kind == "edate":
            return f"EDATE({base},{self.rng.choice([-12, -1, 0, 1, 2, 6])})"
        if kind == "eomonth":
            return f"EOMONTH({base},{self.rng.choice([-1, 0, 1, 3])})"
        if kind == "workday":
            return f"WORKDAY({base},{self.rng.choice([-5, 0, 5, 10])},{self.R['holidays']})"
        return f"({base}+{self.rng.choice([-30, -1, 0, 1, 31])})"

    def gen_array_expr(self, depth: int) -> str:
        kind = self.rng.choice([
            "broadcast", "filter_sort", "unique_sort", "take_drop", "stack",
            "map_seq", "scan_seq", "byrow_col", "makearray", "tocol_row",
            "wrap", "transpose_mmult", "let_array", "if_array", "textsplit",
        ])
        if kind == "broadcast":
            op = self.rng.choice(["+", "-", "*", ">"])
            a = self.rng.choice(["SEQUENCE(3,1)", "SEQUENCE(2,3)", "{1,2,3}", self.R["num_small"]])
            b = self.rng.choice(["{10,20}", "{1;2;3}", "10", self.R["pos_small"]])
            return f"({a}{op}{b})"
        if kind == "filter_sort":
            thresh = self.rng.choice(["900", "1500", "2200", "9999"])
            order = self.rng.choice(["1", "-1"])
            return f'SORT(FILTER({self.R["table_data"]},{self.R["table_sales"]}>{thresh},"EMPTY"),3,{order})'
        if kind == "unique_sort":
            return f"SORT(UNIQUE({self.rng.choice([self.R['table_dept'], self.R['text_keys']])}))"
        if kind == "take_drop":
            r1 = self.rng.choice(["2", "3", "-2", "-3"])
            c1 = self.rng.choice(["1", "2", "-1", "-2"])
            return f"TAKE(DROP({self.R['table_data']},{r1}),{c1},2)"
        if kind == "stack":
            fn = self.rng.choice(["VSTACK", "HSTACK"])
            return f"{fn}({self.R['mat2_a']},{self.R['mat2_b']})"
        if kind == "map_seq":
            r = self.rng.choice(["2", "3"])
            c = self.rng.choice(["2", "3"])
            body = self.rng.choice(["x*x+1", "IF(MOD(x,2)=0,x*10,-x)", "ROUND(SQRT(x),2)"])
            return f"MAP(SEQUENCE({r},{c}),LAMBDA(x,{body}))"
        if kind == "scan_seq":
            rg = self.rng.choice([self.R["num_small"], self.R["pos_small"], "SEQUENCE(4,1)"])
            return f"SCAN(0,{rg},LAMBDA(a,v,a+v))"
        if kind == "byrow_col":
            fn = self.rng.choice(["BYROW", "BYCOL"])
            agg = self.rng.choice(["SUM", "AVERAGE", "MAX", "MIN"])
            return f"{fn}({self.R['mat3']},LAMBDA(v,{agg}(v)))"
        if kind == "makearray":
            r = self.rng.choice(["2", "3", "4"])
            c = self.rng.choice(["2", "3"])
            return f"MAKEARRAY({r},{c},LAMBDA(rw,cl,rw*10+cl))"
        if kind == "tocol_row":
            fn = self.rng.choice(["TOCOL", "TOROW"])
            ign = self.rng.choice(["0", "1", "2", "3"])
            sc = self.rng.choice(["FALSE", "TRUE"])
            return f"{fn}({self.rng.choice([self.R['mat2_a'], self.R['mixed'], self.R['with_err']])},{ign},{sc})"
        if kind == "wrap":
            fn = self.rng.choice(["WRAPROWS", "WRAPCOLS"])
            return f'{fn}(SEQUENCE(1,7),3,"-")'
        if kind == "transpose_mmult":
            return f"TRANSPOSE(MMULT({self.R['mat2_a']},{self.R['mat2_b']}))"
        if kind == "let_array":
            return f"LET(x,SEQUENCE(3,2),y,x*2,IF(MOD(x,2)=0,y,x+10))"
        if kind == "if_array":
            return f"IF({self.R['num_small']}>20,{self.R['num_small']}*2,{self.R['pos_small']})"
        return 'TEXTSPLIT("a,b;c,d;e,f",",",";")'

    def generate(self, count: int) -> List[Dict[str, Any]]:
        cases: List[Dict[str, Any]] = []
        seen: Set[str] = set()
        attempts = 0
        max_attempts = count * 15

        while len(cases) < count and attempts < max_attempts:
            attempts += 1
            roll = self.rng.random()
            depth = self.rng.choice([2, 2, 3, 3, 4])

            if roll < 0.42:
                expr = self.gen_num(depth)
                is_arr = False
                flavor = "num_nest"
            elif roll < 0.58:
                expr = self.gen_bool(depth)
                is_arr = False
                flavor = "bool_nest"
            elif roll < 0.74:
                expr = self.gen_text(depth)
                is_arr = False
                flavor = "text_nest"
            elif roll < 0.84:
                d1 = self.gen_date(depth - 1)
                d2 = self.gen_date(depth - 1)
                sub = self.rng.choice(["DATEDIF", "YEARFRAC", "DAYS", "DAYS360", "NETWORKDAYS", "DIRECT"])
                if sub == "DATEDIF":
                    u = self.rng.choice(['"Y"', '"M"', '"D"', '"YM"', '"MD"', '"YD"'])
                    expr = f"DATEDIF({d1},{d2},{u})"
                elif sub == "YEARFRAC":
                    expr = f"YEARFRAC({d1},{d2},{self.rng.choice(['0','1','2','3','4'])})"
                elif sub == "DAYS":
                    expr = f"DAYS({d2},{d1})"
                elif sub == "DAYS360":
                    expr = f"DAYS360({d1},{d2},{self.rng.choice(['FALSE','TRUE'])})"
                elif sub == "NETWORKDAYS":
                    expr = f"NETWORKDAYS({d1},{d2},{self.R['holidays']})"
                else:
                    expr = d1
                is_arr = False
                flavor = "date_nest"
            else:
                expr = self.gen_array_expr(depth)
                # 40% wrap array in aggregation (scalar), 60% keep as dynamic array spill!
                if self.rng.random() < 0.40:
                    wrap = self.rng.choice(["SUM", "COUNTA", "MAX", "MIN", "ROWS", "COLUMNS"])
                    expr = f"{wrap}({expr})"
                    is_arr = False
                    flavor = "array_agg"
                else:
                    is_arr = True
                    flavor = "array_spill"

            formula = ensure_leading_eq(expr)
            if len(formula) > 260 or formula in seen:
                continue
            seen.add(formula)

            funcs = extract_functions(formula)
            primary_fn = funcs[0] if funcs else "EXPR"
            volatile = any(fn in VOLATILE_FUNCTIONS for fn in funcs)
            if not is_arr:
                # Guard: if top-level is a dynamic array function, mark is_array=True
                if primary_fn in DYNAMIC_ARRAY_FUNCTIONS:
                    is_arr = True

            tags = ["fuzz", flavor, f"depth_{depth}"]
            if any(fn in LOCALE_SENSITIVE_FUNCTIONS for fn in funcs):
                tags.append("locale_sensitive")
            if is_arr:
                tags.append("dynamic_array")

            cid = f"FUZZ-{len(cases) + 1:05d}"
            cases.append(
                {
                    "id": cid,
                    "category": "fuzz",
                    "function": primary_fn,
                    "functions": funcs if funcs else [primary_fn],
                    "formula": formula,
                    "is_array": bool(is_arr),
                    "max_rows": 16 if is_arr else 1,
                    "max_cols": 10 if is_arr else 1,
                    "sheet": "Eval",
                    "cell": "A1",
                    "isolated": False,
                    "volatile": bool(volatile),
                    "tol_class": tol_class_for_functions(funcs),
                    "tags": tags,
                    "setup": None,
                }
            )
        return cases


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--out-dir", type=Path, required=True, help="Output directory")
    p.add_argument("--fixture", type=Path, default=None, help="Read-only existing workbook; requires --fixture-map")
    p.add_argument("--fixture-map", type=Path, default=None, help="Existing fixture_map.json")
    p.add_argument("--count", type=int, default=2200, help="Number of fuzz cases to generate (default 2200)")
    p.add_argument("--seed", type=int, default=20261206, help="Random seed for reproducibility")
    args = p.parse_args()

    try:
        stats = generate_files(args)
    except (KeyError, ValueError, OSError) as exc:
        p.error(str(exc))
    print(
        f"[gen_fuzz] Generated {stats['total_cases']} fuzz cases (seed={args.seed}, "
        f"scalar={stats['scalar_cases']}, array={stats['array_cases']}, "
        f"unique_funcs={stats['unique_functions_used']})."
    )


def generate_files(args: argparse.Namespace) -> dict:
    if args.count < 0:
        raise ValueError("--count must be nonnegative")
    if args.fixture and (not args.fixture.is_file() or not args.fixture_map):
        raise ValueError("--fixture must be an existing workbook with a matching --fixture-map")
    out_dir = args.out_dir
    fixture = args.fixture or out_dir / "fixture.xlsx"
    mapping = args.fixture_map or out_dir / "fixture_map.json"
    cases_path, stats_path = out_dir / "cases.jsonl", out_dir / "fuzz_stats.json"
    inputs, outputs = [], [cases_path, stats_path]
    create = not args.fixture_map and not fixture.exists() and not mapping.exists()
    if create:
        outputs = [fixture, mapping, *outputs]
    else:
        if not mapping.is_file() or (not args.fixture_map and not fixture.is_file()):
            raise ValueError(f"Existing fixtures require a paired workbook and --fixture-map ({mapping})")
        inputs = [fixture, mapping]

    with staged_files(inputs, outputs, create_only=(fixture, mapping) if create else ()) as files:
        if create:
            fmap = stage_fixture(files, fixture, mapping)
        else:
            fmap = read_json(mapping)
            if not isinstance(fmap, dict):
                raise ValueError(f"Expected an object in fixture map: {mapping}")
            # Map-only invocations can still name a workbook that aliases cases or stats.
            if fmap.get("workbook"):
                reference = Path(fmap["workbook"])
                files.protect_input(reference if reference.exists() else mapping.parent / reference)
        cases = FormulaFuzzer(fmap, seed=args.seed).generate(args.count)
        if len(cases) != args.count:
            raise ValueError(f"Requested {args.count} cases but generated {len(cases)}")
        write_jsonl(files.stages[cases_path], cases)
        files.record(cases_path, allow_empty=args.count == 0)
        with files.stages[cases_path].open(encoding="utf-8") as rows:
            if any(json.loads(row) != case for row, case in zip(rows, cases, strict=True)):
                raise ValueError(f"生成的用例与本轮内容不符：{cases_path}")
        unique_fns = sorted({fn for c in cases for fn in c["functions"]})
        stats = {
            "seed": args.seed,
            "total_cases": len(cases),
            "scalar_cases": sum(1 for c in cases if not c["is_array"]),
            "array_cases": sum(1 for c in cases if c["is_array"]),
            "unique_functions_used": len(unique_fns),
            "functions_used": unique_fns,
        }
        write_json(files.stages[stats_path], stats)
        files.record(stats_path)
        if read_json(files.stages[stats_path]) != stats:
            raise ValueError(f"生成的报告与本轮用例不符：{stats_path}")
    return stats


if __name__ == "__main__":
    main()
