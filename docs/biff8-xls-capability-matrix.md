# CELLAN BIFF8 (`.xls`) 能力边界与 M4 实机验证矩阵

本文档定义 CELLAN 对老式 Excel 二进制工作簿（BIFF8 `.xls`）、WPS 原生 `.et/.ett` 以及常见伪 `.xls` 导出文件的支持范围、安全保护边界与可复用实机发布门禁结果。

---

## 1. 验证方法与三类结果模型

### 1.1 实机宿主矩阵

- **主验证宿主**：WPS Office 12.0（`KET.Application`，覆盖国内财税/政企主流办公环境）。
- **辅验证宿主**：Microsoft Excel 16.0（`Excel.Application`）。
- **零修复底线（含 `repairModeKnown` 区分与宿主版本校验）**：所有实机验证（含每次 `Snapshot` 与外部 `ReeditResave`）均校验 `provider` 与 `$app.Version` 主版本家族（Excel ≥ 15、WPS ≥ 11），且严格执行零修复策略：Microsoft Excel 16.0 显式指定 [Workbooks.Open 的 xlNormalLoad](https://learn.microsoft.com/office/vba/api/Excel.workbooks.open) 禁用自动恢复，记录 `excelCorruptLoad = 0`。若宿主提供 `RepairMode`，该值必须为 `false`；属性不可用时明确记录 `repairModeKnown = false` 和 `repairMode = null`，并要求正常打开模式的证据；WPS 12.0 强制要求 `repairMode != true`（当 WPS COM 暴露 `Workbook.RepairMode` 时要求 `repairModeKnown = true && repairMode = false`，当 WPS COM 未暴露该属性时允许 `repairModeKnown = false` 且强制 `repairMode = null`）。确认文件在 WPS 12.0 与 Excel 16.0 中零修复弹窗、零数据丢失、公式重算与数据透视表刷新准确，并覆盖 **外部宿主 `ReeditResave` → CELLAN 重开 → 二次编辑写回 → 宿主再验** 的双向回环。
- **隔离原则**：纯 CELLAN 门禁阶段强制关闭本机 Office COM（确保 100% 由纯 Rust 引擎读写）；Office COM 辅助边界在独立测试进程中单独验证，互不污染全局状态。

### 1.2 三类诚实结果模型

CELLAN 严格遵守「**绝不静默丢对象、绝不静默损坏原件**」原则，所有 `.xls` 写回行为归入且仅归入以下三类结果：

| 结果标记 | 中文含义 | 适用路径与保证 |
|---|---|---|
| `PURE_CELLAN_PASS` | 纯 CELLAN 原包无损写出 | 禁用本机 Office COM，由 `sheetcore` 纯 Rust 原生写出器（`xls_write`）或原包二进制重定位/结构补丁引擎（`biff8_native` + `biff8_reloc` + `biff8_rowblock` + `biff8_structural`）直接写出；非 `/Workbook` CFB 流（如 `/ETExtData`、`/_SX_DB_CUR/*`、`/_VBA_PROJECT_CUR/*`、`/MsoDataStore/*`）逐字节保留。 |
| `OFFICE_COM_ASSISTED_PASS` | 本机 Office COM 辅助写回 | 当编辑超出纯 Rust 原包边界（如富对象原包的复杂对象新增/重写、`.et/.ett` 写回等）且用户机器具备受支持的本机 Office/WPS 转换能力时，通过隔离实例辅助转换并回填私有附件。 |
| `PROTECTED_REFUSE_PASS` | 原件保护拒写 | 触发安全守卫（保护表、透视表落地区、删行命中批注/图形锚点、未建模高级记录、伪 `.xls` 覆盖原件等）时显式报错拒写，原文件 SHA-256 保持 100% 不变，并引导用户另存为 `.xlsx` 或全新 `.xls`。 |

---

## 2. 可复用 M4 发布门禁运行方式

所有命令均在仓库根目录（或独立 worktree 根目录）以 Windows PowerShell 5.1 执行，脚本默认追加 `--offline` 离线构建，并在任一测试套件或台账条目出现 `FAIL` 时返回非零退出码。

### 2.1 离线纯 Rust 门禁（默认，适用于 CI 与无 Office 环境）

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\biff8_m4_gate.ps1 `
  -Mode Offline `
  -TargetDir D:\cellan-target-xls-m1 `
  -TempDir D:\cellan-tmp\xls-m1
```

离线门禁自动执行：
- `sheetcore` 12 组 BIFF8/XLS 相关单元测试（`biff8_reloc`、`biff8_rowblock`、`biff8_structural`、`xls_print_names`、`xls_autofilter`、`sort_filter::`、`xls_cf`、`xls_table`、`xls_pseudo`、`xls_formula`、`xls_read`、`crypto::biff`）；
- `sheetcore` 26 个 BIFF8/XLS 集成测试套件（含 `biff8_m0_baseline`、`biff8_m1_varlen`、`biff8_m2_objects`、`biff8_m3_structural`、`biff8_m4_release_matrix`、`xls_pseudo_import`、`biff8_sst_review_fixes`、`biff8_structural_review_fixes`、`xls_af_read_save_fixes`、`xls_defined_name_scope`、`biff8_rich_source`、`biff8_validation`、`save_password_and_biff`、`office_file_compat`、`format_contracts`、`binary_boundaries`、`format_audit_roundtrip` 等）；
- `crates/app` 8 组 `.xls` 交互与诊断回归（`--no-default-features --features glow --bin app`，含 `xls_perf_ux_tests`、`filter_choices::`、`open_formula_tests::preserved_biff_reference_`、`validation::*`、`doc_io::*`、`edit_regression_tests::load_banner_distinguishes_compat_inplace_biff_from_damaged_document`、`m4_e2e_invariant_tests`）。

针对定义名称，完整实机门禁会在 Excel 和 WPS 中强制重算两张表并校验每个探针的数值。BIFF8 导出使用同表 SUPBOOK 表示随调用工作表变化的引用。CELLAN 的名称求值按指定坐标取值，因此导出时将名称中的行列锚定，例如 `A1` 重开显示为 `$A$1`。Excel 中原本按调用单元格偏移的外来名称仍需核实，原包保留与重新导出需区分。

WPS 长口令验证单独记录进入和离开带口令的 `Workbooks.Open` 的时间阶段。只有该调用中持续 20 秒的超时，或明确的口令拒绝，才可记录为 `LIMITATION`。等待互斥锁、启动进程和打开后的验证超时均判失败。

### 2.2 完整实机发布门禁（含离线 + 实机 WPS 12.0 & Excel 16.0 + JSON 台账与报告）

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\biff8_m4_gate.ps1 `
  -Mode Full `
  -RequireCleanTree `
  -TargetDir D:\cellan-target-xls-m1 `
  -TempDir D:\cellan-tmp\xls-m1 `
  -LedgerJsonOut D:\cellan-tmp\xls-m1\m4_ledger.json `
  -ReportMdOut D:\cellan-tmp\xls-m1\m4_report.md
```

完整模式在通过离线门禁后，依次在两个独立进程中运行：
1. `biff8_m4_release_matrix::m4_live_wps_and_excel_release_matrix`（纯 CELLAN，禁用 Office COM）；
2. `biff8_m4_release_matrix::m4_live_office_com_assisted_boundary`（独立进程启用 Office COM 辅助边界对照）。同一阶段还运行 native_office_formats 的真实写回和来源冲突测试。
   默认开启 Office 兼容时，metadata.xls 仍由原生 BIFF8 读取。仅在脚本的独立 COM 对照子进程同时启用 --features office-provider-comparison 并显式设置 CELLAN_BIFF8_PROVIDER=office，允许可重定位、无宏且通过 Office 预检的 BIFF8 文件优先走转换，结束后恢复环境。

两者均通过环境变量 `CELLAN_M4_LEDGER_OUT` 输出结构化 JSON 台账（`schema_version: 1`, `rows: [...]`），由 `scripts/biff8_m4_gate.ps1` 按 `id` 合并汇总、校验 15 项预期场景 ID 完整性（`Test-ExpectedLedgerIds`）与逐场景强契约（`Test-LiveLedgerContracts`：逐行强校验 `pure_cellan` / `office_com` / `wps12` / `excel16` / `external_resave_cycle` 允许状态集，拒绝未知 ID、空状态、非预期 `SKIP` 及重复冲突行；缺失任一 ID 或出现任一契约违例即判定门禁失败）、记录 `git_dirty` 工作区干净状态（正式签发时传入 `-RequireCleanTree` 强制拒绝脏树），并写出 `-LedgerJsonOut`（含 `contract_violations`）与 `-ReportMdOut`。

---

## 3. 核心能力分层总览（M0–M4）

| 能力域 | 实现模块 | 支持详情 |
|---|---|---|
| 纯原生 BIFF8 读写 | `xls_read.rs`、`xls_write.rs`、`xls_formula.rs` | 数值/文本/布尔/错误、样式/字体/边框/填充/数字格式、合并单元格、行列尺寸与隐藏、冻结窗格、批注（`NOTE`/`TXO`）、超链接（`HLINK`）、公式（含 3D 引用、`NAME` 3D 引用与作用域感知 `NameSpace`、`0x3A/0x5A/0x7A` 三类操作数）、`SHRFMLA` 容错与 `CONTINUE` 续块。 |
| 高频办公对象（M2） | `xls_print_names.rs`、`xls_autofilter.rs`、`xls_cf.rs`、`xls_table.rs` | `Print_Area` / `Print_Titles`（兼容 Excel 内置名与 WPS 12.0 字面量）、`HPageBreaks`、`AutoFilter`（`_FilterDatabase`/`FILTERMODE`/`AUTOFILTERINFO`/`AUTOFILTER`）、条件格式（`CONDFMT`/`CF`/`CFEx`）、数据验证（`DVAL`/`DV`）、表格对象（`FeatHdr11`/`Feature11`/`Feature12`/`List12`，含 `totals_row` 与 WPS 重存 `Feature12` 升级兼容）。 |
| 复杂原包无损写回（M1/M3） | `biff8_native.rs`、`biff8_reloc.rs`、`biff8_rowblock.rs`、`biff8_structural.rs` | 支持任意长度文本编辑（`SST`+`CONTINUE`+`EXTSST` 自动重算与 `BOUNDSHEET`/`INDEX`/`DBCELL` 重定位）、常量/布尔/错误/清空/空白补写（含 `MULRK`/`MULBLANK` 拆分）、未锁定表整行 `InsertRows`/`DeleteRows` 及新行常量与独立公式写入，同步重定位 `FORMULA`/`SHRFMLA`、跨表 3D 引用、全局 `NAME`、透视表源区 `DCONREF`、图表 `BRAI`、`MERGEDCELLS`、`CONDFMT`/`CF`/`CFEx`、`DVAL`/`DV`、`Feature11`/`Feature12`、`HLINK`、`NOTE`、`HPageBreaks`、`PANE`/`SELECTION` 与 `MSODRAWING` Escher `ClientAnchor`，逐字节保留 `/ETExtData`、`/_SX_DB_CUR/*`、`/_VBA_PROJECT_CUR/*`、`/MsoDataStore/*`。 |
| 原包整列增删与整行整列格式 | `biff8_columns.rs`、`biff8_column_ops.rs`、`biff8_axis_styles.rs` | 未锁定表 `InsertCols`/`DeleteCols`，可与整行增删和内容编辑混用。先在原数据流里移动列，再重新读入并与当前工作簿比对，其余差异交给常规写回。同步移动单元格、共享公式、跨表引用、`NAME`、`DCONREF`、图表 `BRAI`、`COLINFO`、合并区、冻结窗格、批注、筛选、条件格式、数据验证、超链接、`Feature11`/`Feature12` 与图形锚点。整行整列格式写入 `ROW`/`COLINFO`，已有单元格记录同时更新。 |
| 原包合计缓存 | `biff8_results.rs` | 改数后把受影响公式的新结果写回原文件，直接读取文件的程序不再取到旧值。 |
| WPS 扩展样式槽多于主样式表的 `.xls` | `biff8_cfb.rs`、`biff8_native.rs` | 对仅含普通工作表的原包，校验主表 `XFCRC`、样式引用及重定位条件。通过后按现有权限编辑数值、文本或增删整行，原样保留 `/ETExtData`。需要追加主样式或改写工作表目录时须另存为 `.xlsx`。 |
| 新增报表与批注 | `biff8_objects.rs`、`biff8_added_sheets.rs`、`biff8_sheet_order.rs`、`biff8_pivot.rs`、`biff8_pivot_storage.rs`、`biff8_note_add.rs` | 在普通工作表之间插入新表、写入多个工作表数据源的原生透视表及缓存、增删和修改传统批注、保留 CELLAN 对话。适用范围见下节。 |
| BIFF8 加密与口令兼容 | `crypto_biff.rs` | 支持 Standard RC4、128 位 CryptoAPI RC4、Legacy XOR 及 `VelvetSweatshop` 透明解密；写回超过 15 字符或含非 ASCII 的 Legacy XOR 口令时自动升级为 128 位 CryptoAPI RC4。 |
| 伪 `.xls` 兼容导入（M3） | `xls_pseudo.rs`、`xls_pseudo_tables.rs`、`xls_pseudo_mhtml.rs` | 严格仅在非 CFB（非 `D0 CF 11 E0`）且非 ZIP（非 `PK\x03\x04`）的 `.xls` 上触发；支持 HTML `<table>`（嵌套表格按 Excel 的方式展开成独立单元格，不导入隐藏内容，`="00123"` 按文本读取）、多工作表 MHTML、多表 SpreadsheetML 2003 XML、TSV/CSV；个别坏字节只影响所在文字并提示；自动探测 UTF-8 BOM / UTF-16LE/BE / `<meta charset>` / XML `encoding` / UTF-8 / GB18030，保留前导零（如 `001234`）与 >15 位长编号（银行卡/身份证/20 位电票号）；强制 `fatal: true` + `load_incomplete = true` 保护原件，支持另存 `.xlsx` 或真 BIFF8 `.xls`。 |

---

### 3.1 新表、数据透视表和批注的原生保存

在支持原包写回的 BIFF8 工作簿中，可以在普通工作表之间插入新表，在新表中放置多张透视表，再添加批注并保存。保存沿用原有临时文件校验和来源摘要检查。记录无法安全写回时，原文件不变，未保存的编辑仍保留在当前窗口。格式限制引起的保存失败会暂停自动重试，修改内容后可再保存。

- **原工作表**可改名、移动、删除，也可在同一次保存中插入工作表、按整行增删并重写透视表和批注。保存时核对来源摘要、工作表身份和行操作记录。涉及未处理的外部引用、受保护的对象、宏工作表目录或无法更新的三维引用时会拒写。删除已被引用的工作表可能需要先处理引用。
- **原生透视表**使用 BIFF8 的 `SXVIEW`、`DCONREF` 和 `/_SX_DB_CUR`。支持以本地工作表为源的常用行列布局、多值字段、页筛选、常用汇总、手工排序、隐藏和折叠项目、分类汇总、部分日期和数值分组、常用差值和百分比以及可编译为 BIFF8 公式的计算字段。空透视表保留向导占位区。Excel 经典布局刷新时可能增加一行或一列。多选页字段可能显示为“全部”，可在字段项目中核对实际排除项。
- **外部透视表**可从不含 CELLAN 扩展的文件中读取。仅接管缓存目录末尾连续、非共享、能逐项核验来源和重新计算结果的普通报表。仅编辑无关单元格时保留这些原生记录。涉及透视图、未知记录、跨文件数据或无法复算的报表继续原样保留，禁止直接覆盖其输出区域。
- **兼容保存**对部分切片筛选和动态条件把当前选中的项目写入原生报表，完整筛选规则和切片器由 CELLAN 恢复。计算项的总计口径可能随软件而变。此类计算项、非重复计数、中位数、排名及部分高级分组会在普通单元格中保存结果，并将可编辑模型写入同一文件的 `/CELLAN.BIFF8` 扩展。CELLAN 在生成文件及重开时核验结果区域，失败时不覆盖原件。Excel 和 WPS 只能读取这些报表的单元格结果，其他原生报表仍可在其中刷新。
- **批注和跨软件编辑**通过 `NOTE`、`OBJ`、`TXO` 及绘图记录保存传统批注。对话批注在其他软件中显示为传统批注摘要。扩展保留完整对话与解决状态。其他软件重新保存时可能移除扩展，之后只能从标准记录恢复相应内容。若扩展与原生记录不一致，CELLAN 仍显示工作表和传统批注，禁止覆盖原件。
- **保存边界**继续执行加密、保护、共享、签名、来源摘要、未完整解析对象和 BIFF8 行列与文本长度限制。超出支持范围时先保留当前窗口，并另存副本重新打开核对。
- **回归入口**包括 `biff8_advanced`、`biff8_incremental_patch`、`biff8_pivot::tests`、`biff8_pivot_read::tests`、`xlsx::biff8::sheet_order::tests` 和 `xls_perf_ux_tests::biff8_pivot_wizard_new_sheet_and_threaded_comment_save_reopen_and_save_again`。以上用例独立于下方历次 M4 实机台账。

## 4. 场景 × 样本实机验证矩阵（M4 发布门禁实测台账）

以下实测数据保留并归属于基线代码提交 `ca963184cc7b2e33815544c58460b7a875889357` 的 `scripts/biff8_m4_gate.ps1 -Mode Full -RequireCleanTree` 实机门禁（`git_dirty = false` / `git_dirty_count = 0`，UTC `2026-12-08T11:46:15Z`，退出码 `0`）：

> **M4.2 门禁收紧说明（不改写上述 `ca963184` 历史实测数字）**：在 `ca963184` 实机基线之上，M4.2 进一步收紧了门禁防假通过与实机断言：
> 1. `scripts/biff8_m4_gate.ps1` 新增 `Test-LiveLedgerContracts` 逐场景契约校验，合并时不再将空状态静默回填为 `NA`/`SKIP`，并拒绝未知 ID、非预期 `SKIP` 与重复冲突行；
> 2. `M4-09b` 对 WPS 12.0 超长口令不再将任意异常吞并为 `LIMITATION`——成功打开时必须同时通过 `assert_host_clean_open` 与 `A1`/`B1=8888.5` 探针校验，失败时仅对已知 20s 口令弹窗超时或显式 COM 口令拒开错误记 `LIMITATION`，其余崩溃/JSON/脚本/互斥锁错误一律直接报错失败；
> 3. `biff8_host_verify.ps1` 为探针新增 `fontBold` / `fontUnderline` / `fontUnderlineActive`，`M4-COM-01`（及 `M4-03`）新增 `H9` 公式（`=2*3`）、`H10` 粗体+下划线、`cfCount >= 1` 与 `B2` 数据验证（`dvType = 3`）实机断言；
> 4. `assert_host_clean_open` 新增 `provider` 与 `version` 主版本家族校验，且 `M4-01`/`M4-03`/`M4-05`/`M4-06`/`M4-07`/`M4-08` 全部外部 `ReeditResave` 结果均显式校验而不再丢弃。

- **离线纯 Rust 门禁（`sheetcore` + `app`）**：**40/40 套件 PASS**（通过 **253**，失败 **0**，忽略 **6**；涵盖 11 组 `sheetcore` 单元测试、22 个 `sheetcore` 集成套件及 7 组 `app` `.xls` 回归）。
- **实机宿主门禁汇总（15/15 预期场景 ID 齐全，`missing_expected_ids = []`，`FAIL = 0`）**：
  - 独立进程：`m4_live_wps_and_excel_release_matrix` **PASS**（`1/1`，耗时 546.57s）、`m4_live_office_com_assisted_boundary` **PASS**（`1/1`，耗时 31.23s）。
  - 三类结果：`PURE_CELLAN_PASS = 11` | `OFFICE_COM_ASSISTED_PASS = 2` | `PROTECTED_REFUSE_PASS = 4` | `FAIL = 0`（注：`M4-COM-01` / `M4-COM-02` 同时记录纯 CELLAN 拒写保护与 Office COM 辅助写回对照）。
  - 宿主结论：**WPS 12.0**（`PASS = 13`, `LIMITATION = 1`, `SKIP = 0`, `NA = 1`, `FAIL = 0`）；**Excel 16.0**（`PASS = 13`, `LIMITATION = 0`, `SKIP = 1`, `NA = 1`, `FAIL = 0`）。

| ID | 分类 | 样本 | 实测场景 | 纯 CELLAN | Office COM 辅助 | WPS 12.0 | Excel 16.0 | 外部重存回环 | 实测结论与证据 |
|---|---|---|---|---|---|---|---|---|---|
| M4-01 | `plain` | `real_excel.xls` | 2 次纯 CELLAN 变长/数值保存 + WPS `ReeditResave` → CELLAN 二次保存 | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `WPS+CELLAN` | 连续 2 次保存 + WPS 重存 + CELLAN 二次写回均 `repairMode=false` |
| M4-02 | `gb2312` | `gb2312-double-underline-validation-cf.xls` | GB2312 富文本 + DV + CF + `InsertRows` 纯 CELLAN 保存 | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `NA` | GB2312 双下划线、DV 与 CF 在 WPS 12.0 / Excel 16.0 均完好 |
| M4-03 | `chart_af_note` | `metadata.xls` | 2 次纯 CELLAN 变长/类型切换保存 + WPS `ReeditResave` → CELLAN 重开 | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `WPS+CELLAN` | 图表、AutoFilter、CF、DV、批注、超链接与冻结窗格完整保留 |
| M4-04 | `table_cf12` | `features.xls` | 2 次纯 CELLAN 编辑并保留表格 `T1` + `CF12` 色阶 + DV | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `NA` | 表格 `T1` 名称、`CF12` 色阶（`type=3`）与 DV 在 WPS 12.0 / Excel 16.0 均实测完好；对 `CF12` 的 `InsertRows` 守卫见 `M4-12` |
| M4-05 | `pivot_media_shrfmla` | `wps_invoice_ledger.xls` | `InsertRows` + `VLOOKUP`/`ROUND` + 稀疏 `A100` + `Save/Undo/Save/Redo/Save` + 透视刷新 + WPS & Excel `ReeditResave` | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `WPS+EXCEL+CELLAN` | `DCONREF` 扩展至 `R4C1:R43C8`，`RefreshTable()` 增量 `+2000` 精确；稀疏 `辅助参数!A100` `INDEX`（4 槽 `DBCELL`）及保存后 `Undo`/`Redo` 在 WPS 与 Excel 均验证通过；`/ETExtData` 与 `/_SX_DB_CUR/0001` 逐字节一致 |
| M4-06 | `sst_protect_table` | `wps_recon_attendance.xls` | 多表 `InsertRows`（对账单 AF/CF/DV + 超级表扩行）+ `E5` 货币 `XF 64` + 2 次保存 + WPS `ReeditResave` + CELLAN 二次写回 | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `WPS+CELLAN` | `SUBTOTAL`/CF=3/DV/保护表/表格 `A1:E10` 及 `E5` `¥#,##0.00` 货币格式在 WPS 与 Excel 均验证通过；`/ETExtData` 与 `/MsoDataStore` 逐字节一致 |
| M4-07 | `vba_macro` | `real_macro.xlsm->.xls` | 隔离 VBA `.xls`：2 次纯 CELLAN 变长/数值保存 + WPS `ReeditResave` → CELLAN 重开 | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `WPS+CELLAN` | Excel 16.0 实测 `hasVBProject=true`，WPS 12.0 与 Excel 16.0 均 `repairMode=false`，全部 `/_VBA_PROJECT_CUR/*` 流逐字节一致 |
| M4-08 | `native_xls_write` | `native_m2_m3_structural.xls` | 原生 `xls_write` 行列增删 + 全部 M2 对象 + 3/4 规则拆分 CF + 表格汇总行 + 表级 `NAME` + WPS 重存 | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `WPS+CELLAN` | 全部 M2 对象、3 规则与 4 规则拆分 CF（`CONDFMT ccf<=3`）、表格 `totalsRow` 及 3D 表级 `NAME` 在 WPS 12.0 / Excel 16.0 全部通过 |
| M4-09a | `encrypted` | `real.xls` + `xor.xls` + `unicode_rc4_15.xls` | 加密 `.xls`：CryptoAPI RC4、Legacy XOR 与 15 字符中文 XOR→RC4 升级 | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `NA` | `real.xls` 与 15 字符中文 XOR→RC4 升级在双宿主均 `PASS`；原始 `xor.xls` 在 CELLAN 与 WPS 12.0 正常打开（Excel 16.0 拦截过时 XOR `[0,0]`） |
| M4-09b | `encrypted` | `unicode_rc4_25.xls` | 超过 15 字符中文口令加密 `.xls`（CryptoAPI RC4 升级） | `PURE_CELLAN_PASS` | `NA` | `LIMITATION` | `PASS` | `NA` | CELLAN 与 Excel 16.0 均 `PASS`；WPS 12.0 自身限制 `.xls` 打开口令最长 15 字符 |
| M4-10 | `pseudo_xls` | `gbk_html.xls` + `xmlss_2003.xls` + `utf16_tsv.xls` | 伪 `.xls` C14 原件拒写保护 + 另存真 `.xls` 与 `.xlsx` | `PURE_CELLAN_PASS` | `NA` | `PASS` | `PASS` | `NA` | C14 禁止直接覆盖原文件；另存 `.xls`/`.xlsx` 在 WPS 与 Excel 均保留前导零、>15 位长编号及 XMLSS 3D 公式（`2501.0`） |
| M4-11 | `wps_et` | `native.et` + `native.ett` | WPS `.et/.ett` 离线直接覆盖拒写保护 + 另存 `.xls/.xlsx` | `PROTECTED_REFUSE_PASS` | `NA` | `PASS` | `PASS` | `NA` | 禁用 Office COM 时拒绝直接覆盖 `.et/.ett`（原件未改动）；另存 `.xls`/`.xlsx` 在 WPS 与 Excel 均 `PASS` |
| M4-12 | `guard_refusal` | `wps_invoice_ledger` + `wps_recon_attendance` + `features.xls` | 保护表、`SXVIEW` 透视页、`CF12` `InsertRows`、删行撞 `NOTE`/图片/合并守卫 | `PROTECTED_REFUSE_PASS` | `NA` | `NA` | `NA` | `NA` | 纯 Rust 写前安全守卫（未调用外部宿主 COM）；全部 6 类不安全结构编辑均干净拒写，原文件 SHA-256 100% 未变更 |
| M4-COM-01 | `office_com_boundary` | `metadata.xls` | 含未建模对象的 BIFF8 上执行通用公式+样式编辑（Office COM 辅助 + 并发冲突守卫） | `PROTECTED_REFUSE_PASS` | `OFFICE_COM_ASSISTED_PASS` | `PASS` | `PASS` | `NA` | 纯 CELLAN 拒绝未建模原包的公式/样式写回；Office COM 辅助写回保留 Chart/AF/CF/DV/Note/HLink；外部并发修改冲突仍严格拒写 |
| M4-COM-02 | `office_com_boundary` | `native.et` | 通过本机 WPS COM 对 `.et` 执行原位编辑保存 | `PROTECTED_REFUSE_PASS` | `OFFICE_COM_ASSISTED_PASS` | `PASS` | `SKIP` | `NA` | 纯 CELLAN 拒绝直接覆盖 `.et`（可另存 `.xls`/`.xlsx`）；WPS COM 可原位保存 `.et`；Excel 16.0 原生不支持 `.et` |

---

## 5. 已知平台与格式边界（含 M4 实机验证发现）

1. **WPS 12.0 `.xls` 口令长度限制（`M4-09b`）**：WPS 12.0 自身通过 COM / 界面打开 `.xls` 的密码上限为 **15 字符**；超过 15 字符的 CryptoAPI RC4 加密 `.xls` 在 CELLAN 与 Microsoft Excel 16.0 中均可正常读写，在台账中对 WPS 12.0 诚实标注为 `LIMITATION`。
2. **Legacy XOR `[0,0]` 加密兼容性（`M4-09a`）**：Microsoft Excel 16.0 会主动拦截过时的 Legacy XOR `[0,0]` 加密文件，WPS 12.0 自身的 Legacy XOR 读取器在解析原始 `xor.xls` 时对 `BOUNDSHEET` 尾字节存在瑕疵；CELLAN 严格按 MS-OFFCRYPTO §2.3.7.2 无损解密，并在写回超过 15 字符或含非 ASCII 口令时自动升级为 128 位 CryptoAPI RC4，升级产物在 WPS 12.0（≤15 字符）与 Excel 16.0 均可干净打开。
3. **WPS 12.0 透视表重存跨宿主差异（`M4-05`）**：实机在未经 CELLAN 修改的原始 `wps_invoice_ledger.xls` 上即可复现：当 WPS 12.0 执行 `RefreshTable()` 后以 `SaveAs(56)` 重存含透视表的 `.xls` 时，生成的产物在 WPS 12.0 与 CELLAN 中可正常打开，但 Excel 16.0 会报 `Workbooks.Open` 失败；而 **CELLAN 纯 Rust 写出产物** 与 **Excel 16.0 `ReeditResave` 产物** 均可在 WPS 12.0 与 Excel 16.0 双宿主下 `repairMode=false` 无损打开。
4. **WPS 12.0 个人版 COM 属性差异（`Workbook.RepairMode` 与 `HasVBProject`，`M4-07`）**：WPS 12.0 个人版在部分场景下不通过 COM 暴露 `$wb.RepairMode`（脚本记录 `repairModeKnown = false`、`repairMode = null`，门禁严格拒绝 `repairMode = true`；Microsoft Excel 16.0 在属性不可用时须有显式 `xlNormalLoad` 打开证据）且不暴露 `$wb.HasVBProject`（查询回退为 `false`）；Excel 16.0 实测返回 `hasVBProject=true`，且 CELLAN 二进制校验确认全部 `/_VBA_PROJECT_CUR/*` 流逐字节一致。
5. **WPS `.et/.ett` 跨宿主与离线边界（`M4-11` / `M4-COM-02`）**：Microsoft Excel 16.0 不支持直接打开 `.et`（台账记 `SKIP`）；纯 CELLAN 离线模式下支持读取 `.et/.ett`、保护拒写原文件并另存为标准 `.xls`/`.xlsx`；原位保存 `.et` 需通过本机 WPS COM 辅助完成（`OFFICE_COM_ASSISTED_PASS`）。
6. **结构行编辑原包安全边界（统一 `PROTECTED_REFUSE_PASS`，原文件零修改）**：
   - 目标工作表开启保护（`PROTECT`/`PASSWORD`/`FEAT isf=2`）或工作簿开启结构保护/共享密码保护；
   - 目标工作表含数据透视表落地区（`SXVIEW`）且位于或受行移位影响；
   - `DeleteRows` 命中批注 `NOTE`、`MSODRAWING` 非绝对锚定图形/图片、`MERGEDCELLS` 合并区、`DCONREF`/`_FilterDatabase`/`Feature11` 表头或汇总行；
   - 目标工作表存在未完整支持原包行移位的 `CF12`/`CondFmt12`/`AUTOFILTER12`、`SCENARIO`/`SCENMAN`（方案管理器）或与移位区域重叠的多格 `ARRAY`、`TABLE` 记录（只占一格的 `ARRAY` 随所在行删除）；
   - 整列增删在受保护、有允许编辑区域、含方案或未支持筛选条件的工作表上拒写，会移动透视表或模拟运算表、切开数组公式、改变超级表的列时也拒写；
   - 移位后任一坐标超过 BIFF8 物理上限（65,536 行 / 256 列），或新公式需要扩展全局 `EXTERNSHEET`/`_xlfn.*` `NAME` 表。
7. **伪 `.xls` 文件保护边界（C14，`M4-10`）**：
   - 任何非 CFB / 非 ZIP 的伪 `.xls`（HTML 表格、SpreadsheetML 2003 XML、TSV/CSV）打开后一律挂 `fatal: true` 兼容诊断并置 `load_incomplete = true`，**禁止直接 `Ctrl+S` 覆盖原文件**，用户可正常查看、编辑、复制并另存为标准 `.xlsx` 或全新真 BIFF8 `.xls`；
   - 真实 BIFF8（`D0 CF 11 E0`）与改后缀 `.xlsx`（`PK\x03\x04`）绝不被伪 `.xls` 分支劫持；损坏 CFB、随机二进制、PDF/PNG/JSON、普通文本及非表格 XML 一律拒绝导入。
8. **原生写出器的 BIFF8 格式固有限制**：
   - `.xls` 物理上限 65,536 行 × 256 列、最多 255 张工作表；
   - 不支持原生线程式批注（CELLAN 对话保存方式见第 3.1 节）、动态数组 `#` 引用、页面水印、奇偶/首页不同页眉页脚、CELLAN 审计链、现代加密密码或结构化引用公式的表格计算列——上述特性会通过 `xls_write::lossy_features` / `compatibility_warnings` 显式提示受影响工作表与对象，且逐块/逐表写出其余受支持的经典条件格式（含超过 3 条规则按 MS-XLS §2.4.58 自动拆分为 `ccf <= 3` 的多条 `CONDFMT`）与普通超级表；
   - 数组运算公式（如 `=SUM(B1:B3*C1:C3)`）和 `Ctrl+Shift+Enter` 数组公式写成 `ARRAY (0x0221)` 记录（`xls_array.rs`），Excel 打开后结果不变。动态数组溢出改存为固定区域的数组公式并提示。旧文件里仍显示隐式交集结果的公式保持普通公式。模拟运算表仍只保留计算结果；
   - 普通公式记录里当作单个值使用的区域只取本行或本列一格（`=B:B*2`）。打开 `.xls` 和 `.xlsx` 时按 Excel 的做法显示为 `=@B:B*2`（`implicit_cells.rs`），重算后数值不变，保存时去掉 `@` 还原成普通公式。缓存值证明原公式按整个区域计算的（旧版 CELLAN 存的 `=SUM(B1:B3*C1:C3)`）保持原样。
   - 原包写回不要求 `INDEX` 和 `RECALCID` 记录，因此 CELLAN 自己写出的、含名称或批注的 `.xls` 也能正常编辑。缺 `RECALCID` 时 Excel 打开必定重算。
   - 筛选勾选 3 项以上和按年月日勾选写成 `AUTOFILTER12`/`CONTINUEFRT12`，每列最多 10,000 项。按颜色和动态条件筛选仍须另存为 `.xlsx`；
   - 插入列把格式推出第 256 列时舍去这部分格式，与 Excel 一致。推出的是数据时拒绝保存；
   - 自定义数字格式最多 206 种（Excel 的实际上限），超出时拒绝保存并提示；没有 `FORMAT` 记录的内置编号 27–36、37–44、50–58 按简体中文区域显示；
   - WPS 留下的错误 `EXTSST` 指针不再妨碍保存，保存时一并修正；局部变色、加粗的文字格可以直接改写；
   - **BIFF8 `ROW.fDyZero` 单比特隐藏语义（活动 AutoFilter 与手动隐藏行叠加边界）**：BIFF8 二进制 `ROW` 记录仅提供单一隐藏标志位 `fDyZero`（`grbit & 0x0020`），不像 OOXML 那样区分「手工隐藏」与「筛选隐藏」两个独立位；因此当同一活动自动筛选区域内既有活动筛选条件又存在手工隐藏行时，写出并重读 `.xls` 后，落在活动筛选数据区内的被隐藏行会按活动筛选条件重新归类（清除筛选后可能一并恢复可见，或无法与筛选隐藏精确区分）。如需在活动筛选区严格区分手工隐藏与筛选隐藏，建议保存为 `.xlsx`。
