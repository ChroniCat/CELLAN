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
import json
import re
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Set, Tuple

from diff_engine import classify_case_3way, compare_values
from schema import (
    DYNAMIC_ARRAY_FUNCTIONS,
    DYNAMIC_REF_FUNCTIONS,
    TOLERANCE_BY_CLASS,
    col_to_letters,
    ensure_leading_eq,
    extract_functions,
    is_position_sensitive_formula,
    letters_to_col,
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

_LEX_DEDUP_RE = re.compile(
    r"""
    (?P<WS>\s+)
    |(?P<STR>"(?:[^"]|"")*")
    |(?P<QREF>'(?:[^']|'')*'!\$?[A-Za-z]{1,3}\$?\d+(?::\$?[A-Za-z]{1,3}\$?\d+)?)
    |(?P<QSHEET>'(?:[^']|'')*')
    |(?P<ERR>\#(?:NULL!|DIV/0!|VALUE!|REF!|NAME\?|NUM!|N/A|SPILL!|CALC!|FIELD!|GETTING_DATA))
    |(?P<NUM>(?:\d+(?:\.\d*)?|\.\d+)(?:[Ee][+-]?\d+)?)
    |(?P<REF3D>[A-Za-z_][A-Za-z0-9_.]*:[A-Za-z_][A-Za-z0-9_.]*!\$?[A-Za-z]{1,3}\$?\d+(?::\$?[A-Za-z]{1,3}\$?\d+)?)
    |(?P<SREF>[A-Za-z_][A-Za-z0-9_.]*!\$?[A-Za-z]{1,3}\$?\d+(?::\$?[A-Za-z]{1,3}\$?\d+)?)
    |(?P<RANGE>\$?[A-Za-z]{1,3}\$?\d+:\$?[A-Za-z]{1,3}\$?\d+)
    |(?P<IDENT>[A-Za-z_$\\][A-Za-z0-9_.$\\]*)
    |(?P<OP2><>|<=|>=)
    |(?P<OP1>[+\-*/^&=<>@%(),;{}#:!])
    |(?P<OTHER>.)
    """,
    re.VERBOSE,
)

_A1_CELL_ONLY_RE = re.compile(r"^\$?([A-Za-z]{1,3})\$?([1-9][0-9]*)$")
_A1_LIKE_FUNC_NAMES = {
    "LOG10", "ATAN2", "DAYS360", "BIN2DEC", "BIN2HEX", "BIN2OCT",
    "DEC2BIN", "DEC2HEX", "DEC2OCT", "HEX2BIN", "HEX2DEC", "HEX2OCT",
    "OCT2BIN", "OCT2DEC", "OCT2HEX", "SUMX2MY2", "SUMX2PY2", "SUMXMY2",
    "CHIINV", "LOG2", "T", "N",
}


def _is_a1_cell_ident(text: str) -> bool:
    up = text.upper()
    if up in _A1_LIKE_FUNC_NAMES:
        return False
    m = _A1_CELL_ONLY_RE.match(up)
    if not m:
        return False
    col_s, row_s = m.group(1), int(m.group(2))
    return row_s <= 1048576 and (len(col_s) < 3 or col_s <= "XFD")


def _needs_intersection_space(prev_tok: Token, next_tok: Token) -> bool:
    """Return True if whitespace between `prev_tok` and `next_tok` is Excel's range
    intersection operator and must be preserved as a single space during normalization.
    """
    ref_kinds = ("QREF", "REF3D", "SREF", "RANGE")
    prev_is_ref_end = prev_tok.kind in ref_kinds or prev_tok.text in (")", "#")
    next_is_ref_start = next_tok.kind in ref_kinds or next_tok.kind == "IDENT" or next_tok.text == "("
    if prev_is_ref_end and next_is_ref_start:
        return True
    if prev_tok.kind == "IDENT":
        if next_tok.kind in ref_kinds or next_tok.kind == "IDENT":
            return True
        if next_tok.text == "(" and _is_a1_cell_ident(prev_tok.text):
            return True
    return False


def normalize_formula_for_dedup(formula: str) -> str:
    """Lexically normalize an Excel formula for deduplication:
    - Preserves string literal contents verbatim (both case and whitespace, incl. escaped `""`).
    - Preserves single-quoted sheet names verbatim (including embedded spaces / `''`).
    - Preserves Excel range-intersection whitespace as a single space.
    - Uppercases non-string identifiers/functions/references and strips insignificant whitespace.
    """
    s = strip_leading_eq(formula).strip()
    raw_tokens: List[Token] = []
    for m in _LEX_DEDUP_RE.finditer(s):
        kind = m.lastgroup or "OTHER"
        raw_tokens.append(Token(kind, m.group(0)))

    # Collect non-WS tokens along with whether WS separated consecutive tokens
    non_ws: List[Tuple[Token, bool]] = []
    had_ws = False
    for tok in raw_tokens:
        if tok.kind == "WS":
            had_ws = True
            continue
        non_ws.append((tok, had_ws))
        had_ws = False

    out_parts: List[str] = ["="]
    for idx, (tok, preceded_by_ws) in enumerate(non_ws):
        if idx > 0 and preceded_by_ws:
            prev_tok = non_ws[idx - 1][0]
            if _needs_intersection_space(prev_tok, tok):
                out_parts.append(" ")
        if tok.kind in ("STR", "QSHEET"):
            out_parts.append(tok.text)
        elif tok.kind == "QREF":
            bang = tok.text.rfind("!")
            out_parts.append(tok.text[: bang + 1] + tok.text[bang + 1 :].upper())
        else:
            out_parts.append(tok.text.upper())
    return "".join(out_parts)


def _canonical_setup_list(setup: Optional[Sequence[Dict[str, Any]]]) -> List[Dict[str, Any]]:
    if not setup:
        return []
    norm: List[Dict[str, Any]] = []
    for item in setup:
        if not isinstance(item, dict):
            continue
        entry: Dict[str, Any] = {
            "sheet": str(item.get("sheet") or "Eval").strip().upper(),
            "cell": str(item.get("cell") or "").strip().upper().replace("$", ""),
        }
        if item.get("formula") is not None:
            entry["formula"] = normalize_formula_for_dedup(str(item["formula"]))
        elif "type" in item and not isinstance(item.get("value"), dict):
            entry["value"] = normalize_value({"type": item["type"], "value": item.get("value")})
        elif "value" in item:
            entry["value"] = normalize_value(item.get("value"))
        if item.get("format"):
            entry["format"] = str(item["format"])
        if item.get("is_array"):
            entry["is_array"] = True
        norm.append(entry)
    norm.sort(key=lambda x: (x["sheet"], x["cell"], json.dumps(x, sort_keys=True, ensure_ascii=False)))
    return norm


def _canonical_hidden_rows(hidden_rows: Optional[Sequence[Dict[str, Any]]]) -> List[Dict[str, Any]]:
    if not hidden_rows:
        return []
    norm: List[Dict[str, Any]] = []
    for hr in hidden_rows:
        if not isinstance(hr, dict):
            continue
        norm.append(
            {
                "sheet": str(hr.get("sheet") or "Eval").strip().upper(),
                "rows": sorted(int(r) for r in (hr.get("rows") or [])),
                "kind": str(hr.get("kind") or "user").strip().lower(),
            }
        )
    norm.sort(key=lambda x: (x["sheet"], x["kind"], x["rows"]))
    return norm


def regression_dedup_key(
    formula: str,
    expected: Any,
    setup: Optional[Sequence[Dict[str, Any]]] = None,
    hidden_rows: Optional[Sequence[Dict[str, Any]]] = None,
    *,
    sheet: str = "Eval",
    cell: str = "A1",
    date_system: Optional[str] = None,
) -> str:
    """Build a collision-free deduplication key incorporating lexically normalized formula,
    expected oracle result, seed input setup, hidden rows, pinned coordinate, and date system.
    """
    payload = {
        "formula": normalize_formula_for_dedup(formula),
        "expected": normalize_value(expected) if expected is not None else None,
        "setup": _canonical_setup_list(setup),
        "hidden_rows": _canonical_hidden_rows(hidden_rows),
        "sheet": (sheet or "Eval").strip().upper(),
        "cell": (cell or "A1").strip().upper().replace("$", ""),
        "date_system": str(date_system).strip() if date_system else None,
    }
    return json.dumps(payload, sort_keys=True, ensure_ascii=False, separators=(",", ":"))


def detect_dynamic_ref_functions(formula: str) -> List[str]:
    """Return sorted dynamic-reference function names present in `formula`."""
    return sorted(fn for fn in extract_functions(formula) if fn in DYNAMIC_REF_FUNCTIONS)


def _eval_const_int(node: Optional[ASTNode]) -> Optional[int]:
    if node is None:
        return None
    if isinstance(node, ParenNode):
        return _eval_const_int(node.inner)
    if isinstance(node, LitNode):
        try:
            f = float(node.text)
            if f.is_integer():
                return int(f)
        except ValueError:
            return None
    if isinstance(node, UnaryNode) and not node.postfix and node.op in ("+", "-"):
        inner = _eval_const_int(node.operand)
        if inner is not None:
            return -inner if node.op == "-" else inner
    return None


def _unquote_excel_string(lit_text: str) -> Optional[str]:
    if len(lit_text) >= 2 and lit_text[0] == '"' and lit_text[-1] == '"':
        return lit_text[1:-1].replace('""', '"')
    return None


_FULL_A1_REF_RE = re.compile(
    r"^(?:(?:'(?P<qsheet>(?:[^']|'')*)'|(?P<usheet>[A-Za-z_][A-Za-z0-9_.]*))!)?"
    r"(?P<c1>\$?[A-Za-z]{1,3}\$?\d+)(?::(?P<c2>\$?[A-Za-z]{1,3}\$?\d+))?$"
)
_R1C1_PART_RE = re.compile(
    r"^R(?P<rabs>\d+|\[(?P<rrel>[+-]?\d+)\])?C(?P<cabs>\d+|\[(?P<crel>[+-]?\d+)\])?$",
    re.IGNORECASE,
)


def _parse_a1_ref_str(ref_text: str, default_sheet: str) -> Optional[Tuple[str, int, int, int, int]]:
    m = _FULL_A1_REF_RE.match(ref_text.strip())
    if not m:
        return None
    qsheet = m.group("qsheet")
    usheet = m.group("usheet")
    if qsheet is not None:
        sname = qsheet.replace("''", "'")
    elif usheet is not None:
        sname = usheet
    else:
        sname = default_sheet
    try:
        r1, col1 = parse_a1(m.group("c1"))
        r2, col2 = parse_a1(m.group("c2")) if m.group("c2") else (r1, col1)
    except ValueError:
        return None
    if r1 <= 0 or r2 <= 0 or r1 > 1048576 or r2 > 1048576 or col1 > 16384 or col2 > 16384:
        return None
    return sname, min(r1, r2), min(col1, col2), max(r1, r2), max(col1, col2)


def _parse_r1c1_point(part: str, base_row: int, base_col: int) -> Optional[Tuple[int, int]]:
    m = _R1C1_PART_RE.match(part.strip())
    if not m:
        return None
    if m.group("rrel") is not None:
        r = base_row + int(m.group("rrel"))
    elif m.group("rabs") is not None:
        r = int(m.group("rabs"))
    else:
        r = base_row
    if m.group("crel") is not None:
        c = base_col + int(m.group("crel"))
    elif m.group("cabs") is not None:
        c = int(m.group("cabs"))
    else:
        c = base_col
    if r <= 0 or r > 1048576 or c <= 0 or c > 16384:
        return None
    return r, c


def _parse_r1c1_ref_str(
    ref_text: str,
    default_sheet: str,
    base_row: int = 1,
    base_col: int = 1,
) -> Optional[Tuple[str, int, int, int, int]]:
    s = ref_text.strip()
    sname = default_sheet
    if "!" in s:
        sh_part, ref_part = s.rsplit("!", 1)
        sh_part = sh_part.strip()
        if len(sh_part) >= 2 and sh_part[0] == "'" and sh_part[-1] == "'":
            sname = sh_part[1:-1].replace("''", "'")
        else:
            sname = sh_part
    else:
        ref_part = s
    if ":" in ref_part:
        p1, p2 = ref_part.split(":", 1)
        pt1 = _parse_r1c1_point(p1, base_row, base_col)
        pt2 = _parse_r1c1_point(p2, base_row, base_col)
        if not pt1 or not pt2:
            return None
        return sname, min(pt1[0], pt2[0]), min(pt1[1], pt2[1]), max(pt1[0], pt2[0]), max(pt1[1], pt2[1])
    pt = _parse_r1c1_point(ref_part, base_row, base_col)
    if not pt:
        return None
    return sname, pt[0], pt[1], pt[0], pt[1]


def _walk_ast_calls(node: Optional[ASTNode]) -> List[FuncCallNode]:
    if node is None:
        return []
    out: List[FuncCallNode] = []
    if isinstance(node, FuncCallNode):
        out.append(node)
        for a in node.args:
            out.extend(_walk_ast_calls(a))
    elif isinstance(node, CallExprNode):
        out.extend(_walk_ast_calls(node.callee))
        for a in node.args:
            out.extend(_walk_ast_calls(a))
    elif isinstance(node, ParenNode):
        out.extend(_walk_ast_calls(node.inner))
    elif isinstance(node, UnaryNode):
        out.extend(_walk_ast_calls(node.operand))
    elif isinstance(node, BinOpNode):
        out.extend(_walk_ast_calls(node.left))
        out.extend(_walk_ast_calls(node.right))
    elif isinstance(node, ArrayNode):
        for r in node.rows:
            for el in r:
                out.extend(_walk_ast_calls(el))
    return out


def _collect_sheet_slice_cells(
    ws: Any,
    sname: str,
    max_cells: int,
) -> Optional[Tuple[List[Tuple[int, int]], Set[int]]]:
    """Return populated `(row, col)` coordinates and hidden rows for `ws` if within `max_cells`."""
    coords: List[Tuple[int, int]] = []
    hidden: Set[int] = set()
    for rr in range(1, (ws.max_row or 0) + 1):
        rdim = ws.row_dimensions.get(rr)
        if rdim is not None and rdim.hidden:
            hidden.add(rr)
        for cc in range(1, (ws.max_column or 0) + 1):
            if ws.cell(row=rr, column=cc).value is not None:
                coords.append((rr, cc))
                if len(coords) > max_cells:
                    return None
    return coords, hidden


def extract_fixture_setup_with_meta(
    formula: str,
    fixture_xlsx: Optional[Path],
    default_sheet: str = "Eval",
    target_cell: str = "A1",
    max_dynamic_slice_cells: int = 500,
) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]], Dict[str, Any]]:
    """Extract self-contained `setup` cells (and `hidden_rows`) referenced by `formula`
    from `fixture_xlsx`, including dynamically resolved `OFFSET` and `INDIRECT` targets
    (or bounded minimal sheet slices when arguments are non-literal), and return metadata
    describing dynamic-reference resolution status.
    """
    dynamic_fns = detect_dynamic_ref_functions(formula)
    meta: Dict[str, Any] = {
        "dynamic_ref_functions": dynamic_fns,
        "has_dynamic_ref": bool(dynamic_fns),
        "resolved_dynamic_ranges": [],
        "bundled_slice_sheets": [],
        "unresolved_dynamic_refs": [],
        "needs_replay_check": bool(dynamic_fns),
    }

    try:
        base_row, base_col = parse_a1(target_cell)
    except ValueError:
        base_row, base_col = 1, 1

    if not fixture_xlsx or not fixture_xlsx.exists():
        if dynamic_fns:
            # Check if dynamic refs are purely self-contained invalid/error literals (e.g. INDIRECT(""))
            ast = parse_formula(formula)
            unresolved: List[str] = []
            if ast is None:
                unresolved.extend(dynamic_fns)
            else:
                for call in _walk_ast_calls(ast):
                    cname = re.sub(r"^(?:_XLFN\.|_XLWS\.)+", "", call.name.upper())
                    if cname == "INDIRECT":
                        lit = _unquote_excel_string(call.args[0].render()) if (call.args and isinstance(call.args[0], LitNode)) else None
                        if lit is None:
                            unresolved.append("INDIRECT")
                        else:
                            a1_flag = True
                            if len(call.args) >= 2 and isinstance(call.args[1], LitNode):
                                if call.args[1].text.upper() in ("FALSE", "0"):
                                    a1_flag = False
                            parsed = (
                                _parse_a1_ref_str(lit, default_sheet)
                                if a1_flag
                                else _parse_r1c1_ref_str(lit, default_sheet, base_row, base_col)
                            )
                            if parsed is not None:
                                unresolved.append(f"INDIRECT:{lit}")
                    elif cname in DYNAMIC_REF_FUNCTIONS:
                        unresolved.append(cname)
            meta["unresolved_dynamic_refs"] = sorted(set(unresolved))
        return [], [], meta

    import openpyxl

    wb = openpyxl.load_workbook(fixture_xlsx, data_only=False)
    try:
        visited: Set[Tuple[str, int, int]] = set()
        setup_items: List[Dict[str, Any]] = []
        hidden_by_sheet: Dict[str, Set[int]] = {}
        required_sheets: Set[str] = set()
        queue: List[Tuple[str, str]] = [(default_sheet, formula)]
        bundled_sheets: Set[str] = set()
        unresolved_dyn: List[str] = []
        resolved_dyn: List[str] = []

        def add_rect(sname: str, r1: int, col1: int, r2: int, col2: int) -> bool:
            if sname not in wb.sheetnames:
                return False
            if r1 > r2:
                r1, r2 = r2, r1
            if col1 > col2:
                col1, col2 = col2, col1
            if r1 < 1 or col1 < 1 or (r2 - r1 + 1) * (col2 - col1 + 1) > 400:
                return False
            ws = wb[sname]
            required_sheets.add(sname)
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
            return True

        def bundle_sheet_slice(sname: str) -> bool:
            if sname not in wb.sheetnames:
                return False
            if sname in bundled_sheets:
                return True
            ws = wb[sname]
            sliced = _collect_sheet_slice_cells(ws, sname, max_dynamic_slice_cells)
            if sliced is None:
                return False
            coords, hid = sliced
            if hid:
                hidden_by_sheet.setdefault(sname, set()).update(hid)
            required_sheets.add(sname)
            for rr, cc in coords:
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
            bundled_sheets.add(sname)
            return True

        def resolve_dynamic_calls(ctx_sheet: str, expr: str) -> None:
            ast = parse_formula(expr)
            if ast is None:
                for fn in detect_dynamic_ref_functions(expr):
                    unresolved_dyn.append(fn)
                return
            for call in _walk_ast_calls(ast):
                cname = re.sub(r"^(?:_XLFN\.|_XLWS\.)+", "", call.name.upper())
                if cname == "OFFSET":
                    if len(call.args) < 3:
                        continue
                    ref_node = call.args[0]
                    while isinstance(ref_node, ParenNode):
                        ref_node = ref_node.inner
                    parsed_base = (
                        _parse_a1_ref_str(ref_node.render(), ctx_sheet)
                        if isinstance(ref_node, LitNode)
                        else None
                    )
                    dr = _eval_const_int(call.args[1])
                    dc = _eval_const_int(call.args[2])
                    h_val = _eval_const_int(call.args[3]) if len(call.args) >= 4 and call.args[3] is not None else None
                    w_val = _eval_const_int(call.args[4]) if len(call.args) >= 5 and call.args[4] is not None else None
                    h_ok = (len(call.args) < 4 or call.args[3] is None) or (h_val is not None)
                    w_ok = (len(call.args) < 5 or call.args[4] is None) or (w_val is not None)
                    if parsed_base and dr is not None and dc is not None and h_ok and w_ok:
                        sname, r1, c1, r2, c2 = parsed_base
                        h = h_val if h_val is not None else (r2 - r1 + 1)
                        w = w_val if w_val is not None else (c2 - c1 + 1)
                        if h == 0 or w == 0:
                            # Intentionally invalid 0-height/width OFFSET -> #REF!
                            resolved_dyn.append(f"OFFSET:{sname}!empty")
                            continue
                        tr1 = r1 + dr
                        tc1 = c1 + dc
                        if h > 0:
                            tr_lo, tr_hi = tr1, tr1 + h - 1
                        else:
                            tr_lo, tr_hi = tr1 + h + 1, tr1
                        if w > 0:
                            tc_lo, tc_hi = tc1, tc1 + w - 1
                        else:
                            tc_lo, tc_hi = tc1 + w + 1, tc1
                        if tr_lo < 1 or tc_lo < 1:
                            # Out-of-bounds negative offset -> #REF!, still keep anchor
                            resolved_dyn.append(f"OFFSET:{sname}!oob")
                            continue
                        if add_rect(sname, tr_lo, tc_lo, tr_hi, tc_hi):
                            resolved_dyn.append(
                                f"OFFSET:{sname}!{col_to_letters(tc_lo)}{tr_lo}:{col_to_letters(tc_hi)}{tr_hi}"
                            )
                        else:
                            if not bundle_sheet_slice(sname):
                                unresolved_dyn.append("OFFSET")
                    else:
                        # Non-literal OFFSET args: bundle the referenced sheet if small enough
                        target_sheet = parsed_base[0] if parsed_base else ctx_sheet
                        if not bundle_sheet_slice(target_sheet):
                            unresolved_dyn.append("OFFSET")
                elif cname == "INDIRECT":
                    if not call.args or call.args[0] is None:
                        continue
                    arg0 = call.args[0]
                    while isinstance(arg0, ParenNode):
                        arg0 = arg0.inner
                    a1_flag = True
                    if len(call.args) >= 2 and call.args[1] is not None:
                        a2 = call.args[1]
                        while isinstance(a2, ParenNode):
                            a2 = a2.inner
                        if isinstance(a2, LitNode) and a2.text.upper() in ("FALSE", "0"):
                            a1_flag = False
                    lit = _unquote_excel_string(arg0.text) if isinstance(arg0, LitNode) else None
                    if lit is not None:
                        parsed = (
                            _parse_a1_ref_str(lit, ctx_sheet)
                            if a1_flag
                            else _parse_r1c1_ref_str(lit, ctx_sheet, base_row, base_col)
                        )
                        if parsed is None:
                            # Intentionally invalid string literal (e.g. "", "INVALID!", "Data!D9999999") -> #REF!
                            resolved_dyn.append(f"INDIRECT:invalid({lit})")
                            continue
                        sname, r1, c1, r2, c2 = parsed
                        if sname not in wb.sheetnames:
                            resolved_dyn.append(f"INDIRECT:missing_sheet({sname})")
                            continue
                        if add_rect(sname, r1, c1, r2, c2):
                            resolved_dyn.append(
                                f"INDIRECT:{sname}!{col_to_letters(c1)}{r1}:{col_to_letters(c2)}{r2}"
                            )
                        else:
                            if not bundle_sheet_slice(sname):
                                unresolved_dyn.append(f"INDIRECT:{lit}")
                    else:
                        # Dynamic expression inside INDIRECT (e.g. INDIRECT("Data!D"&A1) or INDIRECT(Data!$B$2))
                        expr_text = arg0.render()
                        matched_sheets = [
                            sn for sn in wb.sheetnames if sn != default_sheet and sn.lower() in expr_text.lower()
                        ]
                        targets = matched_sheets if matched_sheets else [sn for sn in wb.sheetnames if sn != default_sheet]
                        all_ok = bool(targets)
                        for sn in targets:
                            if not bundle_sheet_slice(sn):
                                all_ok = False
                        if not all_ok:
                            unresolved_dyn.append("INDIRECT")
                elif cname in ("SHEET", "SHEETS", "CELL", "INFO"):
                    unresolved_dyn.append(cname)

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
                r1, col1 = parse_a1(c1)
                c2 = m.group("c2")
                r2, col2 = parse_a1(c2) if c2 else (r1, col1)
                add_rect(sname, r1, col1, r2, col2)
            if detect_dynamic_ref_functions(expr):
                resolve_dynamic_calls(ctx_sheet, expr)

        # Ensure every non-default sheet required by resolved dynamic refs exists in setup
        present_sheets = {it["sheet"] for it in setup_items}
        for sname in sorted(required_sheets):
            if sname != default_sheet and sname not in present_sheets:
                setup_items.append({"sheet": sname, "cell": "A1", "value": {"type": "blank", "value": None}})

        setup_items.sort(key=lambda x: (x["sheet"], parse_a1(x["cell"])))
        hidden_rows = [
            {"sheet": sn, "rows": sorted(rows), "kind": "user"}
            for sn, rows in sorted(hidden_by_sheet.items())
            if rows
        ]
        meta["resolved_dynamic_ranges"] = sorted(set(resolved_dyn))
        meta["bundled_slice_sheets"] = sorted(bundled_sheets)
        meta["unresolved_dynamic_refs"] = sorted(set(unresolved_dyn))
        return setup_items, hidden_rows, meta
    finally:
        wb.close()


