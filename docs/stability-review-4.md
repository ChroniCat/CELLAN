# CELLAN 稳定性审查第四轮

本轮在 [第三轮](stability-review-3.md) 的 `d8a8f7aa` 上继续，起始主线为 `b9bc1a67`，验证期间合入了 `b0170f86` 的样式菜单更新。用确定的操作顺序复现竞态，分别核对成功、拒绝、撤销和跨端状态。没有新增编辑入口或修改排序权限。

## 第一阶段　保护提交和入房之间的中间状态

### S4-01　来宾已发出排序，主持人先改了阈值

来宾在排序对话框按填色排序。等请求进入队列后，主持人将另一张表的阈值从 1.5 改为 0，再收取排序请求。原程序仍提示“已排序”。现在双方维持原记录顺序和样式，保留阈值修改，拒绝的排序不进入历史。修改阈值旁边的单元格时，字体颜色排序、撤销和重做仍正常。

[后台排序和协作排序](../crates/app/src/data_reorder.rs)共用[条件格式依赖分析](../crates/core/src/cf/sort_inputs.rs)。[重排事务](../crates/core/src/cell_shift_patch/conditional_paste/reorder.rs)按实际排序键和方向核对规则、差异格式、跨表直接引用和统计范围。提交沿用 `queue_room_paste`、`check_room_tx` 和 `commit_room_tx`。只读引用不扩大写入或锁定范围。

普通排序保留原公式摘要。可选的 `sort_basis` 只用于首次校验，旧主持人可忽略。颜色和图标排序若命中规则，摘要还包含依赖值。旧主持人无法验证这样的请求，会拒绝提交。旧来宾没有排序模式，当前主持人遇到相交规则会保守拒绝其排序。若旧请求到达前相关规则已全部删除，无法还原旧来宾的排序依据。协议仍为第 7 代兼容第 6 代。

不支持静态追踪的间接引用、公式链或过大的依赖范围可能要求重试或改变排序方式。条件格式排序最多核对 64 个不同的格式键。无关列上的复杂规则不参与校验。

### S4-02　首次打开协作文件后中断

[访客收件](../crates/app/src/collaboration/events.rs)按连接暂存首次握手，已打开且没有未保存修改的文件在终结事件到达前保持原状。增量构建器可以请求只读基线。断线及拒绝保留原有错误说明。已收齐的握手从清表到安装快照在同一次派发内完成，随后恢复帧预算。

回归用真实临时文件与回环连接，在最后一个快照事件前中断。原文件 A1 保持 17，冻结一行。切换到另一标签后收到完整快照，原标签 A1 变为 91，冻结两行一列，前台标签仍为空。另测过期帧立即退出，下一条实时消息仍须留在队列。空白首页加入不涉及原文件，沿用原路径。

## 第二阶段　接任比对开销和跨版本验证

### S4-03　不同内存页上的大表接任

[输入比对](../crates/core/src/store.rs)只遍历一次两份存储中出现的页和列，跳过共享页和完全相同的数字列块。对不相同的列按占用位图核对，包括仅在一侧存在的坐标。[快照核验](../crates/core/src/cell_shift_patch/overlay.rs)继续检查动态声明、溢出归属、已删除的输入和元数据。回归还覆盖末行修改、删除、正负零、公式结果相同而输入不同、最末列和最末行。

### S4-04　不同代际互换主持人与来宾

在任务工作树执行以下命令。脚本从本地 Git 导出两份源码，分别构建 Windows Glow 测试程序，在隔离目录内通过回环 TCP 交换工作簿。文件只用于传递监听端口和完成信号。运行日志位于构建目标下的 `stability-interop/run-*`。

```powershell
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File .\scripts\test-stability-interop.ps1
```

[测试脚本](../scripts/test-stability-interop.ps1)固定使用 `b9bc1a67`（第 6 代，最低第 5 代）和 `018f86af`（第 7 代，最低第 6 代）。两端都在编译前校验协议代际，构建目录按本轮和提交端隔离。此命令只回放历史协议，当前协议的兼容性由另行登记的相邻代际测试验证。[跨进程用例](../scripts/stability-interop.rs)检查双方实际协商代际、初始快照 A1=11、来宾写入 B1=42、主持人写入 C1=84，以及来宾将 D1:D2 从 9、2 排为 2、9。第 6 代主持人场景还给排序区域设置条件格式。

