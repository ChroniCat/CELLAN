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
        params = _parse_sig_params(raw_params)
        entries.append(
            {
                "name": name,
                "category": get_cat(name),
                "signature": sig,
                "description": desc,
                "params": params,
                "volatile": name in VOLATILE_FUNCTIONS,
                "is_array": name in DYNAMIC_ARRAY_FUNCTIONS,
                "modern_or_ext": name in MODERN_OR_EXTENSION_FUNCTIONS,
                "external_or_ui": name in EXTERNAL_OR_UI_FUNCTIONS,
                "tol_class": "iterative" if name in ITERATIVE_TOL_FUNCTIONS else "default",
            }
        )
    return entries


def _parse_sig_params(raw: str) -> List[Dict[str, Any]]:
    if not raw:
        return []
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
        params.append({"name": cleaned, "optional": optional, "variadic": variadic})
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
