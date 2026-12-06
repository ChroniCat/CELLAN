#!/usr/bin/env python3
"""Automatic AST Formula Shrinker & Minimal Regression Fixture Exporter.

Given failing `CELLAN_BUG` cases from `diff_records.jsonl` (produced by `diff_engine.py`),
parses each failing formula into an Excel AST, generates strictly smaller candidate formulas
(subtree hoisting, trailing argument dropping, sub-expression constant substitution, unary/paren
stripping, and array/range shrinking), and verifies candidates in **batched** rounds against
BOTH CELLAN (`formula_diff eval-batch`) and the active reference Oracle (`oracle_com.ps1`).

Supports `--export-regression <path.json>` to export minimized reproducer fixtures suitable
for `crates/core/tests/formula_diff_regression.rs`.
"""
from __future__ import annotations

import argparse
import dataclasses
import re
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

from diff_engine import classify_case_3way
from schema import (
    DYNAMIC_ARRAY_FUNCTIONS,
    TOLERANCE_BY_CLASS,
    col_to_letters,
    ensure_leading_eq,
    extract_functions,
    normalize_value,
    parse_a1,
    read_json,
    read_jsonl,
    strip_leading_eq,
    tol_class_for_functions,
    unsupported_functions_for_engine,
    write_json,
    write_jsonl,
)

# ---------------------------------------------------------------------------
# Lightweight Excel Formula Lexer & Recursive-Descent AST
# ---------------------------------------------------------------------------
_TOKEN_RE = re.compile(
    r"""
    (?P<WS>\s+)
    |(?P<STR>"(?:[^"]|"")*")
    |(?P<QREF>'(?:[^']|'')*'![A-Za-z0-9_$:]+)
    |(?P<ERR>\#(?:NULL!|DIV/0!|VALUE!|REF!|NAME\?|NUM!|N/A|SPILL!|CALC!|FIELD!|GETTING_DATA))
    |(?P<NUM>(?:\d+(?:\.\d*)?|\.\d+)(?:[Ee][+-]?\d+)?)
    |(?P<REF3D>[A-Za-z_][A-Za-z0-9_.]*:[A-Za-z_][A-Za-z0-9_.]*!\$?[A-Za-z]{1,3}\$?\d+(?::\$?[A-Za-z]{1,3}\$?\d+)?)
    |(?P<SREF>[A-Za-z_][A-Za-z0-9_.]*!\$?[A-Za-z]{1,3}\$?\d+(?::\$?[A-Za-z]{1,3}\$?\d+)?)
    |(?P<RANGE>\$?[A-Za-z]{1,3}\$?\d+:\$?[A-Za-z]{1,3}\$?\d+)
    |(?P<IDENT>[A-Za-z_$\\][A-Za-z0-9_.$\\]*)
    |(?P<OP2><>|<=|>=)
    |(?P<OP1>[+\-*/^&=<>@%(),;{}])
    """,
    re.VERBOSE,
)


@dataclasses.dataclass
class Token:
    kind: str
    text: str


def tokenize(formula: str) -> List[Token]:
    s = strip_leading_eq(formula)
    tokens: List[Token] = []
    pos = 0
    while pos < len(s):
        m = _TOKEN_RE.match(s, pos)
        if not m:
            raise ValueError(f"Cannot tokenize at {pos}: {s[pos:pos+20]!r}")
        kind = m.lastgroup or "UNK"
        if kind != "WS":
            tokens.append(Token(kind, m.group(0)))
        pos = m.end()
    return tokens


class ASTNode:
    def render(self) -> str:
        raise NotImplementedError


@dataclasses.dataclass
class LitNode(ASTNode):
    text: str

    def render(self) -> str:
        return self.text


@dataclasses.dataclass
class UnaryNode(ASTNode):
    op: str
    operand: ASTNode
    postfix: bool = False

    def render(self) -> str:
        if self.postfix:
            return f"{self.operand.render()}{self.op}"
        return f"{self.op}{self.operand.render()}"


@dataclasses.dataclass
class ParenNode(ASTNode):
    inner: ASTNode

    def render(self) -> str:
        return f"({self.inner.render()})"


