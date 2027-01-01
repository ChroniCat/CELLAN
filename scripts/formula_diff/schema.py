#!/usr/bin/env python3
"""Shared schema, typed value normalization, function metadata, and JSONL I/O
for CELLAN 3-Way formula differential testing (Schema v1).
"""
from __future__ import annotations

import json
import math
import re
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Tuple

# Canonical uppercase Excel/CELLAN error strings
KNOWN_ERRORS = {
    "#NULL!",
    "#DIV/0!",
    "#VALUE!",
    "#REF!",
    "#NAME?",
    "#NUM!",
    "#N/A",
    "#SPILL!",
    "#CALC!",
    "#FIELD!",
    "#GETTING_DATA",
    "#BLOCKED!",
    "#CONNECT!",
    "#UNKNOWN!",
    "#BUSY!",
    "#TIMEOUT!",
}

# Volatile or environment-dependent functions whose values legitimately vary across runs/engines
VOLATILE_FUNCTIONS = {
    "RAND",
    "RANDBETWEEN",
    "RANDARRAY",
    "NOW",
    "TODAY",
    "CELL",
    "INFO",
}

# Functions requiring UI / external resources / pivot tables not reproducible in pure formula batch
EXTERNAL_OR_UI_FUNCTIONS = {
    "IMAGE",
    "DISPIMG",
    "GETPIVOTDATA",
    "HYPERLINK",
}

# Position-sensitive functions that must run in isolated exact-coordinate mode when given 0 args or relative refs
POSITION_SENSITIVE_FUNCTIONS = {
    "ROW",
    "COLUMN",
    "CELL",
    "INFO",
    "OFFSET",
    "INDIRECT",
    "FORMULATEXT",
    "ISFORMULA",
    "SHEET",
    "SHEETS",
    "SUBTOTAL",
    "AGGREGATE",
}

# Dynamic-reference functions whose target cells cannot be inferred solely from static direct cell refs
DYNAMIC_REF_FUNCTIONS = {
    "OFFSET",
    "INDIRECT",
    "SHEET",
    "SHEETS",
    "CELL",
    "INFO",
}

# Functions with required callback/reducer parameter names (distinguished from numeric rate `lambda` in EXPON.DIST)
CALLBACK_PARAM_FUNCTIONS: Dict[str, Tuple[str, ...]] = {
    "MAP": ("lambda",),
    "REDUCE": ("lambda",),
    "SCAN": ("lambda",),
    "BYROW": ("lambda",),
    "BYCOL": ("lambda",),
    "MAKEARRAY": ("lambda",),
    "GROUPBY": ("function",),
    "PIVOTBY": ("function",),
}

# Functions whose primary behavior returns a dynamic array (multi-cell spill)
DYNAMIC_ARRAY_FUNCTIONS = {
    "SEQUENCE",
    "FILTER",
    "SORT",
    "SORTBY",
    "UNIQUE",
    "TAKE",
    "DROP",
    "CHOOSEROWS",
    "CHOOSECOLS",
    "VSTACK",
    "HSTACK",
    "EXPAND",
    "TOCOL",
    "TOROW",
    "WRAPROWS",
    "WRAPCOLS",
    "TRANSPOSE",
    "MUNIT",
    "MMULT",
    "MINVERSE",
    "FREQUENCY",
    "LINEST",
    "LOGEST",
    "TREND",
    "GROWTH",
    "MODE.MULT",
    "TEXTSPLIT",
    "MAKEARRAY",
    "MAP",
    "SCAN",
    "BYROW",
    "BYCOL",
    "GROUPBY",
    "PIVOTBY",
    "RANDARRAY",
    "REGEXEXTRACT",
}

