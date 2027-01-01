#!/usr/bin/env python3
"""3-Way Differential Engine & Root-Cause Clusterer (CELLAN vs Excel vs WPS).

Supports:
  1. Batch formula mode (`--mode batch`): compares `actual.jsonl` (CELLAN) against
     `oracle_excel.jsonl` (Excel) and `oracle_wps.jsonl` (WPS), handling Excel 2021 /
     WPS 29690 function complementarity (`#NAME?` arbitration), strict typed comparison,
     tiered numeric tolerances (`exact` / `default` 1e-12/1e-9 / `iterative` 1e-9/1e-7),
     -0.0 normalization, nonfinite interception, dynamic array shape + guard verification,
     locale-sensitive tracking, and financial-priority root-cause bucketing.
  2. Stateful edit-sequence mode (`--mode stateful`): compares step-by-step snapshots
     (`snapshots_cellan.jsonl` vs `snapshots_excel.jsonl` vs `snapshots_wps.jsonl`)
     and flags both 3-way divergences and CELLAN `incremental_matches_full == false`.
"""
from __future__ import annotations

import argparse
import collections
import math
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from schema import (
    TOLERANCE_BY_CLASS,
    extract_functions,
    col_to_letters,
    parse_a1,
    normalize_value,
    priority_weight,
    read_json,
    read_jsonl,
    unsupported_functions_for_engine,
    write_json,
    write_jsonl,
)

# Precision warning bands (slightly above strict tol, below gross value error)
WARN_BAND_BY_CLASS: Dict[str, Tuple[float, float]] = {
    "exact": (0.0, 0.0),
    "default": (1e-8, 1e-6),
    "iterative": (1e-6, 1e-5),
}


def _short_val(v: Optional[Dict[str, Any]]) -> str:
    if v is None:
        return "null"
    t = v.get("type")
    if t == "blank":
        return "blank"
    if t == "error":
        return f"err:{v.get('value')}"
    if t == "number":
        return f"num:{v.get('value')}"
    if t == "nonfinite":
        return f"nonfinite:{v.get('value')}"
    if t == "boolean":
        return f"bool:{v.get('value')}"
    if t == "string":
        s = str(v.get("value", ""))
        if len(s) > 24:
            s = s[:21] + "..."
        return f'str:"{s}"'
    if t == "array":
        return f"arr:{v.get('rows')}x{v.get('cols')}"
    return f"{t}:{v.get('value')}"


def compare_values(
    actual_raw: Any,
    ref_raw: Any,
    *,
    tol_class: str = "default",
    abs_tol: Optional[float] = None,
    rel_tol: Optional[float] = None,
) -> Tuple[str, str, Optional[float]]:
    """Compare two ValueObjs.
    Returns (outcome, signature, max_delta) where outcome in ('MATCH', 'PRECISION_WARN', 'DIFF').
    """
    a = normalize_value(actual_raw)
    r = normalize_value(ref_raw)
    at = a.get("type")
    rt = r.get("type")

    if at == "nonfinite" or rt == "nonfinite":
        return "DIFF", f"nonfinite:{at}({a.get('value')})_vs_{rt}({r.get('value')})", None

    if at != rt:
        a_tag = f"{at}:{a.get('value')}" if at == "error" else at
        r_tag = f"{rt}:{r.get('value')}" if rt == "error" else rt
        return "DIFF", f"type:{a_tag}_vs_{r_tag}", None

    if at == "blank":
        return "MATCH", "ok", 0.0

    if at == "boolean":
        if bool(a["value"]) == bool(r["value"]):
            return "MATCH", "ok", 0.0
        return "DIFF", f"bool:{a['value']}_vs_{r['value']}", None

    if at == "string":
        if str(a["value"]) == str(r["value"]):
            return "MATCH", "ok", 0.0
        if str(a["value"]).lower() == str(r["value"]).lower():
            return "DIFF", "string_case_diff", None
        return "DIFF", "string_diff", None

    if at == "error":
        if str(a["value"]).upper() == str(r["value"]).upper():
            return "MATCH", "ok", 0.0
        return "DIFF", f"error:{a['value']}_vs_{r['value']}", None

    if at == "lambda":
        return ("MATCH", "ok", 0.0) if a.get("value") == r.get("value") else ("DIFF", "lambda_diff", None)

    if at == "number":
        av = float(a["value"])
        rv = float(r["value"])
        if av == 0.0:
            av = 0.0
        if rv == 0.0:
            rv = 0.0
        diff = abs(av - rv)
        scale = max(abs(av), abs(rv))
        base_abs, base_rel = TOLERANCE_BY_CLASS.get(tol_class, (1e-12, 1e-9))
        a_tol = base_abs if abs_tol is None else float(abs_tol)
        r_tol = base_rel if rel_tol is None else float(rel_tol)
        if diff <= max(a_tol, r_tol * scale):
            return "MATCH", "ok", diff
        w_abs, w_rel = WARN_BAND_BY_CLASS.get(tol_class, (1e-8, 1e-6))
        if tol_class != "exact" and diff <= max(w_abs, w_rel * scale):
            return "PRECISION_WARN", "number_precision_warn", diff
        return "DIFF", "number_diff", diff

    if at == "array":
        ar, ac = int(a.get("rows", 0)), int(a.get("cols", 0))
        rr, rc = int(r.get("rows", 0)), int(r.get("cols", 0))
        if ar != rr or ac != rc:
            return "DIFF", f"array_shape:{ar}x{ac}_vs_{rr}x{rc}", None
        worst = "MATCH"
        worst_sig = "ok"
        max_d = 0.0
        a_rows = a.get("value") or []
        r_rows = r.get("value") or []
        for ri in range(ar):
            for ci in range(ac):
                out, sig, d = compare_values(
                    a_rows[ri][ci],
                    r_rows[ri][ci],
                    tol_class=tol_class,
                    abs_tol=abs_tol,
                    rel_tol=rel_tol,
                )
                if d is not None and d > max_d:
                    max_d = d
                if out == "DIFF":
                    return "DIFF", f"array_elem[{ri},{ci}]:{sig}", max_d
                if out == "PRECISION_WARN" and worst == "MATCH":
                    worst = "PRECISION_WARN"
                    worst_sig = f"array_elem[{ri},{ci}]:{sig}"
        return worst, worst_sig, max_d

    return ("MATCH", "ok", 0.0) if a == r else ("DIFF", f"other:{at}", None)


