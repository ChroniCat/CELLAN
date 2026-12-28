#!/usr/bin/env python3
"""CELLAN 外置真实工作簿端到端验收脚本（默认样本目录：D:\\CELLAN-acceptance）。

完整闭环：
  1. 将外置目录的全部 .xlsx 以纯字节只读复制到独立演练区（默认 D:\\CELLAN-build\\acceptance-run\\stage），
     保持原目录绝对只读，不携带 NTFS Zone.Identifier，且保留 01/02/03 跨工作簿外链关系；
  2. 编译并调用 `sheetcore --example acceptance_probe`（编译缓存位于本工作树的 target），
     逐本执行：打开诊断 → 全量重算 → 检查点校验 → 交互改动传播 → 透视表日期筛选格式化与计算 →
     自动筛选日期格式化 → 落盘保存 → 二次重开校验；
  3. 驱动本机桌面 Office COM（`--host auto|excel|wps|both|none`，DispatchEx 独立进程，不碰用户当前打开窗口）：
     - 打开原文件建立真值基线（工作表/可见性/透视表字段方向/图表/表格/批注/页面设置/名称/检查点）；
     - 打开 CELLAN 保存后的副本，全量校验并输出逐项差异；
     - `auto` 模式优先尝试 Microsoft Excel，若宿主因策略/受保护视图无法打开原文件，则自动降级到 WPS (`ket.Application`) 并如实记录原因；
  4. 生成可读 Markdown 报告（report.md）与结构化 JSON（report.json）。
"""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import math
import os
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime
from pathlib import Path
from typing import Any

if __package__:
    from .formula_diff.output_paths import FileOutputs, check_paths, check_workbook
else:
    from formula_diff.output_paths import FileOutputs, check_paths, check_workbook


ROOT = Path(__file__).resolve().parent.parent


def _safe(fn, default=None):
    try:
        return fn()
    except Exception:
        return default


def cargo_bin() -> str:
    found = shutil.which("cargo")
    if found:
        return found
    cand = Path.home() / ".cargo" / "bin" / "cargo.exe"
    if cand.exists():
        return str(cand)
    return "cargo"


def candidate_source() -> dict[str, Any]:
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=ROOT, text=True).strip()

    try:
        return {"commit": git("rev-parse", "--verify", "HEAD"),
                "dirty": bool(git("status", "--porcelain"))}
    except (OSError, subprocess.CalledProcessError) as exc:
        raise ValueError("无法确认验收候选的 Git 版本") from exc


def local_target(override: str | None) -> Path:
    local = ROOT / "target"
    if local.resolve() != local:
        raise ValueError("本工作树 target 指向其他目录")
    requested = (ROOT / override).resolve() if override else local
    if not requested.is_relative_to(local):
        raise ValueError(f"验收编译目录须在当前工作树的 target 内 {requested}")
    return requested


def probe_version(exe: Path):
    version = FileOutputs([exe], []).inputs[exe]
    if version.digest is None:
        raise FileNotFoundError(exe)
    return version


def build_probe(target_dir: Path, temp_dir: Path, release: bool):
    env = dict(os.environ)
    cargo = cargo_bin()
    env["PATH"] = str(Path(cargo).parent) + os.pathsep + env.get("PATH", "")
    env["CARGO_TARGET_DIR"] = str(target_dir)
    env["TEMP"] = str(temp_dir)
    env["TMP"] = str(temp_dir)
    temp_dir.mkdir(parents=True, exist_ok=True)
    cmd = [cargo, "build", "--locked", "--offline", "-p", "sheetcore", "--example", "acceptance_probe"]
    if release:
        cmd.append("--release")
    print(f"[build] {' '.join(cmd)} (CARGO_TARGET_DIR={target_dir})")
    proc = subprocess.run(cmd, cwd=ROOT, env=env)
    if proc.returncode != 0:
        raise RuntimeError(f"acceptance_probe 编译失败（exit={proc.returncode}）")
    profile = "release" if release else "debug"
    exe = target_dir / profile / "examples" / "acceptance_probe.exe"
    if not exe.exists():
        exe = target_dir / profile / "examples" / "acceptance_probe"
    if not exe.exists():
        raise FileNotFoundError(f"未找到编译产物：{exe}")
    if not exe.resolve().is_relative_to(target_dir):
        raise ValueError("编译产物指向其他目录")
    return probe_version(exe)


@contextmanager
def office_activation(provider: str):
    # Shared with scripts/office-session.ps1. Two simultaneous DispatchEx calls
    # can otherwise both see a newly created, empty server as their own.
    import win32api
    import win32event

    handle = win32event.CreateMutex(None, False, "Local\\CELLAN.NativeOffice." + provider)
    try:
        status = win32event.WaitForSingleObject(handle, 60_000)
        if status not in (win32event.WAIT_OBJECT_0, win32event.WAIT_ABANDONED):
            raise RuntimeError("Office 实例启动超时")
        try:
            yield
        finally:
            win32event.ReleaseMutex(handle)
    finally:
        win32api.CloseHandle(handle)


