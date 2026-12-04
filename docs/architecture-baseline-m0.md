# CELLAN M0 架构与性能实测基线报告

> **采集基线提交**：`5ab1f87859c8b8e87fdabf5b9480fdbeb571feab`（`origin/main`，结构指标与 Gate 门禁均在此提交实测通过；Release 性能基准采集于紧邻前序提交 `0ff7ad5e`）  
> **采集时间（UTC）**：`2026-12-04T08:21:14Z`  
> **采集环境**：`rustc 1.99.1 (58cf8f9c3 2026-10-13)` · `Microsoft Windows NT 10.0.26200.0` · `24 logical CPUs`  
> **机器可读快照**：[architecture-baseline-m0.json](./architecture-baseline-m0.json)  
> **复现命令**：
> ```powershell
> powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode All -OutJson .\docs\architecture-baseline-m0.json
> ```

---

## 一、结构健康度基线（`-Mode Metrics`）

后续每个里程碑（M1 / M2 / M3 / M4）均可零编译运行 `-Mode Metrics -CompareJson .\docs\architecture-baseline-m0.json` 校验以下指标是否只降不升：

| 指标 | M0 基线值 | 归属治理阶段 | 说明 |
|---|---:|---|---|
| `main.rs` 总行数 | **46,383** | M2 | 其中生产代码 **44,668 行（96.3%）**，内联测试 1,715 行 |
| `struct SheetApp` 顶层字段数 | **528** | M2 | 定义区间 `L1454–L2289`（836 行） |
| `struct ParkedDoc` 顶层字段数 | **42** | M2-1 | M2 首刀直接升级为 `DocSession` |
| 近 30 次非合并提交 `main.rs` 触碰率 | **73.3%**（22/30） | M2（滚动观测） | 剔除 `chore/docs/style/ci` 后为 **80.0%**（24/30） |
| 近 50 次非合并提交 `main.rs` 触碰率 | **68.0%**（34/50） | M2（滚动观测） | 剔除 `chore/docs/style/ci` 后为 **68.0%**（34/50） |
| 生产代码 `Sheet::get_mut(r, c)` 调用数 | **3** | M1（目标清零） | 见下方清单，全部位于文件装载路径 |
| `app` 生产代码 `wb.sheet_mut(` 调用数 | **422** | M1 锁基线 / M3 收口 | 其中 `main.rs` 占 **143** 处 |
| `tx_exec.rs` 外裸 `.undo.push*(` 调用数 | **30** | M1 锁基线 / M3 收口 | 其中 `main.rs` 占 **12** 处 |
| `tx_exec.rs` 外裸 `wb.dirty = true` 调用数 | **144** | M1 锁基线 / M3 收口 | 其中 `main.rs` 占 **69** 处 |
| `app` 事务执行调用（`execute_*_tx*`） | **21** | M3b（目标上升） | 完整 `WorkbookTx::preflight + execute` 路径 |
| `app` 事后补录壳调用（`commit_*_tx`） | **104** | M3b（逐步收敛） | 先改数据再补录 Undo/副作用的过渡封装 |
| `sync.rs` `Msg::Hello` 布尔能力开关数 | **14** | M3c（代际清理） | 见下方清单 |
| `sync.rs` `SheetMetaKind` 变体数 | **14** | M3b / M3c | 独立元信息同步通道 |

### 生产代码 `Sheet::get_mut(r, c)` 清单（共 3 处，M1 目标清零）
1. `crates/core/src/xls_read.rs:1710`
2. `crates/core/src/xlsx_load.rs:2536`
3. `crates/core/src/xlsx_load.rs:2556`

### `sync.rs` `Msg::Hello` 布尔能力开关清单（共 14 项，M3c 分代治理）
`cell_shifts`（`cell_shifts_v2`）、`sort_permutation`、`palette_styles`、`binary_v3`、`compact_v3`、`room_tx`、`full_tx_overlay`、`conditional_paste`、`reorder_tx`、`table_image_sync`、`overlay_unicode_labels`、`pivot_sync`、`validation_sync`、`table_filter_sync`。

---

## 二、快速不变量与架构门禁基线（`-Mode Gate`）

