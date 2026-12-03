"""Fixed CELLAN workloads and the metrics that may enter a comparison."""
from dataclasses import dataclass
import json
import math

# An explicit contract catches renamed, missing and accidentally skipped probe output.
WAVE = {
    "date_format_100k": ("日期格式化 · 10 万次", "ms"),
    "cf_stats_edit_200k": ("条件格式 · 20 万行", "cold_ms fresh_after_edit_ms reused_after_edit_ms"),
    "merge_query_10k_tall": ("合并区域查询", "build_10k_ms query_100k_lookups_ms batch_2k_into_2k_ms"),
    "spilled_set_cow_100k": ("溢出区域写时复制", "cow_20_edits_ms"),
    "undo_paste_500k": ("粘贴撤销 · 50 万格", "dense_delta_ms cow_batch_ms"),
    "sort_200k_x10": ("排序 · 20 万行 × 10 列", "plan_ms apply_gather_ms total_gather_ms apply_ms total_ms"),
    "structural_insert_50k_formulas": ("插行 · 5 万公式", "insert_ms"),
    "cell_memory_1m_num": ("数值存储 · 100 万格", "fill_ms raw_slots_mb payload_mb xfd_100k_payload_mb"),
    "deps_make_mut_200k": ("依赖图 · 20 万公式", "deps_build_ms make_mut_clone_and_update_ms"),
    "recalc_degraded_name_50k": ("名称引用重算", "edit_recalc_ms"),
    "recalc_full_100k_mixed": ("混合公式 · 10 万格", "recalc_ms deps_build_ms"),
    "recalc_narrow_chains_20x2000": ("20 条长依赖链", "recalc_ms"),
    "countif_text_on_nums_200k": ("COUNTIF · 20 万行", "recalc_ms"),
    "cond_index_edit_200k": ("条件索引编辑", "edit_ms"),
    "xlsx_open_save_delta_200k_x10": ("XLSX · 20 万行 × 10 列", "fresh_save_ms load_ms delta_save_ms"),
    "xlsx_styles_3000_open_save": ("XLSX · 3,000 种样式", "fresh_save_ms load_ms style_delta_save_ms"),
    "xlsx_encrypted_50k_x5": ("加密 XLSX", "save1_ms load_ms save2_ms"),
    "xmlss_parse_sparse_100k": ("剪贴板 XML · 10 万行", "parse_sparse_ms"),
    "xls_read_write_30k_x5": ("XLS · 3 万行 × 5 列", "write_ms read_ms"),
}
APP = {
    "app_startup_and_1440_frames": ("界面初始化与帧构建", "cold_init_ms frames_100_ms avg_frame_ms p95_frame_ms"),
    "app_grid_single_edit_30frames": ("单格编辑 · 30 帧", "total_ms avg_frame_ms p95_frame_ms"),
    "app_chart_scroll_50frames": ("图表绘制与选中查询", "chart_shapes_50frames_ms chart_at_sel_200calls_ms"),
    "app_ai_set_cells_footprint_500x1500styles": ("AI 修改范围刷新", "footprint_refresh_ms"),
    "app_collab_watermark_and_broadcast": ("协作状态复制与广播封装", "watermark_clone_ms broadcast_20peers_64kb_ms"),
}
PROBES = {"values": "数值格", "chain": "链式公式", "independent": "独立公式", "sparse": "远端稀疏格",
          "mixed": "跨表混合公式", "spill": "动态数组", "row_heights": "自定义行高"}
PROBE_METRICS = "build_ms save_ms load_ms recalc_ms deps_ms edit_ms save2_ms rss_load_mb peak_save_mb peak_save2_mb"
CHECKS = {
    "merge_query_10k_tall": {"hits": 50000},
    "spilled_set_cow_100k": {"spilled_len": 100000},
    "xmlss_parse_sparse_100k": {"rows": 100000, "cells": 200000},
    "finance_expenses": {"rows": 10000, "total_cents": 402088125},
    "operations_100000": {"rows": 100000, "visible_data_rows": 50000},
}