def running_office_pids() -> set[int]:
    import win32process

    pids = set(win32process.EnumProcesses())
    if not pids:
        raise RuntimeError("无法确认已有进程")
    return pids


def office_pid_from_hwnd(window: int) -> int:
    import win32process

    return win32process.GetWindowThreadProcessId(window)[1] if window else 0


def idle_office(app: Any, pid: int) -> bool:
    count = app.Workbooks.Count
    visible = app.Visible
    return (type(count) is int and count == 0 and type(visible) in (bool, int) and not visible
            and office_pid_from_hwnd(app.Hwnd) == pid)


def prog_id_for(host: str) -> str:
    return "Excel.Application" if host == "excel" else "KET.Application"


def checkpoint_number(value: Any) -> float | None:
    # Read the underlying Value2. Exclude bools, numeric strings,
    # and VT_ERROR values surfaced by pywin32 as signed Excel HRESULTs.
    if type(value) not in (int, float) or not math.isfinite(value):
        return None
    if type(value) is int and value < 0 and (value & 0xFFFF0000) == 0x800A0000:
        return None
    return float(value)


def office_snapshot(host: str, path: Path) -> dict[str, Any]:
    import win32com.client  # type: ignore

    app = None
    book = None
    owned_pid = None
    t0 = time.perf_counter()
    try:
        provider = prog_id_for(host)
        with office_activation(provider):
            before = running_office_pids()
            app = win32com.client.DispatchEx(provider)
            pid = office_pid_from_hwnd(app.Hwnd)
            if pid <= 0 or pid in before or not idle_office(app, pid):
                raise RuntimeError(f"拒绝使用已有、忙碌或归属不明的 {host} 实例")
            owned_pid = pid
        app.Visible = False
        _safe(lambda: setattr(app, "DisplayAlerts", False))
        _safe(lambda: setattr(app, "AskToUpdateLinks", False))
        book = app.Workbooks.Open(str(path), 0, True)

        sheets = []
        checkpoints: list[dict[str, Any]] = []
        for si in range(1, int(book.Worksheets.Count) + 1):
            sh = book.Worksheets(si)
            sname = str(sh.Name)
            tables = []
            for ti in range(1, int(_safe(lambda: sh.ListObjects.Count, 0)) + 1):
                t = sh.ListObjects(ti)
                tables.append({"name": str(t.Name), "range": str(_safe(lambda: t.Range.Address(0, 0), ""))})
            charts = []
            for ci in range(1, int(_safe(lambda: sh.ChartObjects().Count, 0)) + 1):
                co = sh.ChartObjects(ci)
                charts.append({
                    "name": str(_safe(lambda: co.Name, "")),
                    "series": int(_safe(lambda: co.Chart.SeriesCollection().Count, 0)),
                })
            pivots = []
            for pi in range(1, int(_safe(lambda: sh.PivotTables().Count, 0)) + 1):
                pt = sh.PivotTables(pi)
                fields = []
                for fi in range(1, int(_safe(lambda: pt.PivotFields().Count, 0)) + 1):
                    f = pt.PivotFields(fi)
                    ori = int(_safe(lambda: f.Orientation, 0))
                    if ori != 0:
                        fields.append({"name": str(f.Name), "orientation": ori})
                pivots.append({"name": str(pt.Name), "active_fields": fields})

            info = {
                "name": sname,
                "visible": int(_safe(lambda: sh.Visible, -1)),
                "cf": int(_safe(lambda: sh.Cells.FormatConditions.Count, 0)),
                "tables": len(tables),
                "charts": len(charts),
                "pivots": pivots,
                "comments": int(_safe(lambda: sh.Comments.Count, 0)),
                "page": {
                    "orientation": int(_safe(lambda: sh.PageSetup.Orientation, 0)),
                    "paper": int(_safe(lambda: sh.PageSetup.PaperSize, 0)),
                },
            }
            sheets.append(info)

            if sname == "检查点":
                h5 = str(_safe(lambda: sh.Cells(5, 6).Text, "") or "")
                schema_a = ("状态" in h5) or ("判定" in h5)
                for r in range(6, 202):
                    cid = str(_safe(lambda: sh.Cells(r, 1).Text, "") or "").strip()
                    if not cid:
                        continue
                    if schema_a:
                        st = str(_safe(lambda: sh.Cells(r, 6).Text, "") or "").strip()
                        if st:
                            checkpoints.append({
                                "id": cid,
                                "name": str(_safe(lambda: sh.Cells(r, 2).Text, "") or ""),
                                "actual": str(_safe(lambda: sh.Cells(r, 3).Text, "") or ""),
                                "status": st,
                            })
                    else:
                        actual_txt = str(_safe(lambda: sh.Cells(r, 5).Text, "") or "").strip()
                        if actual_txt:
                            checkpoints.append({
                                "id": cid,
                                "name": str(_safe(lambda: sh.Cells(r, 3).Text, "") or ""),
                                "actual": actual_txt,
                                "expected": str(_safe(lambda: sh.Cells(r, 4).Text, "") or "").strip(),
                                "expected_value": checkpoint_number(_safe(lambda: sh.Cells(r, 4).Value2, None)),
                                "actual_value": checkpoint_number(_safe(lambda: sh.Cells(r, 5).Value2, None)),
                            })

        names_count = 0
        for ni in range(1, int(_safe(lambda: book.Names.Count, 0)) + 1):
            key = str(_safe(lambda: book.Names(ni).Name, ""))
            if not key.startswith("_sc_"):
                names_count += 1

        return {
            "host": host,
            "ok": True,
            "open_ms": int((time.perf_counter() - t0) * 1000),
            "version": str(_safe(lambda: app.Version, "")),
            "sheet_count": len(sheets),
            "sheets": sheets,
            "defined_names": names_count,
            "checkpoints": checkpoints,
        }
    except Exception as exc:
        return {
            "host": host,
            "ok": False,
            "open_ms": int((time.perf_counter() - t0) * 1000),
            "error": f"{type(exc).__name__}: {exc}",
        }
    finally:
        if book is not None:
            _safe(lambda: book.Close(False))
        if owned_pid is not None and _safe(lambda: idle_office(app, owned_pid)):
            _safe(lambda: app.Quit())