@dataclasses.dataclass
class BinOpNode(ASTNode):
    op: str
    left: ASTNode
    right: ASTNode

    def render(self) -> str:
        return f"({self.left.render()}{self.op}{self.right.render()})"


@dataclasses.dataclass
class FuncCallNode(ASTNode):
    name: str
    args: List[Optional[ASTNode]]

    def render(self) -> str:
        parts = ["" if a is None else a.render() for a in self.args]
        return f"{self.name}({','.join(parts)})"


@dataclasses.dataclass
class CallExprNode(ASTNode):
    callee: ASTNode
    args: List[Optional[ASTNode]]

    def render(self) -> str:
        parts = ["" if a is None else a.render() for a in self.args]
        return f"{self.callee.render()}({','.join(parts)})"


@dataclasses.dataclass
class ArrayNode(ASTNode):
    rows: List[List[ASTNode]]

    def render(self) -> str:
        row_strs = [",".join(el.render() for el in r) for r in self.rows]
        return "{" + ";".join(row_strs) + "}"


class Parser:
    def __init__(self, tokens: List[Token]) -> None:
        self.tokens = tokens
        self.pos = 0

    def peek(self, off: int = 0) -> Optional[Token]:
        idx = self.pos + off
        return self.tokens[idx] if 0 <= idx < len(self.tokens) else None

    def eat(self, expected: Optional[str] = None) -> Token:
        tok = self.peek()
        if tok is None:
            raise ValueError("Unexpected EOF")
        if expected is not None and tok.text != expected:
            raise ValueError(f"Expected {expected!r}, got {tok.text!r}")
        self.pos += 1
        return tok

    def parse(self) -> ASTNode:
        node = self.parse_cmp()
        if self.pos != len(self.tokens):
            raise ValueError(f"Trailing tokens at {self.pos}: {self.tokens[self.pos:]}")
        return node

    def parse_cmp(self) -> ASTNode:
        node = self.parse_concat()
        while (tok := self.peek()) is not None and tok.text in ("=", "<>", "<", "<=", ">", ">="):
            op = self.eat().text
            node = BinOpNode(op, node, self.parse_concat())
        return node

    def parse_concat(self) -> ASTNode:
        node = self.parse_add()
        while (tok := self.peek()) is not None and tok.text == "&":
            op = self.eat().text
            node = BinOpNode(op, node, self.parse_add())
        return node

    def parse_add(self) -> ASTNode:
        node = self.parse_mul()
        while (tok := self.peek()) is not None and tok.text in ("+", "-"):
            op = self.eat().text
            node = BinOpNode(op, node, self.parse_mul())
        return node

    def parse_mul(self) -> ASTNode:
        node = self.parse_pow()
        while (tok := self.peek()) is not None and tok.text in ("*", "/"):
            op = self.eat().text
            node = BinOpNode(op, node, self.parse_pow())
        return node

    def parse_pow(self) -> ASTNode:
        node = self.parse_unary()
        while (tok := self.peek()) is not None and tok.text == "^":
            op = self.eat().text
            node = BinOpNode(op, node, self.parse_unary())
        return node

    def parse_unary(self) -> ASTNode:
        tok = self.peek()
        if tok is not None and tok.text in ("+", "-", "@"):
            op = self.eat().text
            return UnaryNode(op, self.parse_unary())
        node = self.parse_postfix()
        return node

    def parse_postfix(self) -> ASTNode:
        node = self.parse_primary()
        while (tok := self.peek()) is not None:
            if tok.text == "%":
                self.eat()
                node = UnaryNode("%", node, postfix=True)
            elif tok.text == "(":
                # Curried call e.g. LAMBDA(x,x+1)(5)
                args = self.parse_arg_list()
                node = CallExprNode(node, args)
            else:
                break
        return node

    def parse_arg_list(self) -> List[Optional[ASTNode]]:
        self.eat("(")
        args: List[Optional[ASTNode]] = []
        if (tok := self.peek()) is not None and tok.text == ")":
            self.eat(")")
            return args
        while True:
            tok = self.peek()
            if tok is not None and tok.text in (",", ")"):
                args.append(None)
            else:
                args.append(self.parse_cmp())
            tok = self.peek()
            if tok is not None and tok.text == ",":
                self.eat(",")
                continue
            self.eat(")")
            break
        return args

    def parse_primary(self) -> ASTNode:
        tok = self.peek()
        if tok is None:
            raise ValueError("Unexpected EOF in primary")
        if tok.text == "(":
            self.eat("(")
            inner = self.parse_cmp()
            self.eat(")")
            return ParenNode(inner)
        if tok.text == "{":
            self.eat("{")
            rows: List[List[ASTNode]] = []
            cur_row: List[ASTNode] = []
            while True:
                cur_row.append(self.parse_cmp())
                nxt = self.peek()
                if nxt is not None and nxt.text == ",":
                    self.eat(",")
                elif nxt is not None and nxt.text == ";":
                    self.eat(";")
                    rows.append(cur_row)
                    cur_row = []
                else:
                    rows.append(cur_row)
                    self.eat("}")
                    break
            return ArrayNode(rows)
        if tok.kind == "IDENT":
            nxt = self.peek(1)
            if nxt is not None and nxt.text == "(":
                name = self.eat().text
                args = self.parse_arg_list()
                return FuncCallNode(name, args)
            return LitNode(self.eat().text)
        return LitNode(self.eat().text)