# Functions introduced in Excel 365 / modern Office / WPS extensions that older Excel 2021 or WPS builds may return #NAME? for
MODERN_OR_EXTENSION_FUNCTIONS = {
    # Excel 365 (post-2021)
    "TEXTBEFORE",
    "TEXTAFTER",
    "TEXTSPLIT",
    "VSTACK",
    "HSTACK",
    "TOROW",
    "TOCOL",
    "WRAPROWS",
    "WRAPCOLS",
    "TAKE",
    "DROP",
    "CHOOSEROWS",
    "CHOOSECOLS",
    "EXPAND",
    "LAMBDA",
    "MAP",
    "REDUCE",
    "SCAN",
    "BYROW",
    "BYCOL",
    "MAKEARRAY",
    "ISOMITTED",
    "GROUPBY",
    "PIVOTBY",
    "PERCENTOF",
    "REGEXTEST",
    "REGEXEXTRACT",
    "REGEXREPLACE",
    "VALUETOTEXT",
    "ARRAYTOTEXT",
    "IMAGE",
    # Excel 2021 / dynamic array / newer compat that older WPS or Excel may lack
    "XLOOKUP",
    "XMATCH",
    "FILTER",
    "SORT",
    "SORTBY",
    "UNIQUE",
    "SEQUENCE",
    "RANDARRAY",
    "LET",
    "SINGLE",
    # Regional / WPS / East-Asian / legacy extensions
    "DATESTRING",
    "NUMBERSTRING",
    "RMB",
    "WIDECHAR",
    "DBCS",
    "JIS",
    "ASC",
    "BAHTTEXT",
    "DISPIMG",
    "LEFTB",
    "RIGHTB",
    "MIDB",
    "LENB",
    "FINDB",
    "SEARCHB",
    "REPLACEB",
}

# Empirically verified unsupported function sets by engine build (for nested masked-#NAME? arbitration)
EXCEL_2021_UNSUPPORTED_FUNCTIONS = {
    "BYCOL", "BYROW", "CHOOSECOLS", "CHOOSEROWS", "DISPIMG", "DROP", "EXPAND",
    "GROUPBY", "HSTACK", "IMAGE", "ISOMITTED", "JIS", "LAMBDA", "MAKEARRAY",
    "MAP", "PERCENTOF", "PIVOTBY", "REDUCE", "REGEXEXTRACT", "REGEXREPLACE",
    "REGEXTEST", "RMB", "SCAN", "TAKE", "TEXTAFTER", "TEXTBEFORE", "TEXTSPLIT",
    "TOCOL", "TOROW", "VSTACK", "WIDECHAR", "WRAPCOLS", "WRAPROWS",
}

WPS_29690_UNSUPPORTED_FUNCTIONS = {
    "BETA.DIST", "BETA.INV", "CEILING.PRECISE", "CHISQ.DIST.RT", "CHISQ.INV.RT",
    "CHISQ.TEST", "COMBINA", "CONFIDENCE.NORM", "CONFIDENCE.T", "DBCS", "DISPIMG",
    "EFFECT", "ERF.PRECISE", "ERFC.PRECISE", "EXPON.DIST", "F.DIST", "F.DIST.RT",
    "F.INV", "F.INV.RT", "F.TEST", "FLOOR.MATH", "FLOOR.PRECISE", "FORECAST.ETS",
    "FORECAST.ETS.CONFINT", "FORECAST.ETS.SEASONALITY", "FORECAST.ETS.STAT",
    "FORECAST.LINEAR", "GAMMA", "GAMMA.DIST", "GAMMA.INV", "GAUSS", "HYPGEOM.DIST",
    "INTRATE", "ISO.CEILING", "JIS", "LOGNORM.DIST", "LOGNORM.INV", "MODE.SNGL",
    "MUNIT", "NEGBINOM.DIST", "NOMINAL", "PERMUTATIONA", "PHI", "POISSON.DIST",
    "PRICEDISC", "QUARTILE.EXC", "QUARTILE.INC", "RECEIVED", "REGEXEXTRACT",
    "REGEXREPLACE", "REGEXTEST", "SKEW.P", "T.DIST", "T.DIST.2T", "T.DIST.RT",
    "T.INV", "T.INV.2T", "TBILLEQ", "TBILLPRICE", "TBILLYIELD", "WEIBULL.DIST",
    "YIELDDISC", "YIELDMAT", "Z.TEST",
}


def unsupported_functions_for_engine(engine: str, meta: Optional[Dict[str, Any]] = None) -> set:
    """Return known unsupported function set for the recorded engine build."""
    build_num: Optional[int] = None
    if meta:
        raw_b = meta.get("build") or ""
        if not raw_b and meta.get("engine_version"):
            parts = str(meta["engine_version"]).split(".")
            if parts:
                raw_b = parts[-1]
        m = re.search(r"(\d+)", str(raw_b))
        if m:
            build_num = int(m.group(1))
    eng = engine.lower()
    if eng == "excel":
        if build_num is None or build_num <= 20326:
            return set(EXCEL_2021_UNSUPPORTED_FUNCTIONS)
        return set()
    if eng == "wps":
        if build_num is None or build_num <= 29690:
            return set(WPS_29690_UNSUPPORTED_FUNCTIONS)
        return set()
    return set()


