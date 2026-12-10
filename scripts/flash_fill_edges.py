#!/usr/bin/env python3
"""Synthetic WPS/CELLAN comparison for less regular Ctrl+E inputs.

Run with --hosts wps for a desktop-only capture, or --hosts cellan cellan_totals
for the default and include-source-totals plans. CELLAN runs the first candidate
and reports needs_confirmation separately from the application UI.
"""
from __future__ import annotations

import argparse
from datetime import datetime
import hashlib
import os
import tempfile
from pathlib import Path

import xlsxwriter

from flash_fill_compare import PROBE, TARGET, desktop, probe, save

# Each series is run twice, with one example at B2 and then B2:B3 populated.
TEXT = {
    "tagged": (["本次采购由经办人：张三，提交申请。", "办公用品由经办人：李四，提交申请。", "经办人：王五，已完成付款。", "项目验收完成，经办人：欧阳明月。"], ["张三", "李四"]),
    "currency": (["金额：100元，已付", "已付，金额=￥23.50", "应付金额: -18.60元", "金额：1,234.56元（含税）"], [100, 23.5]),
    "labels": (["姓名：张三，部门：研发", "姓名:李四,部门:财务", "部门：采购，姓名：王五", "赵六｜部门=人事"], ["研发", "财务"]),
    "sentence": (["张三在研发部工作", "李四在财务部工作", "王五现任采购部主管", "陈六来自人事部"], ["研发部", "财务部"]),
    "reorder": (["姓名：张三；部门：研发；地点：北京", "部门：财务；姓名：李四；地点：广州", "地点：上海；部门：采购；姓名：王五", "姓名：周六；地点：杭州；部门：人事"], ["研发", "财务"]),
    "mixed": (["张三-研发", "李四（财务）", "王五-采购", "周六（人事）"], ["研发", "财务"]),
    "prose": (["张三今天报销差旅费", "王五申请采购办公用品", "上午由李四出面签约", "这张订单转交给陈六处理"], ["张三", "王五"]),
    "unknown": (["今天晴朗，适宜郊游", "季度报表已发送", "厨房有两份甜点", "明早会议取消"], ["周一", "周二"]),
}
# Literal expectations for the complete target column, including the examples.
# A different label ("应付金额") is not interchangeable with "金额".
EXPECTED_TEXT = {
    "tagged": ["张三", "李四", "王五", "欧阳明月"],
    "currency": [100, 23.5, None, 1234.56],
    "labels": ["研发", "财务", "采购", "人事"],
    "sentence": ["研发部", "财务部", "采购部", "人事部"],
    "reorder": ["研发", "财务", "采购", "人事"],
    "mixed_1": ["研发", None, "采购", None],
    "mixed_2": ["研发", "财务", "采购", "人事"],
    "prose": ["张三", "王五", "李四", "陈六"],
    "unknown_1": ["周一", None, None, None],
    "unknown_2": ["周一", "周二", None, None],
}
FORMULAS = {
    "sum": ("=SUM(A2:A3)", 35),
    "nested": ("=ROUND(SUM(A2:A3),0)", 35),
    "subtotal": ("=SUBTOTAL(9,A2:A3)", 35),
    "sumif": ('=SUMIF(A2:A3,">0")', 35),
    "sumifs": ('=SUMIFS(A2:A3,A2:A3,">0")', 35),
    "aggregate": ("=_xlfn.AGGREGATE(9,6,A2:A3)", 35),
    "horizontal": ("=SUM(C4:D4)", 35),
    "lookup": ("=INDEX(A2:A3,2)", 23),
}
TOTALS = {"sum", "nested", "subtotal", "sumif", "sumifs", "aggregate"}
OTHER = ["target", "target_empty", "target_match", "label_total", "table_total"]


def fixture(path: Path, name: str, examples: int) -> None:
    with xlsxwriter.Workbook(path) as book:
        sh = book.add_worksheet("Sample")
        sh.set_column("A:D", 56)
        sh.write_row("A1", ["原始数据", "结果"])
        if name in TEXT:
            source, values = TEXT[name]
            sh.write_column("A2", source)
            sh.write_column("B2", values[:examples])
        elif name in FORMULAS:
            fmt = book.add_format({"num_format": '0"元"'})
            sh.write_column("A2", [12, 23, None, 41], fmt)
            formula, cached = FORMULAS[name]
            sh.write_formula("A4", formula, fmt, cached)
            if name == "horizontal":
                sh.write_row("C4", [18, 17])
            sh.write_number("B2", 12)
        elif name == "label_total":
            sh.write_column("A2", ["12元", "23元", "合计35元", "41元"])
            sh.write_number("B2", 12)
        elif name == "table_total":
            sh.write_column("A2", [12, 23, 41])
            sh.add_table("A1:A5", {"total_row": True, "columns": [
                {"header": "原始数据", "total_function": "sum", "total_value": 76}
            ]})
            sh.write_number("B2", 12)
        else:
            sh.write_column("A2", ["张三-研发", "李四-财务", "王五-采购", "周六-人事"])
            sh.write_string("B2", "研发")
            formula, cached = {
                "target": ('="保留"', "保留"),
                "target_empty": ('=""', ""),
                "target_match": ('="采购"', "采购"),
            }[name]
            sh.write_formula("B4", formula, None, cached)
        sh.set_selection(f"B{2 + examples}")


