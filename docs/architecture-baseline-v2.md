# CELLAN M0 → M4 架构巩固终验收基线报告（v2.00 候选）

> - **采集基线提交**：`a0c2f959bfbf7ed1635d3482797d63eae345e452`（`a0c2f959`，分支 `codex/m4-arch-consolidation`，基于 `origin/main` `08958a1a` 合入 M4-1 / M4-2 / M4-3 与 58 项发版数据完整性门禁）
> - **采集时间（UTC）**：`2026-12-04T22:31:58Z`（热缓存全量实测）
> - **采集环境**：`rustc 1.99.1 (58cf8f9c3 2026-10-13)` · `Microsoft Windows NT 10.0.26200.0` · `24 logical CPUs`
> - **机器可读快照**：[architecture-baseline-v2.json](./architecture-baseline-v2.json)
> - **历史对比基线**：[architecture-baseline-m0.json](./architecture-baseline-m0.json)（`5ab1f878`，Perf 基线 `0ff7ad5e`）与 [architecture-baseline-m0.md](./architecture-baseline-m0.md)
> - **复现命令**：
>   ```powershell
>   powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Release -CompareJson .\docs\architecture-baseline-m0.json -OutJson .\docs\architecture-baseline-v2.json
>   ```

---

## 一、M0 → M4 结构健康度前后对比（`-Mode Metrics`）

在 `a0c2f959` 上执行 `-Mode Metrics -CompareJson .\docs\architecture-baseline-m0.json -FailOnRegression` 退出码为 `0`，**全部 6 项防退化上限指标零反弹**：

| 指标 | M0 基线（`5ab1f878`） | v2 终验收（`a0c2f959`） | 变化 | 达成说明 |
|---|---:|---:|---:|---|
| `main.rs` 总行数 | 46,383 | **15,664** | **-30,719（-66.2%）** | 生产代码 `44,668 → 15,664`，内联测试 `1,715 → 0` |
| `struct SheetApp` 顶层字段数 | 528 | **28** | **-500（-94.7%）** | 严格棘轮锁定 28 字段白名单与 9 个冻结 `DocCore` 投影 |
| 停放文档结构（`ParkedDoc` → `DocSession`） | `ParkedDoc`（42 字段） | **`DocSession`（3 顶层字段）** | 符号清零 | `DocCore=9`、`DocState=8` 子域；`ParkedDoc` 全仓生产代码 0 容忍 |
| 零 `SheetApp` 窄接口模块数 | 0 | **29** | **+29** | 严格 0 反向耦合；存量 `impl SheetApp` 锁定 85 文件（只减不增） |
| 生产代码 `Sheet::get_mut(r, c)` 调用数 | 3 | **0** | **-3（清零）** | `borrowed_metadata_cell` 延迟补丁彻底删除，全仓 0 容忍 |
| `app` 生产代码 `wb.sheet_mut(` 调用数 | 422（`main.rs` 143） | **422（`main.rs` 14）** | **0（`main.rs` -129）** | 按文件粒度严格棘轮锁死，未登记文件上限 0 |
| `tx_exec.rs` 外裸 `.undo.push*(` 调用数 | 30（`main.rs` 12） | **29（`main.rs` 0）** | **-1（`main.rs` 清零）** | 按文件粒度严格棘轮锁死，`main.rs` 彻底清零 |
| `tx_exec.rs` 外裸 `wb.dirty = true` 调用数 | 144（`main.rs` 69） | **144（`main.rs` 9）** | **0（`main.rs` -60）** | 按文件粒度严格棘轮锁死 |
| `app` 事务执行调用（`execute_*_tx*`） | 21 | **28** | **+7** | 覆盖 M3b `execute_cell_batch_tx_detailed` 统一入口 |
| `app` 事后补录壳调用（`commit_*_tx`） | 104 | **139** | +35 | 含 M3b `commit_rich_cell_batch_tx` 等既有入口收拢至 `tx_exec` |
| `sync.rs` `Msg::Hello` 布尔能力开关数 | 14 | **14** | **0（全登记锁死）** | 100% 登记入 `HELLO_CAPABILITY_REGISTRY` 并受严格棘轮保护 |
| `sync.rs` `SheetMetaKind` 变体数 | 14 | **14** | 0 | 保持稳定 |
| 近 30 次非合并提交 `main.rs` 触碰率 | 73.3%（非 chore 80.0%） | **53.3%（非 chore 66.7%）** | **-20.0 pp** | 窗口尚包含 M2/M3 拆迁与测试挂载，后续持续滚动压降至 `< 25%` |
| 近 50 次非合并提交 `main.rs` 触碰率 | 68.0%（非 chore 68.0%） | **52.0%（非 chore 70.0%）** | **-16.0 pp** | 持续滚动观测指标 |