# Iterative root-finding / inverse distribution / special functions using looser 1e-7 tolerance
ITERATIVE_TOL_FUNCTIONS = {
    "IRR",
    "XIRR",
    "MIRR",
    "RATE",
    "YIELD",
    "YIELDMAT",
    "YIELDDISC",
    "ODDFYIELD",
    "ODDLYIELD",
    "ODDFPRICE",
    "ODDLPRICE",
    "PRICE",
    "DURATION",
    "MDURATION",
    "BETA.DIST",
    "BETA.INV",
    "BETADIST",
    "BETAINV",
    "BINOM.INV",
    "CRITBINOM",
    "CHISQ.DIST",
    "CHISQ.DIST.RT",
    "CHISQ.INV",
    "CHISQ.INV.RT",
    "CHIDIST",
    "CHIINV",
    "CHISQ.TEST",
    "CHITEST",
    "F.DIST",
    "F.DIST.RT",
    "F.INV",
    "F.INV.RT",
    "FDIST",
    "FINV",
    "F.TEST",
    "FTEST",
    "GAMMA",
    "GAMMA.DIST",
    "GAMMA.INV",
    "GAMMADIST",
    "GAMMAINV",
    "GAMMALN",
    "GAMMALN.PRECISE",
    "LOGNORM.DIST",
    "LOGNORM.INV",
    "LOGNORMDIST",
    "LOGINV",
    "NORM.DIST",
    "NORM.INV",
    "NORM.S.DIST",
    "NORM.S.INV",
    "NORMDIST",
    "NORMINV",
    "NORMSDIST",
    "NORMSINV",
    "T.DIST",
    "T.DIST.2T",
    "T.DIST.RT",
    "T.INV",
    "T.INV.2T",
    "TDIST",
    "TINV",
    "T.TEST",
    "TTEST",
    "Z.TEST",
    "ZTEST",
    "ERF",
    "ERF.PRECISE",
    "ERFC",
    "ERFC.PRECISE",
    "BESSELI",
    "BESSELJ",
    "BESSELK",
    "BESSELY",
    "FORECAST.ETS",
    "FORECAST.ETS.CONFINT",
    "FORECAST.ETS.SEASONALITY",
    "FORECAST.ETS.STAT",
    "LINEST",
    "LOGEST",
    "GROWTH",
    "TREND",
    "MINVERSE",
    "MDETERM",
    "HYPGEOM.DIST",
    "HYPGEOMDIST",
    "NEGBINOM.DIST",
    "NEGBINOMDIST",
    "POISSON",
    "POISSON.DIST",
    "WEIBULL",
    "WEIBULL.DIST",
    "CONFIDENCE",
    "CONFIDENCE.NORM",
    "CONFIDENCE.T",
}

# Financial & core spreadsheet high-priority functions for root-cause ranking
FINANCIAL_HIGH_PRIORITY = {
    "SUM": 100,
    "SUMIF": 98,
    "SUMIFS": 99,
    "SUMPRODUCT": 97,
    "IF": 98,
    "IFERROR": 96,
    "IFS": 92,
    "VLOOKUP": 99,
    "HLOOKUP": 90,
    "XLOOKUP": 97,
    "INDEX": 96,
    "MATCH": 96,
    "XMATCH": 92,
    "COUNT": 94,
    "COUNTA": 94,
    "COUNTIF": 95,
    "COUNTIFS": 96,
    "AVERAGE": 94,
    "AVERAGEIF": 90,
    "AVERAGEIFS": 91,
    "MAX": 92,
    "MIN": 92,
    "MAXIFS": 88,
    "MINIFS": 88,
    "SUBTOTAL": 95,
    "AGGREGATE": 90,
    "ROUND": 95,
    "ROUNDUP": 90,
    "ROUNDDOWN": 90,
    "INT": 88,
    "TRUNC": 85,
    "ABS": 88,
    "MOD": 86,
    "NPV": 93,
    "XNPV": 93,
    "IRR": 93,
    "XIRR": 93,
    "PMT": 92,
    "PV": 90,
    "FV": 90,
    "NPER": 88,
    "RATE": 88,
    "IPMT": 86,
    "PPMT": 86,
    "SLN": 84,
    "SYD": 82,
    "DDB": 82,
    "DATE": 94,
    "EDATE": 90,
    "EOMONTH": 92,
    "DATEDIF": 90,
    "YEARFRAC": 88,
    "YEAR": 90,
    "MONTH": 90,
    "DAY": 90,
    "DAYS": 86,
    "NETWORKDAYS": 86,
    "WORKDAY": 86,
    "TEXT": 94,
    "VALUE": 90,
    "LEFT": 88,
    "RIGHT": 88,
    "MID": 88,
    "LEN": 86,
    "FIND": 86,
    "SEARCH": 86,
    "SUBSTITUTE": 88,
    "TRIM": 86,
    "CONCAT": 86,
    "CONCATENATE": 86,
    "TEXTJOIN": 88,
    "FILTER": 92,
    "SORT": 91,
    "SORTBY": 89,
    "UNIQUE": 91,
    "OFFSET": 90,
    "INDIRECT": 89,
    "LET": 88,
    "LAMBDA": 85,
    "AND": 90,
    "OR": 90,
    "NOT": 88,
    "ISBLANK": 88,
    "ISNUMBER": 88,
    "ISERROR": 88,
    "ISNA": 88,
    "RANK": 85,
    "RANK.EQ": 85,
    "STDEV": 84,
    "STDEV.S": 84,
    "STDEV.P": 84,
    "MEDIAN": 84,
    "PERCENTILE": 82,
    "PERCENTILE.INC": 82,
}