def check(row: dict, host: str, key: str) -> list[str]:
    if "error" in row:
        return [row["error"]]
    issues = []
    if not row["roundtrip"]:
        issues.append("target differs after reopen")
    if row["source_before"] != row["source_after"]:
        issues.append("source changed during Flash Fill")
    if row["source_after"] != row["source_reopened"]:
        issues.append("source differs after reopen")
    name, count = key.rsplit("_", 1)
    if row["before"][:int(count)] != row["after"][:int(count)]:
        issues.append("typed example changed")
    for old, new in zip(row["before"], row["after"]):
        if old["formula"] and (not new["formula"] or old.get("formula_text") != new.get("formula_text")):
            issues.append("target formula changed")
    undo = row.get("undo_redo") if host.startswith("cellan") else row.get("undo_then_repeat")
    if row["changed"] and undo is not True:
        issues.append("change not verified by undo/replay")
    if not row["changed"] and undo:
        issues.append("unexpected undo on unchanged data")
    # A rejected pattern or an existing formula is an observation, not a
    # successful fill. The actual return and cell snapshots stay in the report.
    if row.get("command_error") and row["changed"]:
        issues.append("command errored after changing data")
    if (not host.startswith("cellan") and row.get("command_error") and name not in
            {"target", "target_empty", "target_match", "table_total", "unknown"}):
        issues.append(f"unexpected desktop command error: {row['command_error']}")
    if host.startswith("cellan"):
        if row["include_source_totals"] != (host == "cellan_totals"):
            issues.append("wrong source-total mode")
        values = [c["value"] for c in row["after"]]
        if name in TEXT:
            expected = EXPECTED_TEXT[key if key in EXPECTED_TEXT else name]
            row["expected"] = expected
            if values != expected or any(c["formula"] for c in row["after"]):
                issues.append(f"expected {expected!r}, got {values!r}")
        if name in FORMULAS:
            middle = None if name in TOTALS and host == "cellan" else FORMULAS[name][1]
            if values != [12, 23, middle, 41]:
                issues.append("source formula policy mismatch")
        if name == "label_total" and values != [12, 23, None, 41]:
            issues.append("text total not protected")
        if name == "table_total" and values != [12, 23, 41, None]:
            issues.append("table total not protected")
        if name.startswith("target") and (values[1] != "财务" or values[3] != "人事"):
            issues.append("unexpected fill around protected target")
    return issues


def main() -> int:
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--hosts", nargs="+", choices=["wps", "cellan", "cellan_totals", "excel"],
                     default=["wps", "cellan", "cellan_totals"])
    args = cli.parse_args()
    if any(h.startswith("cellan") for h in args.hosts) and not PROBE.is_file():
        cli.error("build sheetcore --example flash_fill_probe first")
    base = TARGET / "flash-verify"
    base.mkdir(exist_ok=True, parents=True)
    run = Path(tempfile.mkdtemp(prefix="edges-", dir=base))
    os.environ["TEMP"] = os.environ["TMP"] = str(run)
    print(run, flush=True)
    anchors = {}
    for name in [*TEXT, *FORMULAS, *OTHER]:
        for count in ([1, 2] if name in TEXT else [1]):
            key = f"{name}_{count}"
            fixture(run / f"{key}.xlsx", name, count)
            anchors[key] = f"B{2+count}"
    report = {"started": datetime.now().astimezone().isoformat(), "anchors": anchors,
              "text": TEXT, "formulas": FORMULAS, "failures": []}
    for host in dict.fromkeys(args.hosts):
        if host.startswith("cellan"):
            with PROBE.open("rb") as binary:
                report["probe_sha256"] = hashlib.file_digest(binary, "sha256").hexdigest()
            rows = {}
            for key, anchor in anchors.items():
                try:
                    flags = ["--include-source-totals"] if host == "cellan_totals" else []
                    rows[key] = probe("workbook", run / f"{key}.xlsx", run / f"{host}-{key}.xlsx",
                                      anchor, *flags)
                except Exception as e:
                    rows[key] = {"error": str(e)}
            report[host] = {"cases": rows}
        else:
            report[host] = desktop(host, run, anchors)
        for key, row in report[host]["cases"].items():
            for issue in check(row, host, key):
                report["failures"].append(f"{host} {key}: {issue}")
            print(host, key, [v["value"] for v in row.get("after", [])],
                  row.get("error") or row.get("command_error") or "", flush=True)
        save(report, run / "report.json")
    if "cellan" in report:
        for host in ("wps", "excel", "cellan_totals"):
            for key, row in report.get(host, {}).get("cases", {}).items():
                baseline = report["cellan"]["cases"][key]
                if "after" in row and "after" in baseline:
                    row["diff_vs_cellan"] = {
                        f"B{i}": sorted(k for k in left.keys() | right.keys() if left.get(k) != right.get(k))
                        for i, (left, right) in enumerate(zip(row["after"], baseline["after"]), 2)
                        if left != right
                    }
                    if host == "cellan_totals":
                        changed = set(row["diff_vs_cellan"])
                        expected = {"B4"} if key.rsplit("_", 1)[0] in TOTALS else set()
                        if changed != expected:
                            report["failures"].append(f"{key}: unexpected mode differences {sorted(changed)}")
        save(report, run / "report.json")
    for failure in report["failures"]:
        print("FAIL", failure, flush=True)
    return int(bool(report["failures"]))


if __name__ == "__main__":
    raise SystemExit(main())
