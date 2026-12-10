#!/usr/bin/env python3
"""Synthetic Flash Fill verification. Never attach to existing Office sessions."""
from __future__ import annotations

import argparse
from datetime import datetime
import gc
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
from typing import Any

import win32api
import win32com.client
import win32process
import xlsxwriter

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / "target"
PROBE = TARGET / "debug" / "examples" / "flash_fill_probe.exe"
ROWS = (1_000, 10_000, 50_000, 100_000, 500_000, 1_048_576)
HOSTS = {"wps": "ket.Application", "excel": "Excel.Application"}

# Source A, typed example B2, B2 number format, independently expected CELLAN B3:B5.
CASES = {
    "amount": (["100元", "-12.50元", "9.8元", "1,234.56元"], 100, "General", [-12.5, 9.8, 1234.56]),
    "percent": (["税率10%", "税率-12.5%", "税率6%", "税率15%"], 0.1, "0%", [-0.125, 0.06, 0.15]),
    "date": (["2025/3/15", "2025/4/20", "2025/12/8", "2026/1/1"], datetime(2025, 3, 15), "yyyy-mm-dd",
             [(datetime(y, m, d) - datetime(1899, 12, 30)).days for y, m, d in [(2025, 4, 20), (2025, 12, 8), (2026, 1, 1)]]),
    "code": (["工号0012", "工号0003", "工号0190", "工号1200"], "0012", "@", ["0003", "0190", "1200"]),
    "name": (["张三-研发", "欧阳明月-运营", "王五-采购", "陈一-财务"], "张三", "General", ["欧阳明月", "王五", "陈一"]),
    "suffix": (["张三-研发", "李四-华东-销售", "何五-华北-财务", "陆六-人事"], "研发", "General", ["销售", "财务", "人事"]),
    "bracket": (["张三（研发）", "李四(财务)", "周六【采购】", "陈五（人事）"], "研发", "General", ["财务", "采购", "人事"]),
    "mask": (["13800000001", "13900000002", "1234567", "15800000003"], "138****0001", "General", ["139****0002", None, "158****0003"]),
    "filtered": (["甲-研发", "乙-采购", "丙-财务", "丁-人事"], "研发", "General", ["采购", None, "人事"]),
    "hidden": (["甲-研发", "乙-采购", "丙-财务", "丁-人事"], "研发", "General", ["采购", None, "人事"]),
}


def fixture(path: Path, case: str) -> None:
    source, example, fmt, _ = CASES[case]
    with xlsxwriter.Workbook(path) as book:
        sh = book.add_worksheet("Sample")
        sh.set_column("A:C", 32)
        sh.write_row("A1", ["原始数据", "结果"])
        for r, value in enumerate(source, 1):
            sh.write_string(r, 0, value)
        sh.write(1, 1, example, book.add_format({"num_format": fmt}))
        if case == "filtered":
            sh.write_column("C1", ["状态", "keep", "keep", "skip", "keep"])
            sh.autofilter("A1:C5")
            sh.filter_column("C", "x == keep")
        if case in ("filtered", "hidden"):
            sh.set_row(3, None, None, {"hidden": True})
        sh.set_selection("B3")


def capture(sheet: Any, column: int = 2) -> list[dict]:
    result = []
    for row in range(2, 6):
        cell = sheet.Cells(row, column)
        value = cell.Value2
        kind = ("empty" if value is None else "text" if isinstance(value, str)
                else "number" if type(value) in (float, int) else "other")
        result.append({"value": value, "type": kind, "format": cell.NumberFormat,
                       "display": cell.Text, "formula": bool(cell.HasFormula),
                       "hidden": bool(cell.EntireRow.Hidden)})
        if result[-1]["formula"]:
            result[-1]["formula_text"] = cell.Formula
    return result