LOCALE_SENSITIVE_FUNCTIONS = {
    "TEXT",
    "VALUE",
    "DATEVALUE",
    "TIMEVALUE",
    "DOLLAR",
    "FIXED",
    "RMB",
    "NUMBERSTRING",
    "DATESTRING",
    "BAHTTEXT",
    "ASC",
    "DBCS",
    "WIDECHAR",
    "JIS",
    "LEFTB",
    "RIGHTB",
    "MIDB",
    "LENB",
    "FINDB",
    "SEARCHB",
    "REPLACEB",
    "CHAR",
    "CODE",
}

TOLERANCE_BY_CLASS: Dict[str, Tuple[float, float]] = {
    "exact": (0.0, 0.0),
    "default": (1e-12, 1e-9),
    "iterative": (1e-9, 1e-7),
}


def tol_class_for_functions(funcs: Iterable[str]) -> str:
    for fn in funcs:
        if fn.upper() in ITERATIVE_TOL_FUNCTIONS:
            return "iterative"
    return "default"


def priority_weight(func_name: str) -> int:
    return FINANCIAL_HIGH_PRIORITY.get(func_name.upper(), 50)


def normalize_number(val: float) -> Dict[str, Any]:
    if not math.isfinite(val):
        if math.isnan(val):
            return {"type": "nonfinite", "value": "NaN"}
        return {"type": "nonfinite", "value": "Inf" if val > 0 else "-Inf"}
    if val == 0.0:
        val = 0.0  # normalize -0.0 -> 0.0
    return {"type": "number", "value": float(val)}


def make_blank() -> Dict[str, Any]:
    return {"type": "blank", "value": None}


def make_number(v: float) -> Dict[str, Any]:
    return normalize_number(float(v))


def make_string(s: str) -> Dict[str, Any]:
    return {"type": "string", "value": str(s)}


def make_bool(b: bool) -> Dict[str, Any]:
    return {"type": "boolean", "value": bool(b)}


def make_error(code: str, detail: Optional[str] = None) -> Dict[str, Any]:
    obj: Dict[str, Any] = {"type": "error", "value": code.strip().upper()}
    if detail:
        obj["detail"] = detail
    return obj


def normalize_value(v: Any) -> Dict[str, Any]:
    """Normalize any ValueObj or raw Python primitive into canonical Schema v1 ValueObj."""
    if v is None:
        return make_blank()
    if isinstance(v, dict):
        t = v.get("type")
        if t == "blank":
            return make_blank()
        if t == "number":
            raw = v.get("value")
            if raw is None:
                return make_blank()
            return normalize_number(float(raw))
        if t == "nonfinite":
            return {"type": "nonfinite", "value": str(v.get("value", "NaN"))}
        if t == "string":
            return {"type": "string", "value": "" if v.get("value") is None else str(v.get("value"))}
        if t == "boolean":
            return {"type": "boolean", "value": bool(v.get("value"))}
        if t == "error":
            err = str(v.get("value", "#VALUE!")).strip().upper()
            out: Dict[str, Any] = {"type": "error", "value": err}
            if v.get("detail"):
                out["detail"] = v["detail"]
            return out
        if t == "lambda":
            return {"type": "lambda", "value": str(v.get("value", "<LAMBDA>"))}
        if t == "uncalculated":
            return {"type": "uncalculated", "value": None}
        if t == "array":
            rows_data = v.get("value") or []
            norm_rows = [[normalize_value(cell) for cell in row] for row in rows_data]
            r = len(norm_rows)
            c = len(norm_rows[0]) if r > 0 else 0
            if r == 1 and c == 1:
                return norm_rows[0][0]
            return {"type": "array", "rows": r, "cols": c, "value": norm_rows}
        # Fallback if dict is unrecognized
        return {"type": str(t or "unknown"), "value": v.get("value")}
    if isinstance(v, bool):
        return make_bool(v)
    if isinstance(v, (int, float)):
        return normalize_number(float(v))
    if isinstance(v, str):
        up = v.strip().upper()
        if up in KNOWN_ERRORS:
            return make_error(up)
        return make_string(v)
    return make_string(str(v))