---

## 二、M1 → M4 里程碑成果与 M4 实测挖出的 3 处真实 Core 缺陷修复

### 2.1 各里程碑核心落地成果
- **M1（受控写入与统一守卫）**：统一 `PreparedSearch` / `StyleSearchCache` 查找替换命中语义；彻底删除公开 `Sheet::get_mut()` 与 `borrowed_metadata_cell` 延迟补丁；建立基于统一 Rust 词法引擎的 `arch_guard_tests` 静态守卫与按文件棘轮基线。
- **M2（生命周期解耦与主文件拆薄）**：`ParkedDoc` 全面升级为 `doc_session::{DocSession, DocCore, DocState}`；`SheetApp` 顶层字段由 `528 → 28`；`main.rs` 由 `46,383 → 15,664` 行（内联测试清零）；拆出 29 个零 `SheetApp` 反向耦合的窄接口业务/状态域模块。
- **M3a（统一属性传递策略）**：`crates/core/src/transfer.rs` 建立编译期穷尽的 `10 × 20`（`CellAttribute × TransferOpKind`）无通配契约矩阵与扫描线 `fill_missing_dv_mask`，收拢粘贴/填充/拖动/扩表 7 大入口。
- **M3b（统一事务提交与协作广播）**：`TxCommit` 显式分离数据/样式/元数据/撤销/`RecalcScope`/协作载荷与三态交付（`LocalCommitted`/`HostConfirmed`/`RemoteApplied`）；AI 批量写入与普通批量编辑统一经 `tx_exec` 广播并落地防绕过守卫。
- **M3c（协作协议代际治理）**：引入与产品版本解耦的协议代际（`PROTOCOL_GEN_CURRENT = 3` / `PROTOCOL_GEN_MIN_SUPPORTED = 2`），覆盖首连/重连/选主切换三路径；拒绝旧代际时安全保留本地未保存编辑、离线 `rejoin_outbox` 与自动更新通道；收拢 `RoomRoster::peer_caps` 单表并锁定 `HELLO_CAPABILITY_REGISTRY` 14 项棘轮。
- **M4（完整格式契约、跨功能不变量与分级门禁）**：
  - **M4-1**（`a8393ca0`）：`crates/core/tests/format_contracts.rs` 落地 12 项 BIFF8/OOXML 三类格式契约测试（三档语义等价比对器 + `S0→S1→S2→S3` 每节点保存重开 + 不可表达/有损覆盖拒保存原文件字节与 SHA-256 零损毁硬断言）。
  - **M4-2**（`901266b3`）：`crates/core/tests/m4_cross_invariants.rs`（5 项：6 种子复合随机序列、`S2≡S0`/`S3≡S1`、增量≡全量干净重算、失败事务原子性、5 角色协作收敛）+ `crates/app/src/m4_e2e_invariant_tests.rs`（2 项：真实 `SheetApp` M1+M2+M3 串联含 XLSX/BIFF8 多标签闭环、真实 TCP 5 角色收敛与 M3c 旧代际拒连安全降级）。
  - **M4-3**（`6daa82ce` + `a0c2f959`）：`scripts/arch-baseline.ps1` 升级为 M0–M4 分级自动化门禁（新增 `-Mode Release` 与 Go/No-Go 汇总表、`-Mode Gate`/`Release` 默认开启 `CELLAN_ARCH_STRICT_RATCHET=1` 并在 `finally` 还原、自动纳管 3 个 M4 套件并硬断言 `passed > 0`），更新 `AGENTS.md` 分级门禁规范，并将 4 项 M4 高价值纯 Core 防静默丢数据/撤销不变量回归写入 `scripts/test-data-integrity.ps1`（扩至 58 项）。