热缓存下全套门禁总耗时 **60.61s**，**244 项通过、0 项失败、4 项预期忽略**（均为需要桌面 Excel COM 或显式隔离进程的重型用例）：

| 套件 | 通过 | 失败 | 忽略 | 热运行耗时 (s) | 状态 |
|---|---:|---:|---:|---:|---|
| `sheetcore::tx_invariants` | 12 | 0 | 0 | 0.85 | PASS |
| `sheetcore::formula_state_machine` | 7 | 0 | 0 | 0.99 | PASS |
| `sheetcore::room_transaction_state_machine` | 1 | 0 | 0 | 0.41 | PASS |
| `sheetcore::peer_delivery_state_machine` | 3 | 0 | 0 | 0.33 | PASS |
| `sheetcore::layout_state_machine` | 4 | 0 | 0 | 0.45 | PASS |
| `sheetcore::multi_table_filters` | 9 | 0 | 0 | 2.92 | PASS |
| `sheetcore::biff8_rich_source` | 17 | 0 | 1 | 3.65 | PASS |
| `sheetcore::biff8_validation` | 10 | 0 | 1 | 1.25 | PASS |
| `sheetcore::biff8_semantic_roundtrip` | 4 | 0 | 0 | 1.04 | PASS |
| `sheetcore::biff_formula_state_machine` | 3 | 0 | 0 | 0.35 | PASS |
| `app::arch_guard_tests` | 4 | 0 | 0 | 1.47 | PASS |
| `app::tx_exec::tests` | 2 | 0 | 0 | 1.02 | PASS |
| `app::perf_typing_input_tests` | 7 | 0 | 0 | 0.93 | PASS |
| `app::multi_table_filter_tests` | 4 | 0 | 0 | 0.70 | PASS |
| `app::find_navigation` | 22 | 0 | 1 | 0.97 | PASS |
| `app::clipboard::regression_tests` | 39 | 0 | 0 | 3.06 | PASS |
| `app::pivot_collab_sync_tests` | 16 | 0 | 0 | 9.95 | PASS |
| `app::ai_sandbox::tests` | 14 | 0 | 1 | 11.78 | PASS |
| `app::ai_agent::workflow_tests` | 22 | 0 | 0 | 3.30 | PASS |
| `scripts/test-data-integrity.ps1` | 44 | 0 | 0 | 13.83 | PASS |
| **合计** | **244** | **0** | **4** | **60.61** | **PASS** |

---

## 三、Release 性能基线（`-Mode Perf`）

热缓存下 `--release --locked --offline` 全量执行耗时 **5.72s**。后续比对参考预警线：**关键耗时项退化 > 10%（基线 ≥ 1.0ms）或内存指标增长 > 15%**。

### 3.1 核心引擎 19 项基准（`sheetcore --example perf_wave_bench`）