def parse_formula(formula: str) -> Optional[ASTNode]:
    try:
        return Parser(tokenize(formula)).parse()
    except Exception:
        return None


def strip_outer_parens(formula: str) -> str:
    """Strip redundant outermost parentheses e.g. `=(DATE(1900,0,31))` -> `=DATE(1900,0,31)`."""
    ast = parse_formula(formula)
    if ast is None:
        return ensure_leading_eq(formula)
    while isinstance(ast, ParenNode):
        ast = ast.inner
    return ensure_leading_eq(ast.render())


_CELL_OR_RANGE_REF_RE = re.compile(
    r'"(?:[^"]|"")*"|(?:(?:\'(?P<qsheet>(?:[^\']|\'\')*)\'|(?P<usheet>[A-Za-z_][A-Za-z0-9_.]*))!)?'
    r'(?P<c1>\$?[A-Za-z]{1,3}\$?\d+)(?::(?P<c2>\$?[A-Za-z]{1,3}\$?\d+))?'
)


def extract_fixture_setup(
    formula: str,
    fixture_xlsx: Optional[Path],
    default_sheet: str = "Eval",
) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]]]:
    """Extract self-contained `setup` cells (and `hidden_rows`) referenced by `formula`
    from `fixture_xlsx`, recursively following referenced fixture formulas so exported
    minimized regression JSONL cases execute identically offline with `fixture: None`.
    """
    if not fixture_xlsx or not fixture_xlsx.exists():
        return [], []
    import openpyxl

    wb = openpyxl.load_workbook(fixture_xlsx, data_only=False)
    try:
        visited: Set[Tuple[str, int, int]] = set()
        setup_items: List[Dict[str, Any]] = []
        hidden_by_sheet: Dict[str, Set[int]] = {}
        queue: List[Tuple[str, str]] = [(default_sheet, formula)]

        while queue:
            ctx_sheet, expr = queue.pop(0)
            for m in _CELL_OR_RANGE_REF_RE.finditer(expr):
                c1 = m.group("c1")
                if not c1:
                    continue  # matched a string literal
                # Ignore function names like LOG10( followed by (
                after = expr[m.end():].lstrip()
                if after.startswith("("):
                    continue
                qsheet = m.group("qsheet")
                usheet = m.group("usheet")
                if qsheet is not None:
                    sname = qsheet.replace("''", "'")
                elif usheet is not None:
                    sname = usheet
                else:
                    sname = ctx_sheet
                if sname not in wb.sheetnames:
                    continue
                ws = wb[sname]
                r1, col1 = parse_a1(c1)
                c2 = m.group("c2")
                r2, col2 = parse_a1(c2) if c2 else (r1, col1)
                if r1 > r2:
                    r1, r2 = r2, r1
                if col1 > col2:
                    col1, col2 = col2, col1
                # Guard against huge whole-column refs
                if (r2 - r1 + 1) * (col2 - col1 + 1) > 400:
                    continue
                for rr in range(r1, r2 + 1):
                    rdim = ws.row_dimensions.get(rr)
                    if rdim is not None and rdim.hidden:
                        hidden_by_sheet.setdefault(sname, set()).add(rr)
                    for cc in range(col1, col2 + 1):
                        key = (sname, rr, cc)
                        if key in visited:
                            continue
                        visited.add(key)
                        raw = ws.cell(row=rr, column=cc).value
                        if raw is None:
                            continue
                        addr = f"{col_to_letters(cc)}{rr}"
                        if isinstance(raw, str) and raw.startswith("="):
                            setup_items.append({"sheet": sname, "cell": addr, "formula": raw})
                            queue.append((sname, raw))
                        else:
                            setup_items.append({"sheet": sname, "cell": addr, "value": normalize_value(raw)})

        setup_items.sort(key=lambda x: (x["sheet"], parse_a1(x["cell"])))
        hidden_rows = [
            {"sheet": sn, "rows": sorted(rows), "kind": "user"}
            for sn, rows in sorted(hidden_by_sheet.items())
            if rows
        ]
        return setup_items, hidden_rows
    finally:
        wb.close()