def expected_result(case: str, row: dict, expected: list) -> bool:
    after = row["after"]
    if len(after) != 4 or after[0] != row["before"][0]:
        return False
    for address, (cell, raw) in enumerate(zip(after[1:], expected), 3):
        kind = "empty" if raw is None else "text" if isinstance(raw, str) else "number"
        hidden = case in ("filtered", "hidden") and address == 4
        if (cell["value"], cell["type"], cell["formula"], cell["hidden"]) != (raw, kind, False, hidden):
            return False
        if case == "date" and cell["display"] != ("2025-04-20", "2025-12-08", "2026-01-01")[address - 3]:
            return False
        if case == "percent" and cell["display"] != ("-12.5%", "6%", "15%")[address - 3]:
            return False
    return True


def desktop_case(app: Any, path: Path, output: Path, anchor: str = "B3") -> dict:
    # Open read-only. SaveCopyAs targets a fresh file in this run only.
    book = app.Workbooks.Open(str(path), 0, True)
    try:
        sheet = book.Worksheets(1)
        before = capture(sheet)
        source_before = capture(sheet, 1)
        target = sheet.Range(anchor)
        target.Select()
        command_error = None
        try:
            target.FlashFill()
        except Exception as exc:
            # Some hosts report an unrecognized pattern as a COM exception.
            # Capture the actual sheet, never Undo a command that made no edits.
            command_error = str(exc)
        after = capture(sheet)
        source_after = capture(sheet, 1)
        changed = before != after
        undo = None
        repeated = None
        # Formula recalc or a format-only change need not belong to Flash Fill.
        filled = any(old["type"] == "empty" and not old["formula"] and new["type"] != "empty"
                     for old, new in zip(before, after))
        if filled and command_error is None and not app.Visible and app.Workbooks.Count == 1:
            try:
                app.Undo()
                undone = capture(sheet)
                undo = undone == before
                if undo:
                    target.Select()
                    target.FlashFill()
                    repeated = capture(sheet)
                    undo = repeated == after
            except Exception as exc:
                undo = str(exc)
        saved = capture(sheet)
        book.SaveCopyAs(str(output))
    finally:
        book.Close(False)
    book = app.Workbooks.Open(str(output), 0, True)
    try:
        reopened = capture(book.Worksheets(1))
        source_reopened = capture(book.Worksheets(1), 1)
    finally:
        book.Close(False)
    return {"before": before, "after": after, "repeated": repeated, "saved": saved,
            "reopened": reopened, "roundtrip": saved == reopened,
            "source_before": source_before, "source_after": source_after, "source_reopened": source_reopened,
            "changed": changed, "undo_then_repeat": undo, "command_error": command_error}


def desktop(host: str, run: Path, anchors: dict[str, str] | None = None) -> dict:
    before = set(win32process.EnumProcesses())
    app = win32com.client.DispatchEx(HOSTS[host])
    owned = False
    try:
        pid = win32process.GetWindowThreadProcessId(int(app.Hwnd))[1]
        if not pid or pid in before or app.Visible or app.Workbooks.Count:
            raise RuntimeError("independent hidden empty Office process not confirmed, skipped")
        owned = True
        app.DisplayAlerts = False
        result = {"version": str(app.Version), "pid": pid, "cases": {}}
        try:
            exe = Path(app.Path) / ("et.exe" if host == "wps" else "EXCEL.EXE")
            version = win32api.GetFileVersionInfo(str(exe), "\\")
            words = (version["FileVersionMS"], version["FileVersionLS"])
            result["file_version"] = ".".join(str(v) for word in words for v in (word >> 16, word & 65535))
        except Exception as exc:
            result["file_version_unavailable"] = str(exc)
        for case, anchor in (anchors or dict.fromkeys(CASES, "B3")).items():
            if app.Visible or app.Workbooks.Count:
                raise RuntimeError("Office process no longer isolated, stopped")
            try:
                row = desktop_case(app, run / f"{case}.xlsx", run / f"{host}-{case}.xlsx", anchor)
            except Exception as exc:
                row = {"error": str(exc)}
            result["cases"][case] = row
            print(host, case, row.get("error", "ok" if row.get("changed") else "unchanged"), flush=True)
        return result
    finally:
        if owned and not app.Visible and not app.Workbooks.Count:
            app.Quit()
        del app
        gc.collect()