| 基准项 | 关键指标实测值 |
|---|---|
| `cell_memory_1m_num` | 1,000,000 格：`fill_ms=24.04`、`payload_mb=8.2`、`raw_slots_mb=38.18`、`rss_delta_mb=8.8`、`size_of_cell=40B` |
| `date_format_100k` | 100,000 次日期格式化：`ms=4.67` |
| `cf_stats_edit_200k` | 200,000 行条件格式统计：`cold_ms=0.41`、`fresh_after_edit_ms=0.37`、`reused_after_edit_ms=0.10` |
| `merge_query_10k_tall` | 10,000 纵向合并查询：`build_10k_ms=0.16`、`query_100k_lookups_ms=0.73` |
| `spilled_set_cow_100k` | 100,000 溢出格 CoW 20 次编辑：`cow_20_edits_ms=0.04`、`cow_broken_count=0` |
| `undo_paste_500k` | 500,000 格粘贴撤销：`cow_batch_ms=11.88`、`dense_delta_ms=63.31` |
| `sort_200k_x10` | 200,000 × 10 排序：`plan_ms=6.43`、`apply_gather_ms=5.41`、`total_gather_ms=11.84`、`total_ms=105.53` |
| `structural_insert_50k_formulas` | 50,000 公式结构插行：`insert_ms=2.60` |
| `deps_make_mut_200k` | 200,000 依赖图构建与 CoW 更新：`deps_build_ms=19.18`、`make_mut_clone_and_update_ms=0.03` |
| `recalc_degraded_name_50k` | 50,001 公式局部编辑重算：`edit_recalc_ms=0.05`（仅重算 2 格，`requires_full_recalc=false`） |
| `recalc_full_100k_mixed` | 100,000 混合公式全量重算：`deps_build_ms=8.64`、`recalc_ms=28.51` |
| `recalc_narrow_chains_20x2000` | 39,980 深度依赖链重算：`recalc_ms=9.87` |
| `countif_text_on_nums_200k` | 200,000 行 `COUNTIF`：`recalc_ms=1.15` |
| `cond_index_edit_200k` | 200,000 行条件索引编辑：`edit_ms=1.45`（重算 500 格） |
| `xlsx_open_save_delta_200k_x10` | 200 万格 XLSX（8.38 MB）：`load_ms=78.04`、`fresh_save_ms=155.29`、`delta_save_ms=206.34`（`edit_used_delta=true`） |
| `xlsx_styles_3000_open_save` | 3,002 样式 XLSX：`load_ms=24.03`、`fresh_save_ms=61.67`、`style_delta_save_ms=83.44`（`used_delta=true`） |
| `xlsx_encrypted_50k_x5` | 加密 XLSX（1.05 MB）：`load_ms=154.08`、`save1_ms=234.07`、`save2_ms=744.82` |
| `xmlss_parse_sparse_100k` | 200,000 格 XMLSS 稀疏剪贴板解析（10.1 MB）：`parse_sparse_ms=5.69` |
| `xls_read_write_30k_x5` | 150,000 格 BIFF8 `.xls`（1.39 MB）：`write_ms=91.08`、`read_ms=10.35` |

### 3.2 核心 Release 性能回归断言（5 套件，30 通过 / 1 忽略）

| 套件 | 通过 | 失败 | 忽略 | 热运行耗时 (s) | 状态 |
|---|---:|---:|---:|---:|---|
| `sheetcore::release::perf_calc_regressions` | 6 | 0 | 0 | 0.33 | PASS |
| `sheetcore::release::perf_formula_regressions` | 6 | 0 | 0 | 0.31 | PASS |
| `sheetcore::release::perf_io_regressions` | 6 | 0 | 0 | 0.68 | PASS |
| `sheetcore::release::perf_storage_regressions` | 6 | 0 | 0 | 0.46 | PASS |
| `sheetcore::release::perf_data_ops_regressions` | 6 | 0 | 1 | 0.31 | PASS |

### 3.3 App 端 5 项基准（`app::perf_wave_app_suite`）

| 基准项 | 关键指标实测值 |
|---|---|
| `app_startup_and_1440_frames` | `cold_init_ms=3.08`、`frames_100_ms=13.30`、`avg_frame_ms=0.133`（空闲重绘延迟为 `Duration::MAX`，零空转） |
| `app_grid_single_edit_30frames` | 连续 30 次单格编辑与重绘：`total_ms=6.45`、`avg_frame_ms=0.215` |
| `app_chart_scroll_50frames` | 5 图表 × 50,000 点滚动 50 帧：`chart_shapes_50frames_ms=2.96`、`chart_at_sel_200calls_ms=0.00` |
| `app_ai_set_cells_footprint_500x1500styles` | 1,501 样式表 500 格 AI 写入足迹刷新：`footprint_refresh_ms=0.06` |
| `app_collab_watermark_and_broadcast` | 100,000 水印克隆 `0.00ms`、20 节点 64KB 广播封包 `0.25ms`（`180.6 KB`） |

---

## 四、后续比对用法

- **日常提交前（结构 + 快速门禁，约 1 分钟）**：
  ```powershell
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Metrics -CompareJson .\docs\architecture-baseline-m0.json -FailOnRegression
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Gate
  ```
- **里程碑验收 / 发版前（性能回归比对）**：
  ```powershell
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Perf -CompareJson .\docs\architecture-baseline-m0.json
  ```
  *(注：Windows 下涉及临时文件落盘的 `xlsx_*` / `xls_*` 单次运行存在一定磁盘/杀软抖动，出现 `>10%` 预警时建议连续复测 2～3 次确认后再排查。)*