# ---------------------------------------------------------------------------
# AST Candidate Shrink Generation
# ---------------------------------------------------------------------------
def generate_shrink_candidates(formula: str, max_candidates: int = 36) -> List[str]:
    """Generate strictly shorter syntactically valid Excel formula candidates."""
    ast = parse_formula(formula)
    if ast is None:
        return []
    orig_len = len(ensure_leading_eq(formula))
    out: List[str] = []
    seen: Set[str] = {ensure_leading_eq(formula)}

    def emit(node: ASTNode) -> None:
        if len(out) >= max_candidates:
            return
        # Always unwrap redundant outer parens on emitted candidates
        while isinstance(node, ParenNode):
            node = node.inner
        cand = ensure_leading_eq(node.render())
        if len(cand) < orig_len and cand not in seen:
            seen.add(cand)
            out.append(cand)

    def shrink_node(node: ASTNode) -> List[ASTNode]:
        cands: List[ASTNode] = []
        if isinstance(node, ParenNode):
            cands.append(node.inner)
            for sub in shrink_node(node.inner):
                cands.append(ParenNode(sub))
        elif isinstance(node, UnaryNode):
            cands.append(node.operand)
            for sub in shrink_node(node.operand):
                cands.append(UnaryNode(node.op, sub, node.postfix))
        elif isinstance(node, BinOpNode):
            # Hoist left or right
            cands.append(node.left)
            cands.append(node.right)
            # Simplify either side to trivial literal
            for lit in ("0", "1", '""'):
                if not isinstance(node.left, LitNode):
                    cands.append(BinOpNode(node.op, LitNode(lit), node.right))
                if not isinstance(node.right, LitNode):
                    cands.append(BinOpNode(node.op, node.left, LitNode(lit)))
            for sub in shrink_node(node.left)[:4]:
                cands.append(BinOpNode(node.op, sub, node.right))
            for sub in shrink_node(node.right)[:4]:
                cands.append(BinOpNode(node.op, node.left, sub))
        elif isinstance(node, FuncCallNode):
            # 1) Hoist any non-empty argument
            for a in node.args:
                if a is not None:
                    cands.append(a)
            # 2) Drop trailing optional argument(s)
            if len(node.args) >= 2:
                cands.append(FuncCallNode(node.name, node.args[:-1]))
            # 3) Replace complex arguments with simple literals
            for i, a in enumerate(node.args):
                if a is None or isinstance(a, LitNode):
                    continue
                for lit in ("0", "1", '""', "TRUE"):
                    new_args = list(node.args)
                    new_args[i] = LitNode(lit)
                    cands.append(FuncCallNode(node.name, new_args))
                for sub in shrink_node(a)[:3]:
                    new_args = list(node.args)
                    new_args[i] = sub
                    cands.append(FuncCallNode(node.name, new_args))
        elif isinstance(node, CallExprNode):
            cands.append(node.callee)
            for a in node.args:
                if a is not None:
                    cands.append(a)
        elif isinstance(node, ArrayNode):
            if len(node.rows) > 1:
                cands.append(ArrayNode(node.rows[:1]))
            if node.rows and len(node.rows[0]) > 1:
                cands.append(ArrayNode([r[:1] for r in node.rows]))
            if node.rows and node.rows[0]:
                cands.append(node.rows[0][0])
        elif isinstance(node, LitNode):
            # Shrink big cell range A2:D11 -> A2:D3
            m = re.fullmatch(r"([A-Za-z0-9_.'!]+!\$?[A-Za-z]+\$)(\d+)(:\$?[A-Za-z]+\$)(\d+)", node.text)
            if m:
                r1, r2 = int(m.group(2)), int(m.group(4))
                if r2 - r1 > 2:
                    cands.append(LitNode(f"{m.group(1)}{r1}{m.group(3)}{r1 + 1}"))
        return cands

    for cand_ast in shrink_node(ast):
        emit(cand_ast)
        if len(out) >= max_candidates:
            break
    out.sort(key=len)
    return out


