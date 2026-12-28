# CELLAN 稳定性审查记录

后续审查见 [第二轮排序、移动、后台重算与协作接任](stability-review-2.md)。

2026-12-12。首轮从 `cf383f78` 开始，合入上游 VLOOKUP 重算改动后在 `889f3a83` 上复核。范围包括公式编辑、透视表刷新与历史、图表存盘、协作保存与接任。只使用合成工作簿、仓库测试素材、隔离的客户端环境和本机回环连接。

## 三类风险与复查方法

| 风险 | 应当始终成立的条件 | 必须观察的结果 |
| --- | --- | --- |
| 静默算错或漏存 | 保存回执只确认快照中已经写出的内容。点选引用不能把合法公式悄悄变成另一个算式。 | 比对公式原文、实际数值、待保存标记以及再次保存后重开的值。 |
| 一次操作误伤其他对象 | 提交、撤销、拒绝写入都只影响该命令参与的对象。共享切片器可能同时改变多张报表。 | 在两个操作之间插入独立修改或删除，逐次撤销、重做，核对两边的模型和输出。 |
| 组合操作回归 | 点击、拖选、切换工作表、后台完成、断线接任时，应沿用正确的目标对象和版本。 | 用相同起点分别跑单步、连续操作、被拒绝与无变化路径，核对焦点、历史深度、文件及另一端的结果。 |

## 已复现并处理的路径

### 图表已改动，较早的保存却清除了待保存标记

- 打开已含图表和图片的文件，发起后台保存，在旧回执到达前旋转图表或调整图表与图片的叠放顺序。原先只比较锚点等信息，绘图层的变化可能漏存。
- [XLSX 保存回执](../crates/core/src/xlsx.rs) 额外记录旋转角和相对图层。只改布局时保留绘图层的待写状态，同时独立处理图表标题等内容。未发生变化的对照组仍可完成保存。
- 四个 `xlsx::tests::chart_layout_receipt_*` 用例走画布补丁、旧回执、再次保存和重开。另检查首次保存期间新增、修改或删除图表的已有用例。

### 只接收他人修改的协作者误认旧回执

- 主持人冻结窗格，访客未发起本地写入。冻结信息已到而旧保存回执迟到时，访客原本会清除尚未写入文件的冻结状态。
- [协作序号检查](../crates/app/src/net.rs) 对带序号的回执同时检查本机待确认下限和已收到的房间变更序号。同房间重连保持序号单调，核验后的新房间使用新主持人的起始序号。保留旧协议无序号时的兼容行为。
- [回环协作用例](../crates/app/src/collaboration/peer_equality_b1_tests.rs) 通过实际连接接收冻结变更，再按确定顺序投递旧回执。检查旧文件仍未冻结、访客仍待保存，直至主持人完成新保存且文件重开正确。配套检查访客改列宽与新主持人从较小序号开始的接任路径。

### 后台刷新把其他报表卷入撤销，或遗漏共享切片器的一端

- 发起 A 的刷新，在取回结果前切换 B 的自动刷新或删除 B。原来的整份旧列表可能让撤销 A 时一起撤销 B。反过来，合并连续刷新时只记住目标报表，又会丢失共享切片器对另一张表的修改。
- [透视表刷新](../crates/app/src/pivot_ui.rs) 在派发时按报表 ID 记录本次已改动的模型，合并请求时保留最早的旧值。返回时以当前列表为基础构造历史，沿用 `check_pivot_write` 和 `commit_pivot_tx`。拒写时还原本次准备阶段改变的相关模型。
- [大表测试](../crates/app/src/pivot_ui/refresh_tests.rs) 在后台刷新路径核对 100 和 8300 两个汇总结果、两次撤销和两次重做。连接共享切片器分别覆盖直接刷新、已有刷新排队、计算期间开启保护。拒绝后不新增历史，独立写入仍在。
- 另用干净主线确认，已有五种协作状态用例在图表事务确认前就读取图表数。现让在线测试等待真实房间快照和双方确认，离线仍立即检查。未放宽生产权限。