def diff_office(base: dict[str, Any], saved: dict[str, Any]) -> list[str]:
    host = base.get("host", "office").upper()
    if not base.get("ok"):
        return [f"原文件 {host} 打开失败：{base.get('error')}"]
    if not saved.get("ok"):
        return [f"保存副本 {host} 打开失败（疑似损坏或需修复）：{saved.get('error')}"]

    diffs: list[str] = []
    if base["sheet_count"] != saved["sheet_count"]:
        diffs.append(f"工作表数量不一致：{base['sheet_count']} -> {saved['sheet_count']}")

    base_map = {s["name"]: s for s in base["sheets"]}
    saved_map = {s["name"]: s for s in saved["sheets"]}
    for sname, bs in base_map.items():
        if sname not in saved_map:
            diffs.append(f"缺少工作表：{sname}")
            continue
        ss = saved_map[sname]
        for key, label in [
            ("visible", "可见性"),
            ("tables", "表格数"),
            ("charts", "图表数"),
            ("comments", "批注数"),
            ("cf", "条件格式数"),
        ]:
            if bs[key] != ss[key]:
                diffs.append(f"[{sname}] {label}不一致：{bs[key]} -> {ss[key]}")
        if bs["pivots"] != ss["pivots"]:
            diffs.append(f"[{sname}] 透视表结构变化：{bs['pivots']} -> {ss['pivots']}")
        if bs["page"] != ss["page"]:
            diffs.append(f"[{sname}] 页面设置变化：{bs['page']} -> {ss['page']}")

    if base["defined_names"] != saved["defined_names"]:
        diffs.append(f"定义名称数量不一致：{base['defined_names']} -> {saved['defined_names']}")

    base_cp = {c["id"]: c for c in base.get("checkpoints", [])}
    saved_cp = {c["id"]: c for c in saved.get("checkpoints", [])}
    for cid, bc in base_cp.items():
        sc = saved_cp.get(cid)
        if sc is None:
            diffs.append(f"[检查点 {cid}] 副本缺失")
        elif bc.get("status") != sc.get("status"):
            diffs.append(f"[检查点 {cid}] 状态变化：{bc.get('status')} -> {sc.get('status')} (actual={sc.get('actual')})")
        elif "status" not in bc and bc.get("actual") != sc.get("actual"):
            diffs.append(f"[检查点 {cid}] 数值变化：{bc.get('actual')} -> {sc.get('actual')}")

    return diffs


def run_office_verification(mode: str, staged: Path, saved: Path) -> tuple[str, list[dict[str, Any]], list[str]]:
    """按 host 模式运行本机 Office COM 比对。返回 (实际使用宿主摘要, 原始结果列表, 阻断/差异汇总)。"""
    if mode == "none":
        return "跳过", [], []

    notes: list[str] = []
    hosts_to_run = ["excel", "wps"] if mode == "both" else ([mode] if mode in ("excel", "wps") else ["excel"])
    runs: list[dict[str, Any]] = []

    if mode == "auto":
        base = office_snapshot("excel", staged)
        if base.get("ok"):
            out = office_snapshot("excel", saved)
            diffs = diff_office(base, out)
            runs.append({"host": "excel", "base": base, "saved": out, "diffs": diffs})
            return f"Excel {base.get('version', '')}".strip(), runs, diffs
        # 若本机 Excel COM 受策略/受保护视图限制连原文件都打不开，自动降级 WPS 验证并如实标注
        excel_err = base.get("error", "unknown")
        notes.append(f"Excel COM 未能打开原文件，已自动切换 WPS 复核。{excel_err}")
        wbase = office_snapshot("wps", staged)
        wout = office_snapshot("wps", saved)
        wdiffs = diff_office(wbase, wout)
        runs.append({"host": "wps", "base": wbase, "saved": wout, "diffs": wdiffs, "fallback_note": notes[0]})
        return f"WPS {wbase.get('version', '')} (Excel降级)".strip(), runs, wdiffs

    all_diffs: list[str] = []
    labels: list[str] = []
    for h in hosts_to_run:
        base = office_snapshot(h, staged)
        out = office_snapshot(h, saved) if base.get("ok") else {"host": h, "ok": False, "error": "skipped because base failed"}
        diffs = diff_office(base, out)
        runs.append({"host": h, "base": base, "saved": out, "diffs": diffs})
        labels.append(f"{h.upper()} {base.get('version', '')}".strip())
        all_diffs.extend(f"[{h.upper()}] {d}" for d in diffs)
    return " + ".join(labels), runs, all_diffs