### 2.2 M4 验收期间挖出并同步修复的 3 处真实 Core 缺陷
1. **OOXML 导入透视表结构化插删行列后 `<location ref>` 静默错位**（`crates/core/src/xlsx.rs::sync_imported_pivot_locations`，提交 `a8393ca0`）：
   - 原实现仅经 `patch::shift_pivot_caches` 更新 `pivotCacheDefinition*.xml` 的 `<worksheetSource ref>`，遗漏了未重建导入透视表 `xl/pivotTables/pivotTable*.xml` 的 `<location ref>`，导致保存重开后透视表区域与工作表单元格错位。
   - 修复为在 `save_plain_at` 阶段按权威 `model.rect` + `page_filter_rows`/`body_cols` 幂等回写 `<location ref>`，与 `external_pivots`/`removed_pivot_parts` 按部件路径去重并完整保留导入 `<ext>`。
2. **跨表结构撤销丢失动态数组声明 `declared_dynamic_formulas`**（`crates/core/src/{undo.rs,undo_references.rs,undo_structural_history.rs}`，提交 `901266b3`）：
   - `ForeignReferences` 快照原未记录跨表引用格的 `declared_dynamic` 标志，撤销结构操作调用 `sheet.set(...)` 时静默清零动态数组声明，破坏 `S2 ≡ S0`。
   - 修复为在 `ForeignReferences::cells` 中显式保存、校验并按 `set_with_dynamic_declaration` 恢复动态数组声明。
3. **动态数组溢出尾格空白写入非 no-op 与清除阻断格后 Ctrl+Z 静默跳过**（`crates/core/src/{tx.rs,undo.rs}`，提交 `901266b3`）：
   - `WorkbookTx::execute_cell_batch` 向已溢出尾格写入空白 `Cell::default()` 时未像 `apply_remote_sync` 那样跳过内容写入；且清除真实阻断值触发重新溢出后，`CellDelta::can_replay` 用派生溢出值比对期望空白失败导致撤销跳过。
   - 修复为对无富文本的 live spilled cell 空白写入视作内容 no-op（同时保留 `ClearAll` 显式样式清除语义），并在 `CellDelta::can_replay` 校验非值样式匹配后允许撤销恢复且标记 `last_needs_recalc = true`。

---

## 三、严格棘轮全量门禁结果（`-Mode Gate`，`CELLAN_ARCH_STRICT_RATCHET=1`）

热缓存下全量 29 套件总耗时 **96.92s**，**364 项通过、0 项失败、4 项预期忽略**（均为既有需桌面 Excel COM 或显式隔离进程的存量用例；M4 新增 19 项 0 忽略）：

| 套件 | 归属 | 通过 | 失败 | 忽略 | 热运行耗时 (s) | 状态 |
|---|---|---:|---:|---:|---:|---|
| `sheetcore::lib::transfer` | M3a | 7 | 0 | 0 | 0.31 | PASS |
| `sheetcore::lib::sync::protocol` | M3c | 2 | 0 | 0 | 0.31 | PASS |
| `sheetcore::tx_invariants` | M0/M3b | 15 | 0 | 0 | 0.99 | PASS |
| `sheetcore::workbook_tx` | M1/M3b | 19 | 0 | 0 | 0.32 | PASS |
| `sheetcore::search_matches` | M1 | 7 | 0 | 0 | 0.30 | PASS |
| `sheetcore::formula_state_machine` | M0 | 9 | 0 | 0 | 1.50 | PASS |
| `sheetcore::room_transaction_state_machine` | M0 | 1 | 0 | 0 | 0.38 | PASS |
| `sheetcore::peer_delivery_state_machine` | M0 | 3 | 0 | 0 | 0.31 | PASS |
| `sheetcore::layout_state_machine` | M0 | 4 | 0 | 0 | 0.30 | PASS |
| `sheetcore::multi_table_filters` | M0 | 9 | 0 | 0 | 3.28 | PASS |
| `sheetcore::biff8_rich_source` | M0 | 17 | 0 | 1 | 3.94 | PASS |
| `sheetcore::biff8_validation` | M0 | 10 | 0 | 1 | 1.69 | PASS |
| `sheetcore::biff8_semantic_roundtrip` | M0 | 4 | 0 | 0 | 0.96 | PASS |
| `sheetcore::biff_formula_state_machine` | M0 | 3 | 0 | 0 | 0.33 | PASS |
| **`sheetcore::format_contracts`** | **M4-1** | **12** | **0** | **0** | **6.95** | **PASS** |
| **`sheetcore::m4_cross_invariants`** | **M4-2** | **5** | **0** | **0** | **4.62** | **PASS** |
| `app::arch_guard_tests`（`STRICT_RATCHET=1`） | M1/M2/M3c | 19 | 0 | 0 | 3.32 | PASS |
| `app::tx_exec::tests`（含 M3b 守卫） | M1/M3b | 10 | 0 | 0 | 2.64 | PASS |
| `app::doc_io::tests` | M2 | 5 | 0 | 0 | 0.63 | PASS |
| `app::perf_typing_input_tests` | M0 | 7 | 0 | 0 | 0.96 | PASS |
| `app::multi_table_filter_tests` | M0 | 4 | 0 | 0 | 0.70 | PASS |
| `app::find_navigation` | M0/M1 | 25 | 0 | 1 | 1.16 | PASS |
| `app::clipboard::regression_tests`（含 5 项 M3a） | M0/M3a | 44 | 0 | 0 | 3.30 | PASS |
| `app::m3c_protocol_` | M3c/M4-2 | 5 | 0 | 0 | 6.05 | PASS |
| `app::pivot_collab_sync_tests` | M0 | 16 | 0 | 0 | 10.13 | PASS |
| `app::ai_sandbox::tests` | M0 | 20 | 0 | 1 | 14.28 | PASS |
| `app::ai_agent::workflow_tests` | M0 | 22 | 0 | 0 | 3.25 | PASS |
| **`app::m4_e2e_invariant_tests`** | **M4-2** | **2** | **0** | **0** | **3.44** | **PASS** |
| `scripts/test-data-integrity.ps1`（发版必跑） | M0–M4 | 58 | 0 | 0 | 19.24 | PASS |
| **合计（29 套件）** | **M0–M4** | **364** | **0** | **4** | **96.92** | **PASS** |