# ---------------------------------------------------------------------------
# Batched Verification Loop (CELLAN + COM Oracle)
# ---------------------------------------------------------------------------
def _run_eval_pair(
    cases: List[Dict[str, Any]],
    fixture_xlsx: Path,
    formula_diff_exe: Path,
    oracle_ps1: Path,
    oracle_engine: str,
    tmp_dir: Path,
) -> Dict[str, Dict[str, Any]]:
    """Run one batch of shrink candidates through CELLAN + Oracle(s) and return
    classified 3-way diff records keyed by case id.
    """
    cases_path = tmp_dir / "cand_cases.jsonl"
    actual_path = tmp_dir / "cand_actual.jsonl"
    write_jsonl(cases_path, cases)

    # 1. Run CELLAN formula_diff eval-batch
    cmd_rust = [
        str(formula_diff_exe),
        "eval-batch",
        "--cases",
        str(cases_path),
        "--fixture",
        str(fixture_xlsx),
        "--output",
        str(actual_path),
    ]
    subprocess.run(cmd_rust, check=True, capture_output=True, text=True)

    # 2. Run COM Oracle (excel / wps / both)
    cmd_ps = [
        "powershell.exe",
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        str(oracle_ps1),
        "-Engine",
        oracle_engine,
        "-Cases",
        str(cases_path),
        "-Fixture",
        str(fixture_xlsx),
        "-OutDir",
        str(tmp_dir),
    ]
    subprocess.run(cmd_ps, check=True, capture_output=True, text=True)

    c_map = {r["id"]: r for r in read_jsonl(actual_path)} if actual_path.exists() else {}
    e_path = tmp_dir / "oracle_excel.jsonl"
    w_path = tmp_dir / "oracle_wps.jsonl"
    e_map = {r["id"]: r for r in read_jsonl(e_path)} if e_path.exists() else {}
    w_map = {r["id"]: r for r in read_jsonl(w_path)} if w_path.exists() else {}
    e_meta_p = tmp_dir / "oracle_excel.meta.json"
    w_meta_p = tmp_dir / "oracle_wps.meta.json"
    e_unsup = unsupported_functions_for_engine("excel", read_json(e_meta_p) if e_meta_p.exists() else None)
    w_unsup = unsupported_functions_for_engine("wps", read_json(w_meta_p) if w_meta_p.exists() else None)

    return {
        c["id"]: classify_case_3way(
            c,
            c_map.get(c["id"]),
            e_map.get(c["id"]),
            w_map.get(c["id"]),
            excel_unsup_funcs=e_unsup,
            wps_unsup_funcs=w_unsup,
        )
        for c in cases
    }