def ensure_leading_eq(formula: str) -> str:
    f = formula.strip()
    if not f.startswith("="):
        return "=" + f
    return f


def strip_leading_eq(formula: str) -> str:
    f = formula.strip()
    return f[1:] if f.startswith("=") else f


_FUNC_CALL_RE = re.compile(
    r'"(?:[^"]|"")*"|\'(?:[^\']|\'\')*\'|([A-Za-z_][A-Za-z0-9_.]*)\s*\('
)


def extract_functions(formula: str) -> List[str]:
    """Extract unique uppercase function names invoked in a formula (ignoring string/sheet literals)."""
    found: List[str] = []
    seen = set()
    for m in _FUNC_CALL_RE.finditer(formula):
        fn = m.group(1)
        if fn:
            up = re.sub(r"^(?:_XLFN\.|_XLWS\.|_XLPM\.)+", "", fn.upper())
            if up and up not in seen:
                seen.add(up)
                found.append(up)
    return found


def write_jsonl(path: Path, records: Iterable[Dict[str, Any]]) -> int:
    path.parent.mkdir(parents=True, exist_ok=True)
    count = 0
    with path.open("w", encoding="utf-8", newline="\n") as f:
        for rec in records:
            f.write(json.dumps(rec, ensure_ascii=False, separators=(",", ":")) + "\n")
            count += 1
    return count


def read_jsonl(path: Path) -> List[Dict[str, Any]]:
    rows: List[Dict[str, Any]] = []
    with path.open("r", encoding="utf-8-sig") as f:
        for line in f:
            s = line.strip()
            if not s:
                continue
            rows.append(json.loads(s))
    return rows