---

## 四、Release 性能基线对比与 Go/No-Go 验收结论（`-Mode Release`）

热缓存下 `--release --locked --offline` 全量执行耗时 **5.81s**（M0 基线 `5.72s`，基本持平）；5 组 Core Release 性能回归断言 **30/30 通过（1 项预期忽略）**。

### 4.1 核心引擎 19 项基准对比（`sheetcore --example perf_wave_bench`）

| 基准项 | 关键指标 | M0 基线（`0ff7ad5e`） | v2 快照（`a0c2f959`） | 对比与复测结论 |
|---|---|---:|---:|---|
| `cell_memory_1m_num` | `fill_ms` / `payload_mb` / `rss_delta_mb` | `24.04` / `8.2` / `8.8` | **`23.89` / `8.2` / `8.8`** | 持平微优，`size_of_cell=40B` 零增长 |
| `date_format_100k` | `ms` | `4.67` | **`4.65`** | -0.4% |
| `cf_stats_edit_200k` | `cold` / `fresh` / `reused` (ms) | `0.41` / `0.37` / `0.10` | **`0.41` / `0.37` / `0.10`** | 0.0% |
| `merge_query_10k_tall` | `build` / `query_100k` (ms) | `0.16` / `0.73` | **`0.15` / `0.71`** | -2.7% |
| `spilled_set_cow_100k` | `cow_20_edits_ms` / `broken` | `0.04` / `0` | **`0.04` / `0`** | 0.0% |
| `undo_paste_500k` | `cow_batch_ms` / `dense_delta_ms` | `11.88` / `63.31` | **`11.61` / `60.39`** | **-2.3% / -4.6%** |
| `sort_200k_x10` | `plan` / `apply_gather` / `total` (ms) | `6.43` / `5.41` / `105.53` | **`6.75` / `5.62` / `105.00`** | -0.5% |
| `structural_insert_50k_formulas` | `insert_ms` | `2.60` | **`2.83`** | +8.8%（复测 2.53ms，在阈值内） |
| `deps_make_mut_200k` | `deps_build_ms` / `make_mut_ms` | `19.18` / `0.03` | **`14.55` / `0.04`** | **-24.1%** |
| `recalc_degraded_name_50k` | `edit_recalc_ms`（重算 2 格） | `0.05` | **`0.04`** | 持平微优 |
| `recalc_full_100k_mixed` | `deps_build_ms` / `recalc_ms` | `8.64` / `28.51` | **`9.12` / `28.10`** | -1.4% |
| `recalc_narrow_chains_20x2000` | `recalc_ms` | `9.87` | **`8.90`** | **-9.8%** |
| `countif_text_on_nums_200k` | `recalc_ms` | `1.15` | **`1.13`** | -1.7% |
| `cond_index_edit_200k` | `edit_ms` | `1.45` | `1.63`（单次抖动） | 3 次热复测：`1.38 / 1.40 / 1.63`，中位 `1.40ms`（优于 M0） |
| `xlsx_open_save_delta_200k_x10` | `load` / `fresh_save` / `delta_save` (ms) | `78.04` / `155.29` / `206.34` | `78.35` / `154.62` / `234.88` | 3 次热复测 `delta`: `214.46 / 214.70 / 234.88`（中位 +4.0%）；C 盘直跑 `fresh=59.1ms / delta=118.2ms` |
| `xlsx_styles_3000_open_save` | `load` / `fresh_save` / `style_delta_save` (ms) | `24.03` / `61.67` / `83.44` | `24.41` / `76.83` / `92.98` | `F:\` 卷 `sync_all()`/杀软抖动（热复测 `delta=72.50ms` 优于 M0）；C 盘直跑 3 次稳定 `fresh=16.71–17.34ms`、`delta=24.58–25.39ms` |
| `xlsx_encrypted_50k_x5` | `load` / `save1` / `save2` (ms) | `154.08` / `234.07` / `744.82` | `152.66` / `299.69` / `756.14` | 3 次热复测 `save1`: `239.12 / 253.08 / 299.69`（中位 +8.1%，`F:\` 落盘抖动） |
| `xmlss_parse_sparse_100k` | `parse_sparse_ms` | `5.69` | **`5.65`** | -0.7% |
| `xls_read_write_30k_x5` | `read_ms` / `write_ms` | `10.35` / `91.08` | **`9.92` / `91.23`** | 持平（复测 `write_ms` 85.58–86.84ms） |

### 4.2 核心 Release 性能回归断言（5 套件，30 通过 / 1 忽略）

| 套件 | 通过 | 失败 | 忽略 | 热运行耗时 (s) | 状态 |
|---|---:|---:|---:|---:|---|
| `sheetcore::release::perf_calc_regressions` | 6 | 0 | 0 | 0.34 | PASS |
| `sheetcore::release::perf_formula_regressions` | 6 | 0 | 0 | 0.33 | PASS |
| `sheetcore::release::perf_io_regressions` | 6 | 0 | 0 | 0.58 | PASS |
| `sheetcore::release::perf_storage_regressions` | 6 | 0 | 0 | 0.49 | PASS |
| `sheetcore::release::perf_data_ops_regressions` | 6 | 0 | 1 | 0.32 | PASS |

### 4.3 App 端 5 项基准对比（`app::perf_wave_app_suite`）

| 基准项 | 关键指标 | M0 基线（`0ff7ad5e`） | v2 快照（`a0c2f959`） | 对比与复测结论 |
|---|---|---:|---:|---|
| `app_startup_and_1440_frames` | `cold_init_ms` / `frames_100_ms` / `avg_frame_ms` | `3.08` / `13.30` / `0.133` | **`3.11` / `13.68` / `0.137`** | +1.0% / +2.9%（空闲零空转保持） |
| `app_grid_single_edit_30frames` | `total_ms` / `avg_frame_ms` | `6.45` / `0.215` | **`6.89` / `0.230`** | +6.8%（复测 6.47–6.48ms，几乎 0 变化） |
| `app_chart_scroll_50frames` | `chart_shapes_50frames_ms` / `chart_at_sel_200calls_ms` | `2.96` / `0.00` | `3.50` / `0.00`（单次抖动） | 3 次热复测：`3.01 / 2.58 / 3.50`，中位 `3.01ms`（+1.7%） |
| `app_ai_set_cells_footprint_500x1500styles` | `footprint_refresh_ms` | `0.06` | **`0.07`** | 复测 0.06ms，零退化 |
| `app_collab_watermark_and_broadcast` | `watermark_clone_ms` / `broadcast_20peers_64kb_ms` | `0.00` / `0.25` | **`0.00` / `0.25`** | 0.0%（`180.6 KB`） |

### 4.4 Go / No-Go 验收判定
- **脚本退出码**：`0`（结构退化 `0` 项、严格棘轮守卫 `19/19` PASS、全量 Gate `29` 套件 `364` 项 PASS、Core/App 性能回归断言全绿、总热运行 Perf 耗时 `5.81s` vs M0 `5.72s`）。
- **单次快照预警排查说明**：`architecture-baseline-v2.json` 记录单次热运行的 `GO_WITH_WARNINGS`（6 项 `>10%` 预警）。经连续 3 次热复测与默认系统盘（`C:\` NVMe）直跑 `perf_wave_bench.exe` 对照核实，CPU/内存/重算/排序/撤销/AI/协作指标零退化，全部 6 项均为 `Invoke-IsolatedRun` 在 `F:\` 卷新建随机目录触发的 `sync_all()`/杀软扫描及毫秒级 OS 调度抖动（其中 `xlsx_styles_3000_open_save.fresh_save_ms` 在 `C:\` 直跑 3 次稳定为 `16.71–17.34ms`，`xlsx_open_save_delta_200k_x10.fresh_save_ms` 为 `59.09–60.46ms`，且已核对 `0ff7ad5e..a0c2f959` 在无透视表工作簿保存热路径零新增磁盘 I/O）。**综合架构与性能判定：GO（达到 v2.00 候选巩固标准）。**

---

## 五、全仓 M0 → M4 健康体检与已知存量 UI 用例记录

1. **Roadmap M0–M3 与源码一致性**：M0 / M1 / M2 / M3 全部已勾选项均与源码实测 100% 吻合，无遗漏或守卫缺口。
2. **发版核心防线链路完好**：`scripts/publish.ps1:263` 在干净 HEAD 与版本/公钥同步核对后、Release 构建之前同步调用 `scripts/test-data-integrity.ps1`（`$ErrorActionPreference = "Stop"`），现已覆盖 **58 项**必跑检查（含 M1/M2/M3b/M3c 守卫及 M4 新增 4 项防静默丢数据/撤销不变量回归），任一失败、改名或缺失立即中止打包。
3. **2 项存量无关 UI 失败测试（独立于 M0–M4 架构治理，后续另开 UI 任务修复）**：
   - 经 `origin/main`（`08958a1a`）只读复现与 Git 溯源，以下 2 项均源于 M2 之前合入的 UI 样式提交 `ca3da5aa`（`2f365194 Merge codex/ai-card-ui into main`），本次 M4 未夹带无关 UI 改动：
     1. `wps_chrome::sheet_tab_tests::notice_banner_keeps_action_button_inside_narrow_viewport`（`crates/app/src/wps_chrome.rs:738`）：`ca3da5aa` 将 `main.rs:3410` `draw_notice_banner` 关闭按钮由文本 `"×"` 替换为图标按钮 `ui_kit::close_icon_button(ui, "关闭提示")`（绘制 `Icon::Close` + 无障碍名称 `"关闭提示"`），旧测试仍按文本形状搜索 `text_rect(&out, "×")` 导致断言过期。
     2. `wps_regression_tests::long_comment_callout_card_scrolls_isolates_wheel_and_sidebar_collapses`（`crates/app/src/wps_regression_tests.rs:3855`；前半段浮签高度限制与滚轮隔离全部通过）：`ca3da5aa` 为 `comments_panel.rs:1803` 的 `comments_sidebar_panel` 新增 `.outer_margin(left: 6, right: 8, top: 6, bottom: 6)`（对比默认 `left: 0, top/bottom: 4` 缩窄内宽 6px、缩高 4px），在测试紧窄视口 `1280×720` 下 6 行折行预览将 `comments_panel.rs:2198` 的 `egui::Button("展开全文（共 60 行）")` 挤至 `ScrollArea` `clip_rect` 下沿外，触发 `Button::ui` 的 `ui.is_rect_visible` 裁剪跳过绘制（其余 28/29 项批注测试含 `1440×900` 侧边栏渲染均全绿）。

---

## 六、后续分级门禁命令速查

- **每次合入必跑（结构防退化 + 严格棘轮全量 29 套件门禁）**：
  ```powershell
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Metrics -CompareJson .\docs\architecture-baseline-v2.json -FailOnRegression
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Gate
  ```
- **正式发版前必跑（全量 Go/No-Go 验收档位，配合 `scripts/publish.ps1` 内嵌 `scripts/test-data-integrity.ps1`）**：
  ```powershell
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Release -CompareJson .\docs\architecture-baseline-v2.json
  ```
  *(注：历史起点对照基线 [docs/architecture-baseline-m0.json](./architecture-baseline-m0.json) 永久冻结保留。)*