def _effective_tolerances(
    tol_class: str,
    abs_tol: Optional[float] = None,
    rel_tol: Optional[float] = None,
) -> Dict[str, Any]:
    base_abs, base_rel = TOLERANCE_BY_CLASS.get(tol_class, (1e-12, 1e-9))
    w_abs, w_rel = WARN_BAND_BY_CLASS.get(tol_class, (1e-8, 1e-6))
    return {
        "tol_class": tol_class,
        "abs_tol": base_abs if abs_tol is None else float(abs_tol),
        "rel_tol": base_rel if rel_tol is None else float(rel_tol),
        "warn_abs_tol": w_abs,
        "warn_rel_tol": w_rel,
    }


def _compute_rel_diff(actual_raw: Any, ref_raw: Any) -> Optional[float]:
    a = normalize_value(actual_raw)
    r = normalize_value(ref_raw)
    if a.get("type") != r.get("type"):
        return None
    t = a.get("type")
    if t == "number":
        av = float(a["value"])
        rv = float(r["value"])
        if av == 0.0:
            av = 0.0
        if rv == 0.0:
            rv = 0.0
        scale = max(abs(av), abs(rv))
        return 0.0 if scale == 0.0 else abs(av - rv) / scale
    if t == "array":
        ar, ac = int(a.get("rows", 0)), int(a.get("cols", 0))
        rr, rc = int(r.get("rows", 0)), int(r.get("cols", 0))
        if ar != rr or ac != rc:
            return None
        max_rel: Optional[float] = 0.0
        a_rows = a.get("value") or []
        r_rows = r.get("value") or []
        for ri in range(ar):
            for ci in range(ac):
                rd = _compute_rel_diff(a_rows[ri][ci], r_rows[ri][ci])
                if rd is not None and (max_rel is None or rd > max_rel):
                    max_rel = rd
        return max_rel
    if t in ("blank", "boolean", "string", "error", "lambda"):
        return 0.0 if a == r else None
    return None


def compare_value_detail(
    actual_raw: Any,
    ref_raw: Any,
    *,
    tol_class: str = "default",
    abs_tol: Optional[float] = None,
    rel_tol: Optional[float] = None,
    supported: bool = True,
) -> Dict[str, Any]:
    out, sig, delta = compare_values(
        actual_raw,
        ref_raw,
        tol_class=tol_class,
        abs_tol=abs_tol,
        rel_tol=rel_tol,
    )
    tol_info = _effective_tolerances(tol_class, abs_tol, rel_tol)
    return {
        "verdict": out,
        "signature": sig,
        "abs_diff": delta,
        "rel_diff": _compute_rel_diff(actual_raw, ref_raw),
        "tol_class": tol_info["tol_class"],
        "abs_tol": tol_info["abs_tol"],
        "rel_tol": tol_info["rel_tol"],
        "warn_abs_tol": tol_info["warn_abs_tol"],
        "warn_rel_tol": tol_info["warn_rel_tol"],
        "supported": bool(supported),
    }


def _extract_tol_summary(detail: Dict[str, Any]) -> Dict[str, Any]:
    return {
        "tol_class": detail["tol_class"],
        "abs_tol": detail["abs_tol"],
        "rel_tol": detail["rel_tol"],
        "warn_abs_tol": detail["warn_abs_tol"],
        "warn_rel_tol": detail["warn_rel_tol"],
    }


def _min_optional(a: Optional[float], b: Optional[float]) -> Optional[float]:
    if a is None:
        return b
    if b is None:
        return a
    return min(a, b)


def _pick_closer_ref(
    excel_diff: Dict[str, Any],
    wps_diff: Dict[str, Any],
    *,
    allow_both_on_tie: bool = True,
) -> Tuple[str, Dict[str, Any]]:
    """Symmetrically select the closer reference ('excel', 'wps', or 'both' on exact tie)."""
    ed = excel_diff.get("abs_diff")
    wd = wps_diff.get("abs_diff")
    if ed is not None and wd is not None:
        if ed < wd:
            return "excel", excel_diff
        if wd < ed:
            return "wps", wps_diff
        if allow_both_on_tie:
            return "both", excel_diff
        return "excel", excel_diff
    if ed is not None:
        return "excel", excel_diff
    if wd is not None:
        return "wps", wps_diff
    return ("both" if allow_both_on_tie else "excel"), excel_diff


def _apply_ref_summary(
    base: Dict[str, Any],
    *,
    matched_ref: Optional[str],
    aligns_with: Optional[str],
    detail: Dict[str, Any],
    diff_signature: Optional[str] = None,
) -> None:
    base["matched_ref"] = matched_ref
    base["cellan_aligns_with"] = aligns_with
    base["abs_diff"] = detail["abs_diff"]
    base["rel_diff"] = detail["rel_diff"]
    base["max_delta"] = detail["abs_diff"]
    base["tolerance"] = _extract_tol_summary(detail)
    base["diff_signature"] = detail["signature"] if diff_signature is None else diff_signature


def _is_intentional_name_poison(case: Dict[str, Any]) -> bool:
    formula = str(case.get("formula", "")).upper()
    tags = case.get("tags") or []
    if "#NAME?" in formula:
        return True
    if "DATA!$B$40" in formula:  # fixture err_name cell
        return True
    if any("err_name" in str(t).lower() for t in tags):
        return True
    return False


def _is_engine_name_unsupported(rec: Optional[Dict[str, Any]], case: Dict[str, Any]) -> bool:
    if rec is None:
        return True
    if rec.get("status") in ("write_error", "unsupported_syntax"):
        return True
    if rec.get("status") != "ok":
        return False
    res = rec.get("result")
    if isinstance(res, dict) and res.get("type") == "error" and str(res.get("value", "")).upper() == "#NAME?":
        return not _is_intentional_name_poison(case)
    return False