def write_json(path: Path, obj: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(obj, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def read_json(path: Path) -> Any:
    return json.loads(path.read_text(encoding="utf-8-sig"))


_QUOTED_LIT_RE = re.compile(r'"(?:[^"]|"")*"|\'(?:[^\']|\'\')*\'')
_DOUBLE_QUOTED_RE = re.compile(r'"((?:[^"]|"")*)"')
_SINGLE_CALL_RE = re.compile(r"(?<![A-Za-z0-9_.])(?:_XLFN\.|_XLWS\.)?SINGLE\s*\(", re.IGNORECASE)
_ZERO_ARG_POS_FN_RE = re.compile(
    r"(?<![A-Za-z0-9_.])(?:_XLFN\.|_XLWS\.)?(?:ROW|COLUMN|SHEET)\s*\(\s*\)",
    re.IGNORECASE,
)
_ONE_ARG_CELL_RE = re.compile(
    r"(?<![A-Za-z0-9_.])(?:_XLFN\.|_XLWS\.)?CELL\s*\([^,)]*\)",
    re.IGNORECASE,
)
_INDIRECT_CALL_RE = re.compile(
    r"(?<![A-Za-z0-9_.])(?:_XLFN\.|_XLWS\.)?INDIRECT\s*\(",
    re.IGNORECASE,
)
_REL_R1C1_RE = re.compile(r"(?:R\[|C\[|\bRC(?![0-9]))", re.IGNORECASE)
_QUALIFIED_REF_RE = re.compile(
    r'(?:[A-Za-z_][A-Za-z0-9_.]*|""|\'\')!(?:\$?[A-Za-z]{1,3}\$?\d+(?::\$?[A-Za-z]{1,3}\$?\d+)?)',
)
_UNQUALIFIED_A1_RE = re.compile(
    r"(?<![A-Za-z0-9_!.$])\$?([A-Za-z]{1,3})\$?([1-9][0-9]*)(?![A-Za-z0-9_.(])"
)


def is_position_sensitive_formula(formula: str) -> bool:
    """Return True if evaluating `formula` at a different sheet/row/col can change its result.

    Covers implicit intersection (`@` / `SINGLE()`), 0-arg `ROW()`/`COLUMN()`/`SHEET()`,
    1-arg `CELL(...)`, active-sheet or relative-R1C1 `INDIRECT(...)`, and unqualified cell
    references on the active sheet. String literals and quoted sheet names are ignored.
    """
    stripped = _QUOTED_LIT_RE.sub('""', formula)
    if "@" in stripped:
        return True
    if _SINGLE_CALL_RE.search(stripped):
        return True
    if _ZERO_ARG_POS_FN_RE.search(stripped):
        return True
    if _ONE_ARG_CELL_RE.search(stripped):
        return True
    if _INDIRECT_CALL_RE.search(stripped):
        lits = [m.replace('""', '"') for m in _DOUBLE_QUOTED_RE.findall(formula)]
        if not lits or any(("!" not in lit) or _REL_R1C1_RE.search(lit) for lit in lits):
            return True
    no_qual = _QUALIFIED_REF_RE.sub(" ", stripped)
    for m in _UNQUALIFIED_A1_RE.finditer(no_qual):
        col_s, row_s = m.group(1).upper(), int(m.group(2))
        if row_s <= 1048576 and (len(col_s) < 3 or col_s <= "XFD"):
            return True
    return False


def _is_non_default_target_coord(sheet: Optional[str], cell: Optional[str]) -> bool:
    if sheet is not None and sheet.strip() and sheet.strip().lower() != "eval":
        return True
    if cell is not None and cell.strip():
        norm_cell = cell.strip().upper().replace("$", "")
        if norm_cell != "A1":
            return True
    return False


def split_top_level_call_args(formula: str) -> Tuple[str, List[str]]:
    """Parse `=FN(arg0, arg1, ...)` into `(FN_UPPER, [raw_arg0, ...])`, preserving empty args."""
    s = strip_leading_eq(formula).strip()
    m = re.match(r"^([A-Za-z_][A-Za-z0-9_.]*)\s*\(", s)
    if not m or not s.endswith(")"):
        raise ValueError(f"Not a top-level function call: {formula!r}")
    fn = re.sub(r"^(?:_XLFN\.|_XLWS\.|_XLPM\.)+", "", m.group(1).upper())
    body = s[m.end() : -1]
    if not body.strip():
        return fn, []
    args: List[str] = []
    buf: List[str] = []
    depth_paren = 0
    depth_brace = 0
    in_dquote = False
    in_squote = False
    i = 0
    while i < len(body):
        ch = body[i]
        if in_dquote:
            buf.append(ch)
            if ch == '"':
                if i + 1 < len(body) and body[i + 1] == '"':
                    buf.append('"')
                    i += 2
                    continue
                in_dquote = False
            i += 1
            continue
        if in_squote:
            buf.append(ch)
            if ch == "'":
                if i + 1 < len(body) and body[i + 1] == "'":
                    buf.append("'")
                    i += 2
                    continue
                in_squote = False
            i += 1
            continue
        if ch == '"':
            in_dquote = True
            buf.append(ch)
        elif ch == "'":
            in_squote = True
            buf.append(ch)
        elif ch == "(":
            depth_paren += 1
            buf.append(ch)
        elif ch == ")":
            depth_paren -= 1
            buf.append(ch)
        elif ch == "{":
            depth_brace += 1
            buf.append(ch)
        elif ch == "}":
            depth_brace -= 1
            buf.append(ch)
        elif ch == "," and depth_paren == 0 and depth_brace == 0:
            args.append("".join(buf).strip())
            buf = []
        else:
            buf.append(ch)
        i += 1
    args.append("".join(buf).strip())
    return fn, args


def resolve_sweep_param_plan(entry: Dict[str, Any]) -> Dict[str, Any]:
    """Compute positional argument slots for sweep generation, preserving leading
    optional prefix slots (e.g. `REDUCE([initial_value],array,lambda)`) and trailing
    required callback parameters (e.g. `MAP(array1,[array2,…],lambda)`).
    """
    fn = entry["name"].upper()
    params = entry.get("params") or []
    if not params:
        return {
            "baseline_slots": [],
            "optional_slots": None,
            "omitted_prefix_slots": None,
            "injectable_indices": [],
        }

    req_indices = [i for i, p in enumerate(params) if not p["optional"]]
    if not req_indices:
        baseline_slots = [params[0]]
        optional_slots = params[:2] if len(params) >= 2 else None
        omitted_prefix_slots = None
    elif fn == "IF":
        baseline_slots = list(params[:2])
        optional_slots = list(params[:3]) if len(params) >= 3 else None
        omitted_prefix_slots = None
    else:
        last_req = req_indices[-1]
        baseline_slots = []
        skipped_mid_opt_indices: List[int] = []
        has_leading_nonvar_opt = False
        for i in range(last_req + 1):
            p = params[i]
            if p["optional"] and p["variadic"]:
                # Middle variadic optional (e.g. `[array2,…]` in `MAP(array1,[array2,…],lambda)`)
                skipped_mid_opt_indices.append(i)
                continue
            if p["optional"] and i < req_indices[0]:
                has_leading_nonvar_opt = True
            baseline_slots.append(p)

        omitted_prefix_slots = list(baseline_slots) if has_leading_nonvar_opt else None
        paired_variadic_fns = {
            "IFS", "SWITCH", "GETPIVOTDATA", "SUMIFS", "COUNTIFS",
            "AVERAGEIFS", "MAXIFS", "MINIFS", "SORTBY",
        }
        if skipped_mid_opt_indices:
            # Include the first skipped middle optional slot right before trailing required params
            first_mid = skipped_mid_opt_indices[0]
            optional_slots = []
            for i in range(last_req + 1):
                p = params[i]
                if p["optional"] and p["variadic"] and i != first_mid:
                    continue
                optional_slots.append(p)
        elif len(params) > last_req + 1 and fn not in paired_variadic_fns:
            optional_slots = list(baseline_slots) + [params[last_req + 1]]
        else:
            optional_slots = None

    injectable_indices = [
        idx
        for idx, slot in enumerate(baseline_slots[:3])
        if not slot.get("is_callback")
    ]
    return {
        "baseline_slots": baseline_slots,
        "optional_slots": optional_slots,
        "omitted_prefix_slots": omitted_prefix_slots,
        "injectable_indices": injectable_indices,
    }


def validate_sweep_call(entry: Dict[str, Any], formula: str) -> Optional[str]:
    """Validate that a generated sweep call satisfies arity and required callback presence.
    Returns `None` when valid, or an error description string on violation.
    """
    fn = entry["name"].upper()
    params = entry.get("params") or []
    try:
        call_fn, args = split_top_level_call_args(formula)
    except ValueError as exc:
        return str(exc)
    if call_fn != fn:
        return f"Expected call to {fn}, got {call_fn}"

    req_params = [p for p in params if not p["optional"]]
    has_variadic = any(p["variadic"] for p in params)
    has_leading_nonvar_opt = bool(
        params and params[0]["optional"] and not params[0]["variadic"] and req_params
    )

    if has_leading_nonvar_opt:
        min_arity = len(params) if not has_variadic else (max(i for i, p in enumerate(params) if not p["optional"]) + 1)
    else:
        min_arity = len(req_params)
    if fn == "IF":
        min_arity = 2

    if len(args) < min_arity:
        return f"{fn} has {len(args)} args, expected at least {min_arity}: {formula}"
    if not has_variadic and len(args) > len(params):
        return f"{fn} has {len(args)} args, expected at most {len(params)}: {formula}"

    # Required non-leading-optional slots must not be empty
    if has_leading_nonvar_opt:
        for i, p in enumerate(params[: len(args)]):
            if not p["optional"] and not args[i]:
                return f"{fn} missing required arg {i} ({p['name']}): {formula}"

    # Validate callback presence & LAMBDA parameter arity
    if fn in ("REDUCE", "SCAN", "MAP", "BYROW", "BYCOL", "MAKEARRAY"):
        cb = args[-1] if args else ""
        try:
            cb_fn, cb_args = split_top_level_call_args("=" + cb)
        except ValueError:
            return f"{fn} trailing callback is not a LAMBDA call: {cb!r} in {formula}"
        if cb_fn != "LAMBDA":
            return f"{fn} trailing callback must be LAMBDA, got {cb_fn}: {formula}"
        if fn in ("REDUCE", "SCAN", "MAKEARRAY"):
            expected_lam_args = 3  # 2 params + body
        elif fn in ("BYROW", "BYCOL"):
            expected_lam_args = 2  # 1 param + body
        else:  # MAP: N arrays -> N params + body
            expected_lam_args = len(args)  # (len(args) - 1) params + 1 body
        if len(cb_args) != expected_lam_args:
            return (
                f"{fn} LAMBDA arity mismatch: expected {expected_lam_args} args "
                f"({expected_lam_args - 1} params + body), got {len(cb_args)} in {formula}"
            )
    elif fn == "GROUPBY":
        if len(args) < 3 or not args[2]:
            return f"GROUPBY missing required function reducer at arg 2: {formula}"
    elif fn == "PIVOTBY":
        if len(args) < 4 or not args[3]:
            return f"PIVOTBY missing required function reducer at arg 3: {formula}"

    return None


def parse_fncat_catalog(repo_root: Path) -> List[Dict[str, Any]]:
    """Parse crates/core/src/formula/fncat.rs to extract all documented functions,
    categories, and argument signatures.
    """
    fncat_path = repo_root / "crates" / "core" / "src" / "formula" / "fncat.rs"
    text = fncat_path.read_text(encoding="utf-8")

    # Parse TABLE
    table_part = text.split("static TABLE")[1].split("];")[0]
    table_cats: Dict[str, str] = {}
    for name, cat in re.findall(r'\("([A-Z0-9_.]+)",\s*"([^"]+)"\)', table_part):
        table_cats[name] = cat

    # Parse RULES
    rules_part = text.split("static RULES")[1].split("];")[0]
    rules: List[Tuple[str, str]] = re.findall(r'\("([A-Z0-9_.]+)",\s*"([^"]+)"\)', rules_part)

    def get_cat(fn: str) -> str:
        if fn in table_cats:
            return table_cats[fn]
        for prefix, cat in rules:
            if fn.startswith(prefix):
                return cat
        return "其他"

    # Parse DOCS
    docs_part = text.split("static DOCS")[1].split("];")[0]
    entries: List[Dict[str, Any]] = []
    for name, sig, desc in re.findall(r'\("([A-Z0-9_.]+)",\s*"([^"]+)",\s*"([^"]+)"\)', docs_part):
        # Parse parameter list inside parens
        m = re.match(r"^[A-Z0-9_.]+\((.*)\)$", sig)
        raw_params = m.group(1).strip() if m else ""
        params = _parse_sig_params(raw_params, fn_name=name)
        req_indices = [i for i, p in enumerate(params) if not p["optional"]]
        has_opt_prefix = bool(
            req_indices and any(params[i]["optional"] for i in range(req_indices[-1]))
        )
        has_req_trailing_cb = bool(req_indices and params[req_indices[-1]]["is_callback"])
        entries.append(
            {
                "name": name,
                "category": get_cat(name),
                "signature": sig,
                "description": desc,
                "params": params,
                "has_optional_prefix": has_opt_prefix,
                "has_required_trailing_callback": has_req_trailing_cb,
                "volatile": name in VOLATILE_FUNCTIONS,
                "is_array": name in DYNAMIC_ARRAY_FUNCTIONS,
                "modern_or_ext": name in MODERN_OR_EXTENSION_FUNCTIONS,
                "external_or_ui": name in EXTERNAL_OR_UI_FUNCTIONS,
                "tol_class": "iterative" if name in ITERATIVE_TOL_FUNCTIONS else "default",
            }
        )
    return entries


def _parse_sig_params(raw: str, fn_name: str = "") -> List[Dict[str, Any]]:
    if not raw:
        return []
    cb_names = CALLBACK_PARAM_FUNCTIONS.get(fn_name.upper(), ())
    parts = [p.strip() for p in raw.split(",") if p.strip()]
    params: List[Dict[str, Any]] = []
    for p in parts:
        variadic = "…" in p or "..." in p
        cleaned = p.replace("…", "").replace("...", "").strip()
        optional = cleaned.startswith("[") or cleaned.endswith("]")
        cleaned = cleaned.strip("[] ").strip()
        if not cleaned and variadic:
            if params:
                params[-1]["variadic"] = True
            continue
        params.append(
            {
                "name": cleaned,
                "optional": optional,
                "variadic": variadic,
                "is_callback": cleaned.lower() in cb_names,
            }
        )
    return params


def col_to_letters(n: int) -> str:
    """1-based column index to Excel column letters (1 -> A, 27 -> AA)."""
    out = []
    while n > 0:
        n, rem = divmod(n - 1, 26)
        out.append(chr(65 + rem))
    return "".join(reversed(out))


def letters_to_col(s: str) -> int:
    n = 0
    for ch in s.upper():
        n = n * 26 + (ord(ch) - 64)
    return n


def parse_a1(addr: str) -> Tuple[int, int]:
    """Return (1-based row, 1-based col) from A1 address."""
    m = re.fullmatch(r"\$?([A-Za-z]{1,3})\$?(\d+)", addr.strip())
    if not m:
        raise ValueError(f"Invalid A1 address: {addr!r}")
    return int(m.group(2)), letters_to_col(m.group(1))