**本轮验收范围**为本机双进程。后续实机验收单列，使用两个支持相邻协议代际的发布客户端，在两台机器上互换主持人和来宾，分别核对初次加入、收发编辑、条件格式排序、断线接任和保存重开。本机归档的 v2.5 使用第 5 代协议，无法充当第 6 代客户端。

## 2026-12-12 验证记录

在 Windows 原生 Glow 调试环境中对 131,072 个数字单元格执行快照输入核对。计时排除建表、传输、安装和界面绘制。旧实现记录一次，新实现用独立测试进程运行七次，表中给出中位数。数据用于判断扫描成本，不作为硬性时限。

| 输入状态 | 修改前单次 | 修改后中位数 |
| --- | ---: | ---: |
| 内容相同，未共享内存页 | 9.15 ms | 1.32 ms |
| 缺少可信保存基线 | 21.38 ms | 1.15 ms |
| 共享相同数据页 | 41.8 µs | 18.5 µs |

跨进程测试的旧端取自主线 `b9bc1a67`，新端使用本轮源码。两次互换角色，四份日志中的协商代际、A1、B1、C1 和 D1:D2 均符合预期。全量接任耗时仍受工作簿大小、文本和元数据、网络及设备影响。

扩展验证还发现[二进制工作簿回归](../crates/core/tests/binary_boundaries.rs)使用未引用的样式表项模拟条件格式变更。两种原生写入器都按生效的规则比较格式。现分别核对孤立样式可保存且重开后原规则保持不变、真实新增规则拒绝写回且文件逐字节不变。未改动这两种格式的保存逻辑。

[坐标变换](../crates/core/tests/coord_transform.rs)、[图表和迷你图回归](../crates/core/tests/phase5_core.rs)原来把协作撤销和已保存的快照直接比较，唯一差异是 `host_clean`。依据[协作移动契约](../crates/core/tests/room_cell_shift.rs)共用[撤销后的预期快照](../crates/core/tests/support/shift_overlay.rs)，保留全量比较，另行断言初始快照已保存、撤销后工作簿待保存。连同二进制文件回归共 41 项通过，1 项需要独立签名样本，按原设置跳过。

## 回归入口

[数据完整性门禁](../scripts/test-data-integrity.ps1)新增七条必跑用例。跨版本测试使用独立脚本，需要两份源码及两个编译目录。

| 场景 | 用例 |
| --- | --- |
| 排序 | `room_sort_rechecks_cross_sheet_color_threshold_after_guest_submission`、`room_sort_format_digest_tracks_rule_removal_icon_inputs_and_legacy_requests` |
| 首次入房 | `b1_initial_join_interrupted_before_snapshot_preserves_clean_file`、`b1_initial_join_parked_tab_applies_only_complete_snapshot`、`expired_frame_installs_received_snapshot_before_manual_leave` |
| 接任 | `takeover_independent_pages_check_last_edit_and_deletion`、`takeover_sparse_pages_keep_input_ownership_and_exact_numbers` |

合入样式菜单后，106 项客户端回归、34 项架构守卫、53 项编辑准入检查、架构指标对比及 Windows Glow 调试构建通过。各套件部分重叠。全量 Gate 常规 29 组通过 462 项，按原设置跳过 4 项。首次数据完整性清单 938 项全部通过。主线增加两条样式菜单用例后，在严格模式下重新运行整份数据完整性清单，940 项全部通过。

核心全量复跑使用 `cargo test --locked --offline -p sheetcore --no-fail-fast -- --test-threads=1`。共 2,625 项通过，0 项失败，45 项按原设置跳过。此前一次并行运行中的 BIFF 加载测试未通过，随后两次串行核心库运行均通过。未改动该测试或加载逻辑，并发失败原因仍待确认。