REGISTERED_POINTS = {
    "01_formula_engine.xlsx": {f"CHK-{n:03}" for n in range(1, 11)},
    "02_rendering_layout.xlsx": {"V02", "V03", "V04", "V05", "V15"},
    "03_data_pivots.xlsx": ({f"D{n:03}" for n in range(1, 17)}
                            | {f"R{n}" for n in range(1, 9)} | {f"M{n}" for n in range(1, 13)}),
}


def checkpoint_issues(probe: dict[str, Any], sample: str) -> list[str]:
    issues = []
    required = REGISTERED_POINTS.get(sample)
    points, reloaded = probe["checkpoints"], probe["reload_checkpoints"]
    for label, cp in [("重算", points), ("保存重开", reloaded)]:
        ids = cp["ids"]
        if cp["failed"] or len(ids) != len(set(ids)):
            issues.append(f"{label}检查点失败或编号重复，已通过 {cp['passed']}/{cp['total']}")
        if required is not None and (not cp["present"] or set(ids) != required):
            issues.append(f"{label}检查点编号与清单不符，应有 {len(required)} 项，实有 {len(set(ids))} 项")
    if points["present"] != reloaded["present"] or set(points["ids"]) != set(reloaded["ids"]):
        issues.append("保存重开后检查点清单已改变")
    if sample == "01_formula_engine.xlsx" and not any(
            item["name"] == "deep_chain_B14_plus_1_and_restore" and item["passed"] is True
            for item in probe["mutations"]):
        issues.append("缺少 B14 到 C10 的深度依赖链改动与还原验证")
    if sample == "03_data_pivots.xlsx" and (probe["pivots"] != 4 or len(probe["pivot_checks"]) != 4):
        issues.append("透视样本须完整核对 4 张透视表")
    if sample == "02_rendering_layout.xlsx" and (probe["charts"], probe["tables"], probe["notes"]) != (45, 14, 48):
        issues.append("版式样本须包含 45 张图表、14 张表和 48 条批注")
    return issues


def office_issues(sample: str, base: dict[str, Any], saved: dict[str, Any]) -> list[str]:
    issues = []
    required = REGISTERED_POINTS.get(sample)
    numeric_sample = sample == "02_rendering_layout.xlsx"
    before, after = base["checkpoints"], saved["checkpoints"]
    for label, items in (("原件", before), ("保存副本", after)):
        ids = {item["id"] for item in items}
        if len(items) != len(ids) or (required is not None and ids != required):
            issues.append(f"{label}检查点编号缺失、重复或与固定样本不符")
        for item in items:
            point = f"{label}检查点 {item['id']}"
            if required is not None and ("status" not in item) != numeric_sample:
                issues.append(f"{point} 与登记的检查方式不符")
            elif "status" in item:
                if not isinstance(item["status"], str) or item["status"].strip().upper() != "PASS":
                    issues.append(f"{point} 未通过")
            else:
                # Compare each observation with its own reference before comparing
                # the pair. Unregistered nonnumeric rows can be explanatory notes.
                expected = checkpoint_number(item.get("expected_value"))
                actual = checkpoint_number(item.get("actual_value"))
                if numeric_sample or expected is not None:
                    if expected is None or actual is None or abs(actual - expected) > 0.02:
                        issues.append(f"{point} 缺少数值或与预期相差超过 0.02")
    if {x["id"]: x for x in before} != {x["id"]: x for x in after}:
        issues.append("保存副本的检查点、结果或基准值改变")

    orig = {s["name"]: s for s in base["sheets"]}
    copy = {s["name"]: s for s in saved["sheets"]}
    if (base["sheet_count"] != saved["sheet_count"] or orig.keys() != copy.keys()
            or len(orig) != base["sheet_count"] or len(copy) != saved["sheet_count"]):
        issues.append("工作表数量或名称改变")
    if numeric_sample:
        dimensions = ("charts", "tables", "comments", "cf")
        if tuple(sum(s[k] for s in orig.values()) for k in dimensions) != (45, 14, 48, 267):
            issues.append("版式样本原件的图表、表格、批注或条件格式缺少实测证据")
        for name in orig.keys() & copy.keys():
            for key in (*dimensions, "page"):
                if (orig[name][key] != copy[name][key]
                        or (key == "page" and not all(orig[name][key].values()))):
                    issues.append(f"版式样本 {name} 的 {key} 发生变化或未读取")
    if sample == "03_data_pivots.xlsx":
        if sum(len(s["pivots"]) for s in orig.values()) != 4:
            issues.append("原件未读到全部透视表")
        for name in orig.keys() & copy.keys():
            if any(orig[name][key] != copy[name][key] for key in ("pivots", "tables", "visible")):
                issues.append(f"透视样本 {name} 的透视字段、表格或可见性改变")
    return issues