def probe(*args: object) -> dict:
    p = subprocess.run([str(PROBE), *map(str, args)], capture_output=True, encoding="utf-8")
    if p.returncode:
        raise RuntimeError(p.stderr.strip() or f"exit {p.returncode}")
    return json.loads(p.stdout)


def stress(n: int) -> dict:
    # One fresh process per size. Sample its OS lifetime high water mark, not total system memory.
    peak = 0
    start = time.perf_counter()
    with subprocess.Popen([str(PROBE), "stress", str(n)], stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, encoding="utf-8") as p:
        while p.poll() is None:
            info = win32process.GetProcessMemoryInfo(int(p._handle))
            peak = max(peak, info["PeakWorkingSetSize"])
            time.sleep(0.01)
        stdout, stderr = p.communicate()
    if p.returncode:
        raise RuntimeError(stderr.strip() or f"exit {p.returncode}")
    data = json.loads(stdout)
    data.update(peak_working_set_mib=round(peak / 2**20, 2), elapsed_s=round(time.perf_counter() - start, 3))
    return data


def save(report: dict, path: Path) -> None:
    path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")


def main() -> int:
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--mode", choices=("all", "compare", "stress"), default="all")
    cli.add_argument("--hosts", nargs="*", choices=tuple(HOSTS), default=list(HOSTS))
    args = cli.parse_args()
    if not PROBE.is_file():
        cli.error("build sheetcore --example flash_fill_probe first")
    base = TARGET / "flash-verify"
    base.mkdir(parents=True, exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="run-", dir=base))
    print("Report directory", run, flush=True)
    os.environ["TEMP"] = os.environ["TMP"] = str(run)
    path = run / "report.json"
    with PROBE.open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    report = {"started": datetime.now().astimezone().isoformat(), "profile": "debug",
              "probe_sha256": digest,
              "head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()}
    failures = []
    if args.mode != "stress":
        cellan = report["cellan"] = {}
        for case, (_, _, _, expected) in CASES.items():
            source = run / f"{case}.xlsx"
            fixture(source, case)
            try:
                row = probe("workbook", source, run / f"cellan-{case}.xlsx")
                row["expected"] = expected
                row["expected_ok"] = expected_result(case, row, expected)
                if not (row["expected_ok"] and row["roundtrip"] and row["undo_redo"]):
                    failures.append(f"cellan {case}")
            except Exception as exc:
                row = {"error": str(exc)}
                failures.append(f"cellan {case}")
            print("cellan", case, row.get("error", row.get("expected_ok")), flush=True)
            cellan[case] = row
        save(report, path)
        for host in args.hosts:
            try:
                result = desktop(host, run)
                for case, row in result["cases"].items():
                    if ("error" in row or not row["roundtrip"] or not row["changed"]
                            or row["undo_then_repeat"] is not True):
                        failures.append(f"{host} {case}")
                    if "after" in row and "after" in cellan[case]:
                        row["diff_vs_cellan"] = {
                            f"B{i}": [k for k in left if left[k] != right[k]]
                            for i, (left, right) in enumerate(zip(row["after"], cellan[case]["after"]), 2)
                            if left != right
                        }
                report[host] = result
            except Exception as exc:
                report[host] = {"error": str(exc)}
                failures.append(host)
            save(report, path)
    if args.mode != "compare":
        sizes = report["stress"] = []
        for n in ROWS:
            try:
                row = stress(n)
            except Exception as exc:
                row = {"rows": n, "error": str(exc)}
                failures.append(f"stress {n}")
            sizes.append(row)
            print(row, flush=True)
            save(report, path)
    report["failures"] = failures
    save(report, path)
    return int(bool(failures))


if __name__ == "__main__":
    raise SystemExit(main())