def shrink_bugs(
    bug_records: List[Dict[str, Any]],
    fixture_xlsx: Path,
    formula_diff_exe: Path,
    oracle_ps1: Path,
    oracle_engine: str = "both",
    max_bugs: int = 20,
    max_rounds: int = 5,
    preserve_function: bool = False,
) -> List[Dict[str, Any]]:
    """Shrink up to `max_bugs` unique-bucket CELLAN_BUG cases in batched rounds."""
    # Pick 1 representative per unique (function, diff_signature) bucket first
    selected: List[Dict[str, Any]] = []
    seen_buckets: Set[Tuple[str, str]] = set()
    for r in bug_records:
        if r.get("verdict") != "CELLAN_BUG":
            continue
        bkey = (str(r.get("function")), str(r.get("diff_signature")))
        if bkey in seen_buckets:
            continue
        seen_buckets.add(bkey)
        selected.append(r)
        if len(selected) >= max_bugs:
            break

    if not selected:
        return []

    states = [
        {
            "orig_id": r["id"],
            "orig_formula": r["formula"],
            "orig_function": r["function"],
            "orig_signature": r["diff_signature"],
            "current_formula": r["formula"],
            "current_record": r,
            "rounds_improved": 0,
            "active": True,
        }
        for r in selected
    ]

    with tempfile.TemporaryDirectory(prefix="cellan_shrink_") as td:
        tmp_root = Path(td)
        for rnd in range(1, max_rounds + 1):
            batch_cases: List[Dict[str, Any]] = []
            cand_owner: Dict[str, Tuple[int, str]] = {}

            for idx, st in enumerate(states):
                if not st["active"]:
                    continue
                cands = generate_shrink_candidates(st["current_formula"], max_candidates=24)
                if not cands:
                    st["active"] = False
                    continue
                for ci, cf in enumerate(cands):
                    funcs = extract_functions(cf)
                    if preserve_function and st["orig_function"] not in funcs:
                        continue
                    cid = f"SHK-R{rnd}-{idx:03d}-{ci:02d}"
                    p_fn = funcs[0] if funcs else "EXPR"
                    is_arr = any(fn in DYNAMIC_ARRAY_FUNCTIONS for fn in funcs)
                    batch_cases.append(
                        {
                            "id": cid,
                            "category": "shrink",
                            "function": p_fn,
                            "functions": funcs if funcs else [p_fn],
                            "formula": cf,
                            "is_array": is_arr,
                            "max_rows": 16 if is_arr else 1,
                            "max_cols": 10 if is_arr else 1,
                            "sheet": "Eval",
                            "cell": "A1",
                            "isolated": False,
                            "volatile": False,
                            "tol_class": tol_class_for_functions(funcs),
                            "tags": ["shrink"],
                            "setup": None,
                        }
                    )
                    cand_owner[cid] = (idx, cf)

            if not batch_cases:
                break

            round_dir = tmp_root / f"round_{rnd}"
            round_dir.mkdir(parents=True, exist_ok=True)
            results = _run_eval_pair(
                batch_cases, fixture_xlsx, formula_diff_exe, oracle_ps1, oracle_engine, round_dir
            )

            # For each state, pick the shortest candidate that STILL triggers CELLAN_BUG!
            best_for_idx: Dict[int, Tuple[int, str, Dict[str, Any]]] = {}
            for cid, (idx, cf) in cand_owner.items():
                res = results.get(cid)
                if not res or res.get("verdict") != "CELLAN_BUG":
                    continue
                cur = best_for_idx.get(idx)
                if cur is None or len(cf) < cur[0]:
                    best_for_idx[idx] = (len(cf), cf, res)

            any_improved = False
            for idx, st in enumerate(states):
                if idx in best_for_idx:
                    _, new_f, new_rec = best_for_idx[idx]
                    if len(new_f) < len(st["current_formula"]):
                        st["current_formula"] = new_f
                        st["current_record"] = new_rec
                        st["rounds_improved"] += 1
                        any_improved = True
                        continue
                st["active"] = False
            if not any_improved:
                break

    minimized: List[Dict[str, Any]] = []
    for st in states:
        rec = st["current_record"]
        clean_formula = strip_outer_parens(st["current_formula"])
        # Pick gold expected value (Excel if consensus/excel_only, else WPS)
        expected = rec.get("excel") if rec.get("oracle_mode") in ("consensus", "excel_only") else rec.get("wps")
        minimized.append(
            {
                "orig_id": st["orig_id"],
                "orig_formula": st["orig_formula"],
                "orig_len": len(st["orig_formula"]),
                "minimized_formula": clean_formula,
                "minimized_len": len(clean_formula),
                "reduction_chars": len(st["orig_formula"]) - len(clean_formula),
                "rounds_improved": st["rounds_improved"],
                "function": rec.get("function", st["orig_function"]),
                "oracle_mode": rec.get("oracle_mode"),
                "diff_signature": rec.get("diff_signature"),
                "cellan": rec.get("cellan"),
                "excel": rec.get("excel"),
                "wps": rec.get("wps"),
                "expected": expected,
            }
        )
    return minimized