def evaluate_workbook_verdict(probe: dict[str, Any], office_runs: list[dict[str, Any]]) -> tuple[bool, list[str]]:
    hard_issues: list[str] = []
    if probe.get("load_fatal"):
        hard_issues.append("打开存在致命诊断错误")
    if probe.get("reload_fatal"):
        hard_issues.append("保存后二次重开存在致命诊断错误")
    if probe.get("sheets") != probe.get("reload_sheets"):
        hard_issues.append(f"重开后工作表数量变化：{probe.get('sheets')} -> {probe.get('reload_sheets')}")
    if probe.get("pivots") != probe.get("reload_pivots"):
        hard_issues.append(f"重开后透视表数量变化：{probe.get('pivots')} -> {probe.get('reload_pivots')}")
    sample = Path(probe["input"]).name.casefold()
    hard_issues.extend(checkpoint_issues(probe, sample))
    for m in probe.get("mutations", []):
        if not m.get("passed"):
            hard_issues.append(f"交互改动传播失败：{m.get('name')} ({m.get('detail')})")
    for p in probe.get("pivot_checks", []):
        if not p.get("compute_ok"):
            hard_issues.append(f"透视表计算失败：{p.get('name')} ({p.get('error')})")
        for df in p.get("date_fields", []):
            if df.get("raw_serial_leaks", 0) > 0:
                hard_issues.append(
                    f"透视表日期筛选退化为序列号：{p.get('name')}.{df.get('field_name')} ({df.get('raw_serial_leaks')} 项)"
                )
    for fc in probe.get("filter_date_checks", []):
        if not fc.get("ok"):
            hard_issues.append(
                f"自动筛选日期列格式化异常：{fc.get('sheet')}!{fc.get('header')} -> {fc.get('formatted_display')}"
            )
    for run in office_runs:
        if not run["base"].get("ok"):
            hard_issues.append(f"{run['host'].upper()} 打开原文件失败：{run['base'].get('error')}")
        elif not run["saved"].get("ok"):
            hard_issues.append(f"{run['host'].upper()} 打开保存副本失败：{run['saved'].get('error')}")
        else:
            blockers = office_issues(sample, run["base"], run["saved"])
            run["blockers"] = blockers
            hard_issues.extend(f"{run['host'].upper()} {problem}" for problem in blockers)
    return len(hard_issues) == 0, hard_issues


def read_probe_result(staged: Path, saved: Path, report: Path, saved_digest: bytes) -> dict[str, Any]:
    data = json.loads(report.read_text(encoding="utf-8"))
    if (not isinstance(data, dict) or data.get("input") != str(staged)
            or data.get("output") != str(saved) or data.get("output_bytes") != saved.stat().st_size
            or data.get("output_sha256") != saved_digest.hex()):
        raise ValueError(f"探针报告与本轮输入、保存副本不匹配：{staged.name}")
    counts = ("load_ms", "save_ms", "recalc_ms", "sheets", "reload_sheets", "formulas", "charts",
              "pivots", "reload_pivots", "tables", "notes", "load_problem_count", "reload_problem_count")
    lists = ("load_problems_sample", "mutations", "pivot_checks", "filter_date_checks")
    if (any(type(data.get(k)) is not int or data[k] < 0 for k in counts)
            or any(not isinstance(data.get(k), list) for k in lists)
            or any(not isinstance(data.get(k), bool) for k in ("load_fatal", "reload_fatal"))
            or data["pivots"] != len(data["pivot_checks"])):
        raise ValueError(f"探针报告缺少有效验收结果：{staged.name}")
    for section in ("checkpoints", "reload_checkpoints"):
        cp = data.get(section)
        if (not isinstance(cp, dict) or not isinstance(cp.get("present"), bool)
                or not isinstance(cp.get("failures"), list)
                or not isinstance(cp.get("ids"), list)
                or not all(isinstance(item, str) and item.strip() for item in cp["ids"])
                or any(type(cp.get(k)) is not int or cp[k] < 0 for k in ("total", "passed", "failed"))
                or cp["total"] != len(cp["ids"]) or cp["total"] != cp["passed"] + cp["failed"]
                or cp["failed"] != len(cp["failures"]) or (not cp["present"] and cp["total"] != 0)):
            raise ValueError(f"探针报告缺少有效的 {section} 检查点 {staged.name}")
    check_workbook(saved)
    return data