### 公式栏选区与网格点选使用不同的替换范围

- 在 `=SUM(A8:B8)` 中只选 B 再点 D8，曾得到 `=SUM(A8:D88)`。选中完整 B8，连续点 C8、D8，曾丢掉 A8 起点。退出未改动的公式还可能产生一条空撤销。
- [点选准入](../crates/app/src/formula_edit.rs) 与 [替换区间](../crates/app/src/formula_edit/references.rs) 供网格和表头共用。单格改选保留另一端，换成完整区域或整行列时替换整段引用。表名、字符串和结构化引用内的类似坐标不单独改写。沿用原编辑提交和写入检查，离开未改变的普通公式栏草稿不再产生一次编辑。
- [交互测试](../crates/app/src/edit_regression_tests.rs) 使用真实 egui 帧，核对草稿、提交前原格、提交后 3 → 10、一次撤销与重做。格内拖选按字体测量，断言完整公式 `=SUM(E1)`，防止只检查包含 E1 而放过错误公式。

## 复验与后续范围

本轮新增 12 个用例，连同 6 个相关的已有用例一起登记。修复过程中先后用 8 个失败用例确认了图表旋转与遮挡顺序、旧协作回执、独立报表撤销、共享切片器撤销与拒写、截断引用和连续改选的问题。其余新增用例检查组合行为和正常对照。

| 在 `889f3a83` 加上本轮修复后执行 | 验证结果 |
| --- | --- |
| 核心库、历史缺陷、跨功能不变量和 VLOOKUP 重算 | 1,126 项通过，1 项手动计时用例按原配置忽略 |
| 客户端专项 | 139 项通过，1 项大型数组公式性能测量按原配置忽略 |
| Windows Glow 调试构建、Metrics、Fast | 构建及指标通过，32 项架构检查和 53 项 M6 检查通过 |
| Gate | 前 29 组共 449 项通过、4 项按原配置忽略，随后数据完整性检查 763 项通过 |

各组存在重复用例，数字按执行范围分别列出。未做发版或桌面人工验收。

上表保留当时的实测数据。要在隔离的 Windows 工作树复核，使用当前聚合测试目标与模块名。新增和强化的场景按测试全名登记在 [数据完整性清单](../scripts/test-data-integrity.ps1)，Gate 会运行这份清单。

```powershell
cargo test --locked --offline -p sheetcore --lib
cargo test --locked --offline -p sheetcore --test core_features -- v181_review_fixes::
cargo test --locked --offline -p sheetcore --test core_tx_sync -- m4_cross_invariants::
cargo test --locked --offline -p sheetcore --test core_formula -- perf_vlookup_recalc_suite::
cargo build --locked --offline -p app --no-default-features --features glow --bin app
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Fast
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Metrics -CompareJson .\docs\architecture-baseline-m0.json -FailOnRegression
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Gate
```

**历史差异。** 单独启动 `m6_guard_app_incremental_admission` 时，如果没有指定比较基准，会使用内置的 `c8000a03`。它对 [cell_shift.rs](../crates/app/src/cell_shift.rs) 的表格直接写入和 [structural_ops.rs](../crates/app/src/structural_ops.rs) 的手动状态标记报告 7 处命中。两份文件与 `889f3a83` 完全一致。应单独评估这些旧路径的事务归属。仅凭静态命中不能认定已有数据损坏。Fast 和 Gate 按当前分支与主线的共同基准检查增量。

优先补查以下交错场景。本轮自动化没有覆盖所有客户端版本、工作簿格式和多端时序。

1. 访客仍有本地未确认编辑时更换主持人。现有逻辑保留本地下限，需结合待发送队列验证新房间何时可以安全确认。
2. 多个操作同时修改同一张参与联动的报表，期间又移动源区域或插入行列。需要分别检查报表身份、坐标版本和撤销顺序。
3. 在 Windows 桌面使用不同 DPI、输入法和跨工作簿外链复跑组合手势。发版前另按 [人工验收清单](ACCEPTANCE_CHECKLIST.md) 使用外置样本执行 Excel 保存重开。