def export_regression_fixtures(
    minimized: List[Dict[str, Any]],
    out_path: Path,
    fixture_xlsx: Optional[Path] = None,
) -> None:
    """Export self-contained minimized reproducers in Schema v1 format with `setup`
    (auto-extracted from `fixture_xlsx`), `expected` oracle values, and normalized
    deduplication ready for offline `crates/core/tests/formula_diff_regression.rs`
    (supports both `.jsonl` and `.json` extensions).
    """
    reg_cases: List[Dict[str, Any]] = []
    seen_canonical: Set[str] = set()
    for m in minimized:
        fm = strip_outer_parens(m["minimized_formula"])
        canon = re.sub(r"\s+", "", fm).upper()
        if canon in seen_canonical or m.get("expected") is None:
            continue
        seen_canonical.add(canon)
        funcs = extract_functions(fm)
        p_fn = funcs[0] if funcs else m["function"]
        is_arr = m["expected"].get("type") == "array"
        t_class = tol_class_for_functions(funcs)
        abs_tol, rel_tol = TOLERANCE_BY_CLASS.get(t_class, (1e-12, 1e-9))
        setup_items, hidden_rows = extract_fixture_setup(fm, fixture_xlsx, default_sheet="Eval")
        rec: Dict[str, Any] = {
            "id": f"REG-MIN-{len(reg_cases) + 1:04d}",
            "source_case_id": m["orig_id"],
            "category": "regression",
            "function": p_fn,
            "functions": funcs if funcs else [p_fn],
            "formula": fm,
            "is_array": is_arr,
            "max_rows": 16 if is_arr else 1,
            "max_cols": 10 if is_arr else 1,
            "sheet": "Eval",
            "cell": "A1",
            "isolated": bool(setup_items or hidden_rows),
            "volatile": False,
            "tol_class": t_class,
            "abs_tol": abs_tol,
            "rel_tol": rel_tol,
            "tags": ["minimized_repro", m.get("oracle_mode") or "consensus"],
            "setup": setup_items if setup_items else None,
            "expected": m["expected"],
            "observed_cellan_at_discovery": m.get("cellan"),
            "diff_signature": m.get("diff_signature"),
        }
        if hidden_rows:
            rec["hidden_rows"] = hidden_rows
        reg_cases.append(rec)
    if out_path.suffix.lower() == ".jsonl":
        write_jsonl(out_path, reg_cases)
    else:
        write_json(out_path, {"schema_version": 1, "count": len(reg_cases), "cases": reg_cases})


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--diff-records", type=Path, required=True, help="Input diff_records.jsonl from diff_engine.py")
    p.add_argument("--fixture", type=Path, required=True, help="Shared fixture.xlsx")
    p.add_argument("--formula-diff-exe", type=Path, required=True, help="Compiled formula_diff.exe binary")
    p.add_argument(
        "--oracle-ps1",
        type=Path,
        default=Path(__file__).with_name("oracle_com.ps1"),
        help="Path to oracle_com.ps1",
    )
    p.add_argument("--engine", choices=["excel", "wps", "both"], default="both")
    p.add_argument("--out-dir", type=Path, required=True)
    p.add_argument("--export-regression", type=Path, default=None)
    p.add_argument("--max-bugs", type=int, default=20)
    p.add_argument("--max-rounds", type=int, default=5)
    args = p.parse_args()

    records = read_jsonl(args.diff_records)
    bugs = [r for r in records if r.get("verdict") == "CELLAN_BUG"]
    args.out_dir.mkdir(parents=True, exist_ok=True)
    minimized = shrink_bugs(
        bugs,
        args.fixture,
        args.formula_diff_exe,
        args.oracle_ps1,
        oracle_engine=args.engine,
        max_bugs=args.max_bugs,
        max_rounds=args.max_rounds,
    )
    write_json(args.out_dir / "minimized_bugs.json", minimized)
    if args.export_regression:
        export_regression_fixtures(minimized, args.export_regression, fixture_xlsx=args.fixture)
    total_saved = sum(m["reduction_chars"] for m in minimized)
    print(f"[shrink] Minimized {len(minimized)} unique bug buckets (total chars reduced: {total_saved}).")


if __name__ == "__main__":
    main()