def write_markdown_report(out_path: Path, results: list[dict[str, Any]], meta: dict[str, Any]) -> None:
    lines = [
        "# CELLAN 端到端工作簿验收报告",
        "",
        f"- **运行时间**：{meta['timestamp']}",
        f"- 候选 {meta['candidate']['commit']}，工作树含改动 {meta['candidate']['dirty']}",
        f"- 探针 {meta['probe']['path']}，SHA-256 {meta['probe']['sha256']}",
        f"- 选择 {meta['selected_count']} 份，归档 {meta['archived_count']} 份，探针失败 {len(meta['probe_failures'])} 份",
        f"- **只读样本源**：`{meta['acceptance_dir']}`",
        f"- **演练输出目录**：`{meta['work_dir']}`",
        f"- **Office COM 模式**：`{meta['host_mode']}`",
        f"- **透视表原地刷新写回**：{'已开启 (--refresh-pivots)' if meta['refresh_pivots'] else '仅内存计算验证（保真原 XML 往返）'}",
        f"- **工作簿检查**：{'PASS' if meta['passed'] else 'FAIL'}",
        "- Office 记录只读重开的观测值，未请求宿主强制重算。数值检查点对原件及副本分别允许 0.02 绝对误差。",
        f"- {meta['admission_rule']}",
        *(f"- **FAIL** {name} 探针退出码 {code}，本轮未发布该工作簿的保存副本和单表报告。"
          for name, code in meta["probe_failures"].items()),
        "",
        "## 汇总总览",
        "",
        "| 工作簿 | 表/公式/透视/图表 | 打开/重算/保存 (ms) | 核心检查点 | 透视日期筛选 | Office 重开 | 结论 |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    for r in results:
        p = r["probe"]
        cp = p["checkpoints"]
        cp_str = (
            f"{cp['passed']}/{cp['total']} PASS"
            if cp["present"] and cp["total"] > 0
            else ("仅说明项" if cp["present"] else "—")
        )
        date_fields = [df for pc in p["pivot_checks"] for df in pc["date_fields"]]
        if date_fields:
            leaks = sum(df["raw_serial_leaks"] for df in date_fields)
            sample = ", ".join(date_fields[0]["sample_labels"][:3])
            dt_str = f"PASS ({sample})" if leaks == 0 else f"FAIL ({leaks} 处序列号)"
        else:
            dt_str = "—"
        if meta["host_mode"] == "none":
            xl_str = "跳过"
        elif not r["office_diffs"]:
            xl_str = f"{r['office_host']} · 0 差异"
        else:
            xl_str = f"{r['office_host']} · {len(r['office_diffs'])} 处差异"
        verdict = "PASS" if r["passed"] else "FAIL"
        lines.append(
            f"| `{r['file']}` | {p['sheets']}/{p['formulas']}/{p['pivots']}/{p['charts']} | "
            f"{p['load_ms']}/{p['recalc_ms']}/{p['save_ms']} | {cp_str} | {dt_str} | {xl_str} | **{verdict}** |"
        )

    lines.append("")
    lines.append("## 逐本明细")
    for r in results:
        p = r["probe"]
        lines.extend([
            "",
            f"### {r['file']}",
            f"- 诊断：打开 fatal={p['load_fatal']}（问题 {p['load_problem_count']}），二次重开 fatal={p['reload_fatal']}（问题 {p['reload_problem_count']}）",
        ])
        if p["load_problems_sample"]:
            for item in p["load_problems_sample"][:5]:
                lines.append(f"  - 诊断项：`{item}`")
        if p["mutations"]:
            for m in p["mutations"]:
                lines.append(f"- 交互改动探针 `{m['name']}`：**{'PASS' if m['passed'] else 'FAIL'}**（{m['detail']}）")
        reopened = p["reload_checkpoints"]
        if reopened["present"]:
            lines.append(f"- 保存重开通过 {reopened['passed']}/{reopened['total']} 项检查点")
        if p["checkpoints"]["failures"]:
            lines.append(f"- 核心检查点未通过项（{len(p['checkpoints']['failures'])}）：")
            for f in p["checkpoints"]["failures"][:10]:
                lines.append(f"  - `{f['id']}` {f['name']}: actual=`{f['actual']}`, expected=`{f['expected']}`, status=`{f['status']}`")
        if p["pivot_checks"]:
            lines.append("- 透视表校验：")
            for pc in p["pivot_checks"]:
                lines.append(
                    f"  - `{pc['name']}` ({pc['source_sheet']} -> {pc['target_sheet']}): "
                    f"compute_ok={pc['compute_ok']}, {pc['rows']}×{pc['cols']}, {pc['compute_ms']}ms"
                )
                for df in pc["date_fields"]:
                    lines.append(
                        f"    - 日期筛选字段 `{df['field_name']}`: {df['item_count']} 项, 序列号泄露={df['raw_serial_leaks']}, 示例={df['sample_labels']}"
                    )
        if p["filter_date_checks"]:
            ok_cnt = sum(1 for x in p["filter_date_checks"] if x["ok"])
            lines.append(f"- 自动筛选日期列格式化：{ok_cnt}/{len(p['filter_date_checks'])} PASS")
            for fc in p["filter_date_checks"][:6]:
                lines.append(
                    f"  - `{fc['sheet']}` 列 `{fc['header']}` (row {fc['sample_row']+1}): raw=`{fc['raw_value']}` -> display=`{fc['formatted_display']}`"
                )
        for run in r.get("office_runs", []):
            if run.get("fallback_note"):
                lines.append(f"- 宿主降级说明：{run['fallback_note']}")
            if not run["diffs"]:
                lines.append(f"- {run['host'].upper()} COM 重开比对：**完全一致（0 差异）**")
            else:
                lines.append(f"- {run['host'].upper()} COM 重开比对（{len(run['diffs'])} 处差异）：")
                for d in run["diffs"][:15]:
                    lines.append(f"  - {d}")
        if r["hard_issues"]:
            lines.append("- 阻断问题：")
            for hi in r["hard_issues"]:
                lines.append(f"  - {hi}")

    out_path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def workbook_inputs(directory: Path) -> list[Path]:
    return sorted(p for p in directory.glob("*.xlsx") if p.is_file() and not p.name.startswith("~$"))


def main() -> int:
    ap = argparse.ArgumentParser(description="CELLAN 真实工作簿端到端验收工具")
    ap.add_argument("--acceptance-dir", default=r"D:\CELLAN-acceptance", help="只读样本目录（严禁入库）")
    ap.add_argument("--work-dir", default=r"D:\CELLAN-build\acceptance-run", help="演练与报告输出目录（默认 D 盘）")
    ap.add_argument(
        "--target-dir",
        default=None,
        help="默认使用当前工作树 target，可指定其子目录，相对路径从工作树根目录起算",
    )
    ap.add_argument("--only", help="只跑指定文件名子串（逗号分隔），未命中时停止")
    ap.add_argument(
        "--host",
        choices=["auto", "excel", "wps", "both", "none"],
        default="auto",
        help="本机 Office COM 复核宿主（默认 auto：优先 Excel，受环境策略拦截时自动降级 WPS）",
    )
    ap.add_argument("--skip-excel", action="store_true", help="等同于 --host none")
    ap.add_argument("--release", action="store_true", help="使用 --release 编译验收探针（适合超大表快速重算）")
    ap.add_argument("--refresh-pivots", action="store_true", help="将透视表刷新结果写回副本（同时测试透视重写链路）")
    args = ap.parse_args()

    acc_dir = Path(args.acceptance_dir).absolute()
    if not acc_dir.is_dir():
        print(f"[error] 样本目录不存在：{acc_dir}", file=sys.stderr)
        return 2

    src_files = workbook_inputs(acc_dir)
    if not src_files:
        print(f"[error] 样本目录中没有 .xlsx 文件：{acc_dir}", file=sys.stderr)
        return 2

    work_dir = Path(args.work_dir).absolute()
    selected = src_files
    if args.only is not None:
        tokens = [t.strip() for t in args.only.split(",") if t.strip()]
        selected = [p for p in src_files if any(tok in p.name for tok in tokens)]
        if not selected or any(not any(tok in p.name for p in selected) for tok in tokens):
            print(f"[error] --only 有条件未匹配任何样本 {args.only!r}", file=sys.stderr)
            return 2

    try:
        # 先确认四个工作子树、编译位置及报告均与样本分离，含目录联接和文件硬链接。
        dirs = [work_dir / name for name in ("stage", "saved", "json", "temp")]
        reports = [work_dir / "report.json", work_dir / "report.md"]
        target_dir = local_target(args.target_dir)
        profile = target_dir / ("release" if args.release else "debug")
        if profile.resolve() != profile or (profile / "examples").resolve() != profile / "examples":
            raise ValueError("验收构建路径含指向其他目录的联接")
        check_paths([acc_dir, *src_files], [*dirs, *reports, profile])
        for directory in dirs:
            if directory.resolve() != work_dir.resolve() / directory.name:
                raise ValueError(f"验收子目录不能指向其他目录：{directory}")
        outputs = FileOutputs(src_files, [
            *(work_dir / "stage" / p.name for p in src_files),
            *(work_dir / "saved" / p.name for p in selected),
            *(work_dir / "json" / f"{p.stem}.json" for p in selected),
            *reports,
        ])
        for directory in dirs:
            directory.mkdir(parents=True, exist_ok=True)
        # 只清理由本次调用独占的临时目录，绝不递归删除调用方已有的目录。
        with tempfile.TemporaryDirectory(dir=work_dir, prefix=".cellan-run-") as session:
            return run_session(args, acc_dir, work_dir, target_dir, Path(session), src_files, selected, outputs)
    except (OSError, ValueError, RuntimeError) as exc:
        print(f"[error] {exc}", file=sys.stderr)
        return 2


def run_session(args: argparse.Namespace, acc_dir: Path, work_dir: Path, target_dir: Path,
                session: Path, src_files: list[Path], selected: list[Path], outputs: FileOutputs) -> int:
    host_mode = "none" if args.skip_excel else args.host
    stage_dir, saved_dir, json_dir, temp_dir = (session / d for d in ("stage", "saved", "json", "temp"))
    for d in (stage_dir, saved_dir, json_dir, temp_dir):
        d.mkdir()

    # 以纯字节整组复制到演练区：不修改原文件、不携带 NTFS Zone.Identifier，且保留三表外链关系
    for p in src_files:
        staged = stage_dir / p.name
        with p.open("rb") as original, staged.open("xb") as copy:
            shutil.copyfileobj(original, copy)
        outputs.record(work_dir / "stage" / p.name, staged, source=p, allow_empty=True)

    source_version = candidate_source()
    probe = build_probe(target_dir, temp_dir, args.release)
    probe.verify()
    outputs.protect_input(probe.path)

    results = []
    probe_failures = {}
    skipped = []
    all_passed = True
    for source in selected:
        staged = stage_dir / source.name
        out_xlsx = saved_dir / staged.name
        out_json = json_dir / f"{staged.stem}.json"
        final_xlsx, final_json = work_dir / "saved" / out_xlsx.name, work_dir / "json" / out_json.name
        if out_xlsx.exists() or out_json.exists():
            raise ValueError(f"本轮探针启动前已有结果：{staged.name}")
        cmd = [str(probe.path), str(staged), str(out_xlsx), "--json", str(out_json)]
        if args.refresh_pivots:
            cmd.append("--refresh-pivots")
        print(f"[probe] {staged.name} ...")
        probe.verify()
        proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
        probe.verify()
        if proc.returncode != 0:
            print(f"[fail] {staged.name} probe 失败：\n{proc.stderr or proc.stdout}", file=sys.stderr)
            probe_failures[staged.name] = proc.returncode
            skipped.extend((final_xlsx, final_json))
            all_passed = False
            continue
        saved_digest = outputs.record(final_xlsx, out_xlsx)
        probe_data = read_probe_result(staged, out_xlsx, out_json, saved_digest)
        # 报告应指向最终归档路径，临时演练区在退出时回收。
        probe_data["input"] = str(work_dir / "stage" / staged.name)
        probe_data["output"] = str(final_xlsx)
        out_json.write_text(json.dumps(probe_data, ensure_ascii=False, indent=2), encoding="utf-8")
        outputs.record(final_json, out_json)

        office_host, office_runs, office_diffs = run_office_verification(host_mode, staged, out_xlsx)
        passed, hard_issues = evaluate_workbook_verdict(probe_data, office_runs)
        all_passed = all_passed and passed
        results.append({
            "file": staged.name,
            "passed": passed,
            "hard_issues": hard_issues,
            "probe": probe_data,
            "office_host": office_host,
            "office_runs": office_runs,
            "office_diffs": office_diffs,
        })
        print(
            f"[done] {staged.name}: verdict={'PASS' if passed else 'FAIL'} "
            f"(load={probe_data['load_ms']}ms, recalc={probe_data['recalc_ms']}ms, save={probe_data['save_ms']}ms, "
            f"office={office_host}, diffs={len(office_diffs)})"
        )

    if candidate_source() != source_version:
        raise ValueError("验收期间候选提交或工作树状态已变化")
    if len(selected) != len(results) + len(probe_failures):
        raise ValueError("验收记录未覆盖全部所选样本")
    meta = {
        "selected_count": len(selected),
        "archived_count": len(results),
        "candidate": source_version,
        "probe": {"target": str(target_dir), "path": str(probe.path),
                  "sha256": probe.digest.hex(), "profile": "release" if args.release else "debug"},
        "timestamp": datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
        "acceptance_dir": str(acc_dir),
        "work_dir": str(work_dir),
        "host_mode": host_mode,
        "refresh_pivots": args.refresh_pivots,
        "passed": all_passed,
        "admission_rule": "仅当本轮整组文件发布核验通过且命令退出码为 0 时，结果才可用于准入。",
        "probe_failures": probe_failures,
    }
    report_json = session / "report.json"
    report_md = session / "report.md"
    report_json.write_text(json.dumps({"meta": meta, "results": results}, ensure_ascii=False, indent=2), encoding="utf-8")
    outputs.record(work_dir / report_json.name, report_json)
    write_markdown_report(report_md, results, meta)
    outputs.record(work_dir / report_md.name, report_md)
    if workbook_inputs(acc_dir) != src_files:
        raise ValueError("验收期间样本清单已改变，请重新运行")
    outputs.publish(skipped=skipped, receipt=work_dir / report_json.name)
    print(f"\n[report] Markdown: {work_dir / report_md.name}")
    print(f"[report] JSON:     {work_dir / report_json.name}")
    return 0 if all_passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