def _record_has_guard_or_trunc_issue(rec: Optional[Dict[str, Any]]) -> bool:
    if rec is None:
        return False
    if rec.get("spill_truncated") is True:
        return True
    if rec.get("guard_clean") is False:
        return True
    return False


def classify_case_3way(
    case: Dict[str, Any],
    c_rec: Optional[Dict[str, Any]],
    e_rec: Optional[Dict[str, Any]],
    w_rec: Optional[Dict[str, Any]],
    *,
    excel_unsup_funcs: Optional[set] = None,
    wps_unsup_funcs: Optional[set] = None,
) -> Dict[str, Any]:
    """Perform 3-way verdict arbitration obeying Schema v1 & complementary oracle rules,
    including nested masked-#NAME? detection when outer wrappers (COUNTA/IFERROR/ISERROR/
    IF/LET) swallow an inner unsupported function's #NAME? error.
    """
    cid = case["id"]
    fn = case.get("function") or "UNKNOWN"
    formula = case.get("formula", "")
    all_funcs = {f.upper() for f in (case.get("functions") or [])} | {f.upper() for f in extract_functions(formula)}
    if fn and fn != "UNKNOWN":
        all_funcs.add(fn.upper())
    tol_class = case.get("tol_class", "default")
    abs_tol = case.get("abs_tol")
    rel_tol = case.get("rel_tol")
    tags = case.get("tags") or []
    locale_sens = "locale_sensitive" in tags

    c_val = normalize_value(c_rec.get("result")) if (c_rec and c_rec.get("status") == "ok") else None
    e_val = normalize_value(e_rec.get("result")) if (e_rec and e_rec.get("status") == "ok") else None
    w_val = normalize_value(w_rec.get("result")) if (w_rec and w_rec.get("status") == "ok") else None

    tol_summary = _effective_tolerances(tol_class, abs_tol, rel_tol)
    base: Dict[str, Any] = {
        "id": cid,
        "category": case.get("category", "unknown"),
        "function": fn,
        "functions": sorted(all_funcs) if all_funcs else [fn],
        "formula": formula,
        "is_array": bool(case.get("is_array", False)),
        "tol_class": tol_class,
        "locale_sensitive": locale_sens,
        "tags": tags,
        "verdict": "PASS",
        "oracle_mode": "consensus",
        "matched_ref": None,
        "cellan_aligns_with": None,
        "diff_signature": "ok",
        "abs_diff": None,
        "rel_diff": None,
        "max_delta": None,
        "tolerance": tol_summary,
        "excel_diff": None,
        "wps_diff": None,
        "cellan_status": c_rec.get("status") if c_rec else "missing",
        "excel_status": e_rec.get("status") if e_rec else "unavailable",
        "wps_status": w_rec.get("status") if w_rec else "unavailable",
        "cellan": c_val,
        "excel": e_val,
        "wps": w_val,
    }

    # 1. Volatile skip
    if case.get("volatile"):
        base["verdict"] = "VOLATILE_SKIP"
        base["oracle_mode"] = "volatile"
        base["diff_signature"] = "volatile"
        return base

    # 2. Missing or broken CELLAN evaluation
    if c_rec is None or c_rec.get("status") != "ok":
        base["verdict"] = "CELLAN_BUG"
        base["diff_signature"] = f"cellan_exec:{base['cellan_status']}"
        return base

    # Nonfinite CELLAN result is always a bug
    if c_val and c_val.get("type") == "nonfinite":
        base["verdict"] = "CELLAN_BUG"
        base["diff_signature"] = f"cellan_nonfinite:{c_val.get('value')}"
        return base

    # Truncated spill or dirty guard cells cannot silently PASS
    if _record_has_guard_or_trunc_issue(c_rec):
        base["verdict"] = "CELLAN_BUG"
        base["diff_signature"] = "cellan_spill_guard_or_truncated"
        return base

    e_avail = e_rec is not None and e_rec.get("status") == "ok"
    w_avail = w_rec is not None and w_rec.get("status") == "ok"

    # Check if both oracles had COM write errors
    if not e_avail and not w_avail:
        if (e_rec and e_rec.get("status") == "write_error") or (w_rec and w_rec.get("status") == "write_error"):
            base["verdict"] = "VERSION_UNSUPPORTED"
            base["oracle_mode"] = "none_supported"
            base["diff_signature"] = "oracle_write_error"
            return base
        base["verdict"] = "VERSION_UNSUPPORTED"
        base["oracle_mode"] = "no_oracle"
        base["diff_signature"] = "no_oracle_available"
        return base

    # Check #NAME? function-support complementarity (Excel 2021 vs WPS 29690),
    # including nested formulas where an outer wrapper (COUNTA/IFERROR/ISERROR/IF/LET)
    # masks an inner unsupported function's #NAME? when E != W.
    e_unsup = (not e_avail) or _is_engine_name_unsupported(e_rec, case)
    w_unsup = (not w_avail) or _is_engine_name_unsupported(w_rec, case)
    c_is_name = (c_val is not None and c_val.get("type") == "error" and c_val.get("value") == "#NAME?")

    e_uses_unsup = bool(excel_unsup_funcs and (all_funcs & excel_unsup_funcs))
    w_uses_unsup = bool(wps_unsup_funcs and (all_funcs & wps_unsup_funcs))
    if e_avail and w_avail and (not e_unsup) and (not w_unsup) and (e_uses_unsup or w_uses_unsup):
        ew_pre_out, _, _ = compare_values(e_val, w_val, tol_class=tol_class, abs_tol=abs_tol, rel_tol=rel_tol)
        if ew_pre_out == "DIFF":
            if e_uses_unsup:
                e_unsup = True
            if w_uses_unsup:
                w_unsup = True

    excel_diff = (
        compare_value_detail(
            c_val,
            e_val,
            tol_class=tol_class,
            abs_tol=abs_tol,
            rel_tol=rel_tol,
            supported=(not e_unsup),
        )
        if e_avail
        else None
    )
    wps_diff = (
        compare_value_detail(
            c_val,
            w_val,
            tol_class=tol_class,
            abs_tol=abs_tol,
            rel_tol=rel_tol,
            supported=(not w_unsup),
        )
        if w_avail
        else None
    )
    base["excel_diff"] = excel_diff
    base["wps_diff"] = wps_diff

    # Both Excel & WPS unsupported (e.g. REGEX*, or nested mix of Excel-unsup + WPS-unsup)
    if e_unsup and w_unsup:
        if c_is_name and e_avail and w_avail and not (e_uses_unsup and w_uses_unsup):
            base["verdict"] = "PASS"
            base["oracle_mode"] = "consensus"
            base["matched_ref"] = "both"
            base["cellan_aligns_with"] = "both"
            base["diff_signature"] = "ok"
            base["abs_diff"] = 0.0
            base["rel_diff"] = 0.0
            base["max_delta"] = 0.0
            return base
        base["verdict"] = "VERSION_UNSUPPORTED"
        base["oracle_mode"] = "none_supported"
        base["diff_signature"] = "mixed_engine_unsupported" if (e_uses_unsup and w_uses_unsup) else "both_oracles_unsupported"
        return base

    # Only WPS supports the function (e.g. Excel 365 functions TAKE/TEXTBEFORE/LAMBDA/MAP...)
    if e_unsup and not w_unsup:
        assert wps_diff is not None
        base["oracle_mode"] = "wps_only"
        if _record_has_guard_or_trunc_issue(w_rec):
            base["verdict"] = "PRECISION_WARN"
            base["diff_signature"] = "wps_spill_truncated"
            return base
        out = wps_diff["verdict"]
        if out == "MATCH":
            base["verdict"] = "PASS"
            _apply_ref_summary(base, matched_ref="wps", aligns_with="wps", detail=wps_diff)
        elif out == "PRECISION_WARN":
            base["verdict"] = "PRECISION_WARN"
            _apply_ref_summary(base, matched_ref="wps", aligns_with="wps", detail=wps_diff)
        else:
            base["verdict"] = "CELLAN_BUG"
            _apply_ref_summary(base, matched_ref=None, aligns_with="neither", detail=wps_diff)
        return base

    # Only Excel supports the function (e.g. 53 WPS-missing functions BETA.DIST/FLOOR.MATH/FORECAST.ETS...)
    if w_unsup and not e_unsup:
        assert excel_diff is not None
        base["oracle_mode"] = "excel_only"
        if _record_has_guard_or_trunc_issue(e_rec):
            base["verdict"] = "PRECISION_WARN"
            base["diff_signature"] = "excel_spill_truncated"
            return base
        out = excel_diff["verdict"]
        if out == "MATCH":
            base["verdict"] = "PASS"
            _apply_ref_summary(base, matched_ref="excel", aligns_with="excel", detail=excel_diff)
        elif out == "PRECISION_WARN":
            base["verdict"] = "PRECISION_WARN"
            _apply_ref_summary(base, matched_ref="excel", aligns_with="excel", detail=excel_diff)
        else:
            base["verdict"] = "CELLAN_BUG"
            _apply_ref_summary(base, matched_ref=None, aligns_with="neither", detail=excel_diff)
        return base

    # Both Excel AND WPS support the function!
    assert excel_diff is not None and wps_diff is not None
    ew_out, ew_sig, _ = compare_values(e_val, w_val, tol_class=tol_class, abs_tol=abs_tol, rel_tol=rel_tol)
    ce_out, ce_sig, ce_delta = excel_diff["verdict"], excel_diff["signature"], excel_diff["abs_diff"]
    cw_out, cw_sig, cw_delta = wps_diff["verdict"], wps_diff["signature"], wps_diff["abs_diff"]

    if ew_out in ("MATCH", "PRECISION_WARN"):
        # Excel & WPS agree -> gold consensus!
        base["oracle_mode"] = "consensus"
        if ce_out == "MATCH" or cw_out == "MATCH":
            if _record_has_guard_or_trunc_issue(e_rec) or _record_has_guard_or_trunc_issue(w_rec):
                base["verdict"] = "PRECISION_WARN"
                base["diff_signature"] = "oracle_spill_truncated"
            else:
                base["verdict"] = "PASS"
                if ce_out == "MATCH" and cw_out == "MATCH":
                    base["matched_ref"] = "both"
                    base["cellan_aligns_with"] = "both"
                    base["diff_signature"] = "ok"
                    min_abs = _min_optional(ce_delta, cw_delta)
                    min_rel = _min_optional(excel_diff["rel_diff"], wps_diff["rel_diff"])
                    base["abs_diff"] = min_abs
                    base["rel_diff"] = min_rel
                    base["max_delta"] = min_abs
                    base["tolerance"] = _extract_tol_summary(excel_diff)
                elif ce_out == "MATCH":
                    _apply_ref_summary(
                        base,
                        matched_ref="excel",
                        aligns_with="excel",
                        detail=excel_diff,
                        diff_signature="ok",
                    )
                else:
                    _apply_ref_summary(
                        base,
                        matched_ref="wps",
                        aligns_with="wps",
                        detail=wps_diff,
                        diff_signature="ok",
                    )
        elif ce_out == "PRECISION_WARN" or cw_out == "PRECISION_WARN":
            base["verdict"] = "PRECISION_WARN"
            if ce_out == "PRECISION_WARN" and cw_out != "PRECISION_WARN":
                _apply_ref_summary(base, matched_ref="excel", aligns_with="excel", detail=excel_diff)
            elif cw_out == "PRECISION_WARN" and ce_out != "PRECISION_WARN":
                _apply_ref_summary(base, matched_ref="wps", aligns_with="wps", detail=wps_diff)
            else:
                chosen_ref, chosen_detail = _pick_closer_ref(excel_diff, wps_diff, allow_both_on_tie=True)
                _apply_ref_summary(
                    base,
                    matched_ref=chosen_ref,
                    aligns_with=chosen_ref,
                    detail=chosen_detail,
                )
        else:
            base["verdict"] = "CELLAN_BUG"
            _, closer = _pick_closer_ref(excel_diff, wps_diff, allow_both_on_tie=False)
            sig = closer["signature"] if ce_sig == cw_sig else "|".join(sorted([ce_sig, cw_sig]))
            _apply_ref_summary(
                base,
                matched_ref=None,
                aligns_with="neither",
                detail=closer,
                diff_signature=sig,
            )
        return base

    # Excel != WPS (true engine divergence!)
    base["oracle_mode"] = "divergent"
    if ce_out == "MATCH" and cw_out == "MATCH":
        chosen_ref, chosen_detail = _pick_closer_ref(excel_diff, wps_diff, allow_both_on_tie=True)
        base["verdict"] = "EXCEL_WPS_DIVERGENCE"
        _apply_ref_summary(
            base,
            matched_ref=chosen_ref,
            aligns_with=chosen_ref,
            detail=chosen_detail,
            diff_signature=f"excel_vs_wps:{ew_sig}",
        )
    elif ce_out == "MATCH":
        base["verdict"] = "EXCEL_WPS_DIVERGENCE"
        _apply_ref_summary(
            base,
            matched_ref="excel",
            aligns_with="excel",
            detail=excel_diff,
            diff_signature=f"excel_vs_wps:{ew_sig}",
        )
    elif cw_out == "MATCH":
        base["verdict"] = "EXCEL_WPS_DIVERGENCE"
        _apply_ref_summary(
            base,
            matched_ref="wps",
            aligns_with="wps",
            detail=wps_diff,
            diff_signature=f"excel_vs_wps:{ew_sig}",
        )
    elif ce_out == "PRECISION_WARN" or cw_out == "PRECISION_WARN":
        base["verdict"] = "PRECISION_WARN"
        if ce_out == "PRECISION_WARN" and cw_out != "PRECISION_WARN":
            chosen_ref, chosen_detail = "excel", excel_diff
        elif cw_out == "PRECISION_WARN" and ce_out != "PRECISION_WARN":
            chosen_ref, chosen_detail = "wps", wps_diff
        else:
            chosen_ref, chosen_detail = _pick_closer_ref(excel_diff, wps_diff, allow_both_on_tie=True)
        _apply_ref_summary(
            base,
            matched_ref=chosen_ref,
            aligns_with=chosen_ref,
            detail=chosen_detail,
            diff_signature=f"divergent_prec:{chosen_detail['signature']}",
        )
    else:
        # Three-way split: CELLAN matches NEITHER Excel NOR WPS -> real CELLAN_BUG!
        base["verdict"] = "CELLAN_BUG"
        _, closer = _pick_closer_ref(excel_diff, wps_diff, allow_both_on_tie=False)
        split_sig = ce_sig if ce_sig == cw_sig else "|".join(sorted([ce_sig, cw_sig]))
        _apply_ref_summary(
            base,
            matched_ref=None,
            aligns_with="neither",
            detail=closer,
            diff_signature=f"three_way_split:{split_sig}",
        )
    return base