def extract_fixture_setup(
    formula: str,
    fixture_xlsx: Optional[Path],
    default_sheet: str = "Eval",
    target_cell: str = "A1",
) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]]]:
    """Extract self-contained `setup` cells (and `hidden_rows`) referenced by `formula`
    from `fixture_xlsx`, recursively following referenced fixture formulas and dynamically
    resolved `OFFSET`/`INDIRECT` targets so exported minimized regression JSONL cases
    execute identically offline with `fixture: None`.
    """
    setup_items, hidden_rows, _ = extract_fixture_setup_with_meta(
        formula,
        fixture_xlsx,
        default_sheet=default_sheet,
        target_cell=target_cell,
    )
    return setup_items, hidden_rows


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
                    is_pos = is_position_sensitive_formula(cf)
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
                            "isolated": is_pos,
                            "position_sensitive": is_pos,
                            "volatile": False,
                            "tol_class": tol_class_for_functions(funcs),
                            "tags": ["shrink"] + (["position_sensitive"] if is_pos else []),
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


def _merge_setup_items(
    extracted: List[Dict[str, Any]],
    explicit: Optional[Sequence[Dict[str, Any]]],
) -> List[Dict[str, Any]]:
    by_key: Dict[Tuple[str, str], Dict[str, Any]] = {}
    for item in extracted:
        key = (str(item.get("sheet") or "Eval").upper(), str(item.get("cell") or "").upper().replace("$", ""))
        by_key[key] = item
    for item in explicit or ():
        key = (str(item.get("sheet") or "Eval").upper(), str(item.get("cell") or "").upper().replace("$", ""))
        by_key[key] = item
    merged = list(by_key.values())
    merged.sort(key=lambda x: (str(x.get("sheet") or "Eval"), parse_a1(str(x["cell"]))))
    return merged