@dataclass
class Job:
    binary: str
    args: list[str]
    cases: dict[str, tuple[str, str]]


def jobs(mode, pattern=""):
    if mode == "Desktop":
        fields = "first_swap_ms grid_ready_ms editable_ms " + " ".join(
            f"{action}_{stat}_ms" for action in ("text", "commit", "wheel")
            for stat in ("p50", "p95", "p99", "max"))
        selected = [Job("desktop", [str(rows)], {name: (f"桌面窗口 · {rows // 500} 万格", fields)})
                    for name, rows in (("desktop_100k", 5000), ("desktop_1m", 50000))]
    else:
        selected = headless_jobs(mode)
    if pattern:
        # The app suite shares a single test fixture. Always validate all five results.
        selected = [job for job in selected if any(pattern.lower() in k for k in job.cases)]
    if not selected:
        raise ValueError(f"No scenarios matched {pattern!r} in {mode}")
    return selected


def headless_jobs(mode):
    selected = [Job("finance_bench", ["--rows", "10000"], {
        "finance_expenses": ("报销汇总 · 12 部门 / 1 万行", "full_recalc_ms edit_recalc_ms save_ms open_ms")
    })]
    for key, spec in WAVE.items():
        if mode != "Quick" or key in {"date_format_100k", "recalc_full_100k_mixed", "cell_memory_1m_num"}:
            selected.append(Job("perf_wave_bench", ["--filter", key], {key: spec}))
    for kind, label in PROBES.items():
        sizes = {"Quick": [10000], "Standard": [10000, 100000], "Full": [10000, 100000, 1000000]}[mode]
        if mode == "Quick" and kind not in ("chain", "independent"):
            continue
        for size in sizes:
            selected.append(Job("perf_probe", ["--one", str(size), kind], {
                f"{kind}_{size}": (f"{label} · {size // 10000} 万", PROBE_METRICS)
            }))
    if mode != "Quick":
        selected.append(Job("perf_probe", ["--operations", "100000"], {
            "operations_100000": ("排序、插行与筛选 · 10 万行",
                                  "first_save_ms open_ms sort_ms sort_peak_mb insert_with_undo_ms filter_ms")
        }))
        selected.append(Job("app", ["--exact", "perf_wave_bench::perf_wave_app_suite", "--ignored",
                                    "--nocapture", "--test-threads=1"], APP))
    return selected


def valid_number(value):
    return type(value) in (float, int) and math.isfinite(value) and value >= 0


def parse(job, output):
    records = {}
    for line in output.splitlines():
        if job.binary == "perf_probe":
            if not line.lstrip().startswith("{"):
                continue
            data = json.loads(line)
            if "error" in data:
                raise ValueError(f"probe failed: {data['error']}")
            key = f"{data['kind']}_{data['rows'] if data['kind'] == 'operations' else data['cells']}"
        else:
            marker = "PERF_WAVE_APP_JSON:" if job.binary == "app" else "PERF_WAVE_JSON:"
            if marker not in line:
                continue
            row = json.loads(line.partition(marker)[2])
            key, data = row["bench"], row["metrics"]
        if key not in job.cases or key in records:
            raise ValueError(f"unexpected or duplicate scenario: {key}")
        if not isinstance(data, dict) or "error" in data:
            raise ValueError(f"{key}: invalid probe result {data!r}")
        for metric in job.cases[key][1].split():
            if not valid_number(data.get(metric)) or (metric.endswith("_mb") and data[metric] == 0):
                raise ValueError(f"{key}: invalid or missing metric {metric}")
        for field, expected in CHECKS.get(key, {}).items():
            if data.get(field) != expected:
                raise ValueError(f"{key}: expected {field}={expected}, got {data.get(field)}")
        data.pop("file", None)  # Temporary absolute path from --operations.
        records[key] = data
    if records.keys() != job.cases.keys():
        raise ValueError(f"missing scenarios: {sorted(job.cases.keys() - records.keys())}")
    return records