def build_buckets(records: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
    """Cluster non-PASS records by (verdict, function, diff_signature) sorted by
    verdict severity, financial priority weight, and frequency.
    """
    groups: Dict[Tuple[str, str, str], List[Dict[str, Any]]] = collections.defaultdict(list)
    for r in records:
        if r["verdict"] in ("PASS", "VOLATILE_SKIP"):
            continue
        key = (r["verdict"], r["function"], r["diff_signature"])
        groups[key].append(r)

    verdict_rank = {
        "CELLAN_BUG": 4,
        "PRECISION_WARN": 3,
        "EXCEL_WPS_DIVERGENCE": 2,
        "VERSION_UNSUPPORTED": 1,
    }

    buckets: List[Dict[str, Any]] = []
    for (verdict, fn, sig), items in groups.items():
        pw = priority_weight(fn)
        samples = [
            {
                "id": it["id"],
                "formula": it["formula"],
                "oracle_mode": it["oracle_mode"],
                "cellan": _short_val(it.get("cellan")),
                "excel": _short_val(it.get("excel")),
                "wps": _short_val(it.get("wps")),
            }
            for it in items[:5]
        ]
        buckets.append(
            {
                "bucket_id": f"{verdict}:{fn}:{sig}",
                "verdict": verdict,
                "function": fn,
                "diff_signature": sig,
                "priority_weight": pw,
                "count": len(items),
                "locale_sensitive_count": sum(1 for it in items if it.get("locale_sensitive")),
                "case_ids": [it["id"] for it in items[:20]],
                "samples": samples,
            }
        )

    buckets.sort(
        key=lambda b: (
            -verdict_rank.get(b["verdict"], 0),
            -b["priority_weight"],
            -b["count"],
            b["function"],
        )
    )
    return buckets


def run_batch_diff(
    cases_path: Path,
    cellan_path: Path,
    excel_path: Optional[Path],
    wps_path: Optional[Path],
    out_dir: Path,
) -> Dict[str, Any]:
    cases = read_jsonl(cases_path)
    c_map = {r["id"]: r for r in read_jsonl(cellan_path)} if cellan_path.exists() else {}
    e_map = {r["id"]: r for r in read_jsonl(excel_path)} if (excel_path and excel_path.exists()) else {}
    w_map = {r["id"]: r for r in read_jsonl(wps_path)} if (wps_path and wps_path.exists()) else {}

    e_meta_path = excel_path.with_suffix(".meta.json") if excel_path else None
    w_meta_path = wps_path.with_suffix(".meta.json") if wps_path else None
    e_meta = read_json(e_meta_path) if (e_meta_path and e_meta_path.exists()) else None
    w_meta = read_json(w_meta_path) if (w_meta_path and w_meta_path.exists()) else None

    excel_unsup_funcs = unsupported_functions_for_engine("excel", e_meta)
    wps_unsup_funcs = unsupported_functions_for_engine("wps", w_meta)

    records = [
        classify_case_3way(
            c,
            c_map.get(c["id"]),
            e_map.get(c["id"]),
            w_map.get(c["id"]),
            excel_unsup_funcs=excel_unsup_funcs,
            wps_unsup_funcs=wps_unsup_funcs,
        )
        for c in cases
    ]
    buckets = build_buckets(records)

    verdict_counts = dict(collections.Counter(r["verdict"] for r in records))
    oracle_mode_counts = dict(collections.Counter(r["oracle_mode"] for r in records))
    locale_bugs = sum(1 for r in records if r["verdict"] == "CELLAN_BUG" and r["locale_sensitive"])
    non_locale_bugs = sum(1 for r in records if r["verdict"] == "CELLAN_BUG" and not r["locale_sensitive"])
    align_counts = dict(
        collections.Counter(
            r["cellan_aligns_with"]
            for r in records
            if r["verdict"] == "EXCEL_WPS_DIVERGENCE"
        )
    )

    summary = {
        "mode": "batch",
        "total_cases": len(records),
        "verdict_counts": verdict_counts,
        "oracle_mode_counts": oracle_mode_counts,
        "cellan_bug_total": verdict_counts.get("CELLAN_BUG", 0),
        "cellan_bug_non_locale": non_locale_bugs,
        "cellan_bug_locale_sensitive": locale_bugs,
        "excel_wps_divergence_alignment": align_counts,
        "bucket_count": len(buckets),
        "cellan_bug_buckets": sum(1 for b in buckets if b["verdict"] == "CELLAN_BUG"),
        "top_cellan_bug_buckets": [b for b in buckets if b["verdict"] == "CELLAN_BUG"][:25],
        "top_divergence_buckets": [b for b in buckets if b["verdict"] == "EXCEL_WPS_DIVERGENCE"][:15],
        "excel_meta": e_meta,
        "wps_meta": w_meta,
    }

    out_dir.mkdir(parents=True, exist_ok=True)
    write_jsonl(out_dir / "diff_records.jsonl", records)
    write_json(out_dir / "buckets.json", buckets)
    write_json(out_dir / "summary.json", summary)
    _write_batch_report_md(out_dir / "REPORT.md", summary, buckets)
    return summary


def _write_batch_report_md(path: Path, summary: Dict[str, Any], buckets: List[Dict[str, Any]]) -> None:
    vc = summary["verdict_counts"]
    lines = [
        "# CELLAN 3-Way Formula Differential Report",
        "",
        f"- **Total Cases**: `{summary['total_cases']}`",
        f"- **PASS**: `{vc.get('PASS', 0)}`",
        f"- **CELLAN_BUG**: `{vc.get('CELLAN_BUG', 0)}` (non-locale: `{summary['cellan_bug_non_locale']}`, locale-sensitive: `{summary['cellan_bug_locale_sensitive']}`)",
        f"- **PRECISION_WARN**: `{vc.get('PRECISION_WARN', 0)}`",
        f"- **EXCEL_WPS_DIVERGENCE**: `{vc.get('EXCEL_WPS_DIVERGENCE', 0)}` (CELLAN aligns with: `{summary['excel_wps_divergence_alignment']}`)",
        f"- **VERSION_UNSUPPORTED**: `{vc.get('VERSION_UNSUPPORTED', 0)}`",
        f"- **VOLATILE_SKIP**: `{vc.get('VOLATILE_SKIP', 0)}`",
        f"- **Oracle Modes**: `{summary['oracle_mode_counts']}`",
        "",
        "## Top CELLAN_BUG Root-Cause Buckets (by Financial Priority & Count)",
        "",
        "| Priority | Function | Count | Signature | Sample Formula | CELLAN | Excel | WPS |",
        "|---:|---|---:|---|---|---|---|---|",
    ]
    bug_buckets = [b for b in buckets if b["verdict"] == "CELLAN_BUG"]
    if not bug_buckets:
        lines.append("| - | *(none)* | 0 | - | - | - | - | - |")
    else:
        for b in bug_buckets[:40]:
            s = b["samples"][0]
            fm = s["formula"].replace("|", "\\|")
            lines.append(
                f"| {b['priority_weight']} | `{b['function']}` | {b['count']} | `{b['diff_signature']}` | `{fm}` | `{s['cellan']}` | `{s['excel']}` | `{s['wps']}` |"
            )

    lines += [
        "",
        "## Top EXCEL_WPS_DIVERGENCE Buckets",
        "",
        "| Function | Count | Signature | Sample Formula | CELLAN | Excel | WPS |",
        "|---|---:|---|---|---|---|---|",
    ]
    div_buckets = [b for b in buckets if b["verdict"] == "EXCEL_WPS_DIVERGENCE"]
    if not div_buckets:
        lines.append("| *(none)* | 0 | - | - | - | - | - |")
    else:
        for b in div_buckets[:20]:
            s = b["samples"][0]
            fm = s["formula"].replace("|", "\\|")
            lines.append(
                f"| `{b['function']}` | {b['count']} | `{b['diff_signature']}` | `{fm}` | `{s['cellan']}` | `{s['excel']}` | `{s['wps']}` |"
            )
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


# ---------------------------------------------------------------------------
# Stateful Step-by-Step 3-Way Diff Mode
# ---------------------------------------------------------------------------
def _extract_cell_val(cell_entry: Optional[Dict[str, Any]]) -> Dict[str, Any]:
    if not cell_entry:
        return {"type": "blank", "value": None}
    raw = cell_entry.get("result") if "result" in cell_entry else cell_entry.get("value")
    return normalize_value(raw)


def _iter_plan_objects(raw: Any) -> List[Dict[str, Any]]:
    if raw is None:
        return []
    if isinstance(raw, list):
        return [p for p in raw if isinstance(p, dict)]
    if isinstance(raw, dict):
        if isinstance(raw.get("plans"), list):
            return [p for p in raw["plans"] if isinstance(p, dict)]
        return [raw]
    return []


def planned_steps(plan_path):
    # Range records are sparse. Explicit anchors, including blank ones, must
    # be present even if both engines omit the same cell or the entire step.
    expected = {}
    if not plan_path:
        return expected
    for plan in _iter_plan_objects(read_json(plan_path)):
        pid = plan.get("plan_id") or plan["id"]
        raw_steps = list(plan.get("steps") or [])
        has_explicit_step0 = bool(
            raw_steps
            and raw_steps[0].get("step") == 0
            and not (raw_steps[0].get("ops") or raw_steps[0].get("op"))
        )
        all_steps = raw_steps if has_explicit_step0 else [{"step": 0}, *raw_steps]
        plan_watch = plan.get("watch") or []
        for step in all_steps:
            key = (pid, step["step"])
            if key in expected:
                raise ValueError(f"Duplicate plan step {key}")
            step_watch = step.get("watch")
            watch = plan_watch if step_watch is None else step_watch
            anchors = set()
            for item in watch:
                row, col = parse_a1(item["cell"])
                anchors.add(f"{item['sheet']}!{col_to_letters(col)}{row}")
            expected[key] = anchors
    return expected


def _missing_observation_reason(
    snap: Dict[str, Any],
    records: Dict[str, Any],
    addr: str,
) -> Optional[str]:
    if not snap:
        return "missing_snapshot"
    if addr not in records:
        return "missing_cell"
    entry = records.get(addr)
    if not isinstance(entry, dict):
        return "invalid_entry"
    status = entry.get("status", "ok")
    if status != "ok":
        return f"engine_status:{status}"
    if entry.get("result", entry.get("value")) is None:
        return "null_result"
    return None


def indexed_steps(engine, path, expected, errors):
    seen, index = set(), {}
    for row in read_jsonl(path) if path.is_file() else ():
        key = (row.get("plan_id") or row.get("id"), row.get("step"))
        if not key[0] or type(key[1]) is not int or row.get("engine") != engine:
            errors.append(f"{engine} invalid snapshot {key}")
            continue
        if key in seen:
            index.pop(key, None)
            errors.append(f"{engine} duplicate {key}")
            continue
        seen.add(key)
        if expected and key not in expected:
            errors.append(f"{engine} unplanned {key}")
            continue
        index[key] = row
    return index


def run_stateful_diff(
    cellan_path: Path,
    excel_path: Optional[Path],
    wps_path: Optional[Path],
    out_dir: Path,
    *,
    plan_path: Optional[Path] = None,
    source_errors=(),
) -> Dict[str, Any]:
    expected = planned_steps(plan_path)
    errors = list(source_errors)
    sources = {"cellan": cellan_path, "excel": excel_path, "wps": wps_path}
    by_engine = {e: indexed_steps(e, path, expected, errors)
                 for e, path in sources.items() if path is not None}
    steps = set(expected).union(*by_engine.values())
    hosts = [e for e in by_engine if e != "cellan"]
    if not steps or not hosts or (plan_path and not expected):
        errors.append("No paired stateful observations")
    step_reports = []
    all_missing_observations: List[Dict[str, Any]] = []
    total_cells_checked = total_cellan_bugs = total_inc_failures = total_divergences = 0
    internal_steps = internal_cells = 0
    checked_by_host = {e: 0 for e in hosts}

    for k in sorted(steps):
        rows = {e: data.get(k, {}) for e, data in by_engine.items()}
        cs = rows["cellan"]
        es, ws = rows.get("excel"), rows.get("wps")
        inc_ok = cs.get("incremental_matches_full")
        if type(inc_ok) is bool:
            internal_steps += 1
            internal_cells += len(cs.get("cells") or {})
            if not inc_ok:
                total_inc_failures += 1
        else:
            errors.append(f"Missing internal comparison at {k}")

        missing = {e: [] for e in rows}
        step_missing_obs: List[Dict[str, Any]] = []
        for e, snap in rows.items():
            if not snap:
                errors.append(f"{e} missing step {k}")
        cells = {e: snap.get("cells") or {} for e, snap in rows.items()}
        all_addrs = sorted(expected.get(k, set()).union(*cells.values()))
        if not all_addrs:
            errors.append(f"No watched cells at {k}")

        diffs: List[Dict[str, Any]] = []
        compared = 0
        for addr in all_addrs:
            values = {}
            for e, records in cells.items():
                reason = _missing_observation_reason(rows[e], records, addr)
                if reason is not None:
                    missing[e].append(addr)
                    obs = {
                        "plan_id": k[0],
                        "step": k[1],
                        "engine": e,
                        "cell": addr,
                        "reason": reason,
                    }
                    step_missing_obs.append(obs)
                    all_missing_observations.append(obs)
                    continue
                values[e] = _extract_cell_val(records.get(addr))
            if "cellan" not in values:
                continue
            for e in hosts:
                if e in values:
                    checked_by_host[e] += 1
            if not hosts or len(values) != len(rows):
                continue
            cv, ev, wv = values["cellan"], values.get("excel"), values.get("wps")
            total_cells_checked += 1
            compared += 1

            if es and ws:
                ew_out, ew_sig, _ = compare_values(ev, wv)
                ce_out, ce_sig, _ = compare_values(cv, ev)
                cw_out, cw_sig, _ = compare_values(cv, wv)
                if ew_out in ("MATCH", "PRECISION_WARN"):
                    if ce_out == "DIFF" and cw_out == "DIFF":
                        total_cellan_bugs += 1
                        diffs.append({
                            "cell": addr, "verdict": "CELLAN_BUG", "sig": ce_sig,
                            "cellan": cv, "excel": ev, "wps": wv,
                            "cellan_formula": cells["cellan"][addr].get("formula"),
                            "excel_formula": cells["excel"][addr].get("formula"),
                        })
                else:
                    if ce_out == "MATCH" or cw_out == "MATCH":
                        total_divergences += 1
                        diffs.append({
                            "cell": addr, "verdict": "EXCEL_WPS_DIVERGENCE", "sig": ew_sig,
                            "cellan": cv, "excel": ev, "wps": wv,
                        })
                    else:
                        total_cellan_bugs += 1
                        diffs.append({
                            "cell": addr, "verdict": "CELLAN_BUG", "sig": f"three_way:{ce_sig}",
                            "cellan": cv, "excel": ev, "wps": wv,
                        })
            elif es or ws:
                ref = ev if es else wv
                out, sig, _ = compare_values(cv, ref)
                if out == "DIFF":
                    total_cellan_bugs += 1
                    diffs.append({"cell": addr, "verdict": "CELLAN_BUG", "sig": sig, "cellan": cv, "excel": ev, "wps": wv})

        for e, addrs in missing.items():
            if addrs:
                reasons_summary = sorted({
                    obs["reason"] for obs in step_missing_obs if obs["engine"] == e
                })
                errors.append(
                    f"{e} missing {len(addrs)} cells at {k} ({', '.join(reasons_summary)}): {', '.join(addrs[:5])}"
                )
        step_reports.append({
            "plan_id": k[0],
            "step": k[1],
            "name": cs.get("name") or cs.get("label") or f"step_{k[1]}",
            "incremental_matches_full": inc_ok,
            "incremental_diffs": cs.get("incremental_diffs") or [],
            "cells_checked": compared,
            "watched_cells": len(all_addrs),
            "missing_cells": missing,
            "missing_observations": step_missing_obs,
            "diff_count": len(diffs),
            "diffs": diffs,
        })

    summary = {
        "mode": "stateful",
        "output_dir": str(out_dir),
        "status": "incomplete" if errors else "ok",
        "incomplete": bool(errors),
        "coverage_errors": errors,
        "missing_observation_count": len(all_missing_observations),
        "missing_observations": all_missing_observations,
        "internal_steps_checked": internal_steps,
        "internal_cells_observed": internal_cells,
        "external_cells_checked": total_cells_checked,
        "checked_by_host": checked_by_host,
        "total_snapshots": len(step_reports),
        "total_cells_checked": total_cells_checked,
        "incremental_failures": total_inc_failures,
        "cellan_bug_cells": total_cellan_bugs,
        "excel_wps_divergence_cells": total_divergences,
        "steps": step_reports,
    }
    out_dir.mkdir(parents=True, exist_ok=True)
    write_json(out_dir / "stateful_summary.json", summary)

    md = [
        "# Stateful Dynamic Edit Sequence 3-Way Diff Report",
        "",
        f"- **Coverage** {summary['status']}, {internal_steps} internal checks, {len(errors)} gaps, {len(all_missing_observations)} missing observations",
        f"- **Snapshots**: `{summary['total_snapshots']}`",
        f"- **Cells Checked**: `{summary['total_cells_checked']}`",
        f"- **Incremental != Full Failures**: `{summary['incremental_failures']}`",
        f"- **CELLAN_BUG Cells**: `{summary['cellan_bug_cells']}`",
        f"- **EXCEL_WPS_DIVERGENCE Cells**: `{summary['excel_wps_divergence_cells']}`",
        "",
        "| Plan | Step | Name | Inc==Full | Cells | Missing | Diffs |",
        "|---|---:|---|---|---:|---:|---:|",
    ]
    for sr in step_reports:
        md.append(
            f"| `{sr['plan_id']}` | {sr['step']} | `{sr['name']}` | `{sr['incremental_matches_full']}` | {sr['cells_checked']} | {len(sr['missing_observations'])} | {sr['diff_count']} |"
        )
    if all_missing_observations:
        md += [
            "",
            "## Missing Observations",
            "",
            "| Plan | Step | Engine | Cell | Reason |",
            "|---|---:|---|---|---|",
        ]
        for obs in all_missing_observations[:50]:
            md.append(
                f"| `{obs['plan_id']}` | {obs['step']} | `{obs['engine']}` | `{obs['cell']}` | `{obs['reason']}` |"
            )
    md.extend(["", *[f"- {msg}" for msg in errors]])
    (out_dir / "STATEFUL_REPORT.md").write_text("\n".join(md) + "\n", encoding="utf-8")
    return summary


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--mode", choices=["batch", "stateful"], default="batch")
    p.add_argument("--cases", type=Path, default=None)
    p.add_argument("--plan", type=Path)
    p.add_argument("--cellan", type=Path, required=True)
    p.add_argument("--excel", type=Path, default=None)
    p.add_argument("--wps", type=Path, default=None)
    p.add_argument("--out-dir", type=Path, required=True)
    args = p.parse_args()

    if args.mode == "batch":
        if not args.cases:
            raise SystemExit("--cases is required in batch mode")
        summary = run_batch_diff(args.cases, args.cellan, args.excel, args.wps, args.out_dir)
        vc = summary["verdict_counts"]
        print(
            f"[diff_engine] batch total={summary['total_cases']} PASS={vc.get('PASS',0)} "
            f"CELLAN_BUG={vc.get('CELLAN_BUG',0)} (non_locale={summary['cellan_bug_non_locale']}) "
            f"PREC_WARN={vc.get('PRECISION_WARN',0)} DIV={vc.get('EXCEL_WPS_DIVERGENCE',0)} "
            f"UNSUP={vc.get('VERSION_UNSUPPORTED',0)} VOL={vc.get('VOLATILE_SKIP',0)}"
        )
    else:
        summary = run_stateful_diff(args.cellan, args.excel, args.wps, args.out_dir, plan_path=args.plan)
        print(
            f"[diff_engine] stateful snapshots={summary['total_snapshots']} cells={summary['total_cells_checked']} "
            f"inc_fail={summary['incremental_failures']} bugs={summary['cellan_bug_cells']} div={summary['excel_wps_divergence_cells']}"
        )

        if summary["incomplete"]:
            raise SystemExit("Incomplete stateful comparison")


if __name__ == "__main__":
    main()