def verify_standalone_reproduction(
    rec: Dict[str, Any],
    dyn_meta: Dict[str, Any],
    *,
    formula_diff_exe: Optional[Path] = None,
    replay_verifier: Optional[Callable[[Dict[str, Any]], Tuple[bool, Optional[Dict[str, Any]], str]]] = None,
) -> Tuple[bool, Optional[Dict[str, Any]], str]:
    """Independently verify that a shrunk regression record can replay standalone (without
    an external fixture) before marking it `standalone_reproducible = True`.
    """
    if replay_verifier is not None:
        return replay_verifier(rec)

    if formula_diff_exe is not None and formula_diff_exe.exists():
        with tempfile.TemporaryDirectory(prefix="cellan_shrink_replay_") as td:
            tmp_dir = Path(td)
            c_path = tmp_dir / "replay_case.jsonl"
            o_path = tmp_dir / "replay_actual.jsonl"
            write_jsonl(c_path, [rec])
            proc = subprocess.run(
                [
                    str(formula_diff_exe),
                    "eval-batch",
                    "--cases",
                    str(c_path),
                    "--output",
                    str(o_path),
                ],
                capture_output=True,
                text=True,
            )
            if proc.returncode != 0 or not o_path.exists():
                return False, None, f"standalone_replay_exec_failed:{proc.returncode}"
            rows = read_jsonl(o_path)
            if not rows:
                return False, None, "standalone_replay_empty"
            row = rows[0]
            if row.get("status") != "ok":
                return False, None, f"standalone_replay_status:{row.get('status')}"
            actual = normalize_value(row.get("result"))
            tol_class = rec.get("tol_class", "default")
            abs_tol = rec.get("abs_tol")
            rel_tol = rec.get("rel_tol")
            expected = rec.get("expected")
            observed = rec.get("observed_cellan_at_discovery")
            if expected is not None:
                out_exp, _, _ = compare_values(actual, expected, tol_class=tol_class, abs_tol=abs_tol, rel_tol=rel_tol)
                if out_exp == "MATCH":
                    return True, actual, "standalone_replay_matches_expected"
            if observed is not None:
                out_obs, _, _ = compare_values(actual, observed, tol_class=tol_class, abs_tol=abs_tol, rel_tol=rel_tol)
                if out_obs == "MATCH":
                    return True, actual, "standalone_replay_matches_observed"
            return False, actual, "standalone_replay_mismatch"

    if dyn_meta.get("unresolved_dynamic_refs"):
        return False, None, f"unresolved_dynamic_refs:{','.join(dyn_meta['unresolved_dynamic_refs'])}"
    return True, None, "inputs_encapsulated"


def export_regression_fixtures(
    minimized: List[Dict[str, Any]],
    out_path: Path,
    fixture_xlsx: Optional[Path] = None,
    *,
    formula_diff_exe: Optional[Path] = None,
    replay_verifier: Optional[Callable[[Dict[str, Any]], Tuple[bool, Optional[Dict[str, Any]], str]]] = None,
    include_non_standalone: bool = False,
) -> Dict[str, Any]:
    """Export self-contained minimized reproducers in Schema v1 format with `setup`
    (auto-extracted from `fixture_xlsx`, including dynamic `OFFSET`/`INDIRECT` targets),
    `expected` oracle values, lexical literal-preserving deduplication, and standalone
    replay verification ready for offline `crates/core/tests/formula_diff_regression.rs`.
    """
    reg_cases: List[Dict[str, Any]] = []
    skipped_non_standalone: List[Dict[str, Any]] = []
    seen_keys: Set[str] = set()

    for m in minimized:
        if m.get("expected") is None:
            continue
        fm = strip_outer_parens(m["minimized_formula"])
        sheet = str(m.get("sheet") or "Eval")
        cell = str(m.get("cell") or "A1")
        date_system = m.get("date_system")
        extracted_setup, extracted_hidden, dyn_meta = extract_fixture_setup_with_meta(
            fm,
            fixture_xlsx,
            default_sheet=sheet,
            target_cell=cell,
        )
        explicit_setup = m.get("setup") if m.get("setup") is not None else m.get("inputs")
        setup_items = _merge_setup_items(extracted_setup, explicit_setup)
        hidden_rows = list(extracted_hidden)
        if m.get("hidden_rows"):
            hidden_rows.extend(m["hidden_rows"])

        dedup_key = regression_dedup_key(
            fm,
            m["expected"],
            setup_items,
            hidden_rows,
            sheet=sheet,
            cell=cell,
            date_system=date_system,
        )
        if dedup_key in seen_keys:
            continue
        seen_keys.add(dedup_key)

        funcs = extract_functions(fm)
        p_fn = funcs[0] if funcs else m["function"]
        is_arr = m["expected"].get("type") == "array"
        t_class = tol_class_for_functions(funcs)
        abs_tol, rel_tol = TOLERANCE_BY_CLASS.get(t_class, (1e-12, 1e-9))
        pos_sensitive = is_position_sensitive_formula(fm)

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
            "sheet": sheet,
            "cell": cell,
            "isolated": bool(setup_items or hidden_rows or pos_sensitive or sheet.lower() != "eval" or cell.upper().replace("$", "") != "A1"),
            "position_sensitive": bool(pos_sensitive),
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
        if date_system:
            rec["date_system"] = date_system
        if dyn_meta.get("has_dynamic_ref"):
            rec["tags"].append("dynamic_ref")
            rec["dynamic_ref_meta"] = dyn_meta

        repro_ok, replayed_val, repro_reason = verify_standalone_reproduction(
            rec,
            dyn_meta,
            formula_diff_exe=formula_diff_exe,
            replay_verifier=replay_verifier,
        )
        rec["standalone_reproducible"] = bool(repro_ok)
        rec["standalone_check"] = repro_reason
        if replayed_val is not None:
            rec["standalone_replay_result"] = replayed_val

        if not repro_ok and not include_non_standalone:
            rec["id"] = f"REG-NONSTANDALONE-{len(skipped_non_standalone) + 1:04d}"
            skipped_non_standalone.append(rec)
            continue

        reg_cases.append(rec)

    if out_path.suffix.lower() == ".jsonl":
        write_jsonl(out_path, reg_cases)
    else:
        write_json(out_path, {"schema_version": 1, "count": len(reg_cases), "cases": reg_cases})
    if skipped_non_standalone:
        sidecar = out_path.with_name(f"{out_path.stem}.non_standalone.json")
        write_json(
            sidecar,
            {
                "schema_version": 1,
                "count": len(skipped_non_standalone),
                "cases": skipped_non_standalone,
            },
        )
    return {
        "exported_count": len(reg_cases),
        "skipped_non_standalone_count": len(skipped_non_standalone),
        "exported": reg_cases,
        "skipped_non_standalone": skipped_non_standalone,
    }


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
        export_regression_fixtures(
            minimized,
            args.export_regression,
            fixture_xlsx=args.fixture,
            formula_diff_exe=args.formula_diff_exe,
        )
    total_saved = sum(m["reduction_chars"] for m in minimized)
    print(f"[shrink] Minimized {len(minimized)} unique bug buckets (total chars reduced: {total_saved}).")


if __name__ == "__main__":
    main()
