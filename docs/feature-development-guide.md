# 为 CELLAN 增加一个编辑命令

先写一句可验收的操作定义。比如“对多选区中未被筛除的数值常量乘以同一个因子，重复坐标只处理一次，任何结果溢出则整批拒绝”。再确定操作修改内容、格式还是两者，以及撤销需要恢复哪些状态。

## 从需求选入口

| 场景 | 入口 | 调用方负责 |
|---|---|---|
| 大小写、数值换算、数字显示 | [SelectionEditHost](../crates/app/src/selection_edit.rs) | 纯标量变换、标签和参数校验 |
| 已有通用文本或值转换 | [execute_text_transform_in_rects、execute_cell_value_transform](../crates/app/src/tx_exec.rs) | 明确富文本和过滤策略。旧的去空格命令允许清理字符格式，新大小写命令跳过富文本 |
| 每格写入不同内容或样式 | [CellBatchIntent](../crates/core/src/tx.rs) → execute_cell_batch_edit | 只声明实际变化的维度。仅改样式用 CellWrite::style，避免写回公式缓存 |
| 粘贴、剪切、填充 | [传递策略](../crates/core/src/transfer.rs) 和对应家族入口 | 声明目标、清源、格式、属性、跨表范围。先完成所有预检再修改 |
| 异步计划 | [PreparedEdit / CommitGuard](../crates/app/src/tx_exec.rs) 及相应后台任务入口 | 提交前复核文档、工作表、坐标和计划依赖。相同显示值可能已换了输入所有者 |
| 批注、列宽、筛选等 | commit_meta_tx 和统一元数据出口 | 队列发送使用 enqueue_collab_sheet_meta。需要即时结果及回滚时使用 send_ordered_sheet_meta |
| 结构变更 | [structural_ops](../crates/app/src/structural_ops.rs) 和 CoordTransform | 保留坐标映射、待发队列顺序及协作冲突处理 |

显示可读取计算结果。复制输入、生成历史和发送编辑应使用 `authored_input` 或 `input_state`。通过公共执行层处理保护、租约、历史、版本、重算及协作。业务代码不取得 `&mut Workbook`、`&mut Sheet`、`&mut UndoStack` 或 `&mut Net`。如果新功能需要额外能力，先为公共层设计一项有明确写入范围和回放语义的能力。

## 从命令走到界面

1. 在 [selection_edit.rs](../crates/app/src/selection_edit.rs) 定义命令、标签和参数。大写命令只需要将 `str::to_uppercase` 传给 `host.transform_plain_text`。新增类似命令时无需复制遍历、锁检查和提交逻辑。
2. [tx_exec.rs](../crates/app/src/tx_exec.rs) 是宿主适配器。它稀疏扫描已存储单元格，按坐标去重，跳过自动筛选隐藏行，包含手动隐藏行。内容变换只改直接输入的常量。格式变换可改数值公式与数值溢出结果的显示，保留实际输入。多选区作为一次操作提交。
3. 在 [功能区资源](../crates/app/assets/ribbon/customUI.xml) 和 [动作分发](../crates/app/src/ribbon/actions.rs) 注册同一个命令名。需要参数时，参考[参数窗口](../crates/app/src/app_dialogs/data.rs)捕获工作表和选区，确认时重新校验。取消、切表、插行或目标失效不能写入旧坐标。
4. 在 [行为契约](../crates/app/src/edit_contract_tests.rs) 的 `CASES` 登记真实调用、输入、预期值和目标格式。预期值独立给出。至少加入一条从功能区触发的测试，并为新类型补充特殊边界。把必跑测试逐项登记到[数据完整性脚本](../scripts/test-data-integrity.ps1)，名称缺失或只匹配到零项都应失败。

## 产品验收

在“数据”选项卡的“表格工具”菜单选择下列命令。输入的工作表可以同时包含文本、常量、公式和动态数组。

| 操作 | 验收要点 |
|---|---|
| 文本转为大写或小写 | 普通文本按 Unicode 转换。保留富文本、源字符数据、公式和数值。字符扩展超过 32,767 个 UTF-16 码元时整批拒绝 |
| 选中数值乘以或除以 | 只处理数值常量。日期和百分比也是数值，按底层数值换算。除零、非有限参数或结果溢出时不提交任何格 |
| 设置小数位和千分位 | 支持 0 到 15 位小数和可选千分位。设置普通数字显示格式会替换原日期、百分比等数字格式，原值和其他样式保持不变 |

验收成功路径时比较编辑前、编辑后、撤销、重做、保存重开和真实 TCP 对端。拒绝与无变化路径应保留重做分支，不新增历史、不改工作簿、不推进版本或协作时钟。分别验证锁定、允许格式、协作租约、数组/透视表和多选重叠。涉及分块或算法切换时覆盖阈值前一项、阈值本身和后一项。

## 各阶段怎么验证

在任务 worktree 根目录使用 Windows MSVC 工具链。首次使用先执行 `cargo fetch --locked --target x86_64-pc-windows-msvc`。本地开发可指定一组关联测试，每个过滤名都必须匹配并通过。

```powershell
git fetch origin main
./scripts/arch-baseline.ps1 -Mode Fast -RelatedTests @("m55_trim_selected_cells")
./scripts/arch-baseline.ps1 -Mode Metrics -CompareJson docs/architecture-baseline-m0.json -FailOnRegression
./scripts/arch-baseline.ps1 -Mode Gate -OutJson target/gate.json
```

Fast 执行严格架构守卫、M6 验收和指定关联测试。Gate 加跑核心、客户端、格式往返和逐名校验的数据完整性门禁。Release 继承 Gate 并额外运行性能基准，按 [AGENTS.md](../AGENTS.md) 在正式发布前使用。任何档位都不负责签名或部署。

Gate 只允许四项既有独立探针按原测试组和全名跳过，分别涉及独立 Office 进程、桌面 Excel、超大替换计时和发行版沙箱。新增跳过项、同组替换跳过项、架构守卫或 M6 验收跳过都会阻止合入。

本地默认比较与 `origin/main` 的共同祖先。主线干净检出时检查上一提交，可用 `-DiffBase <SHA>` 指定起点。增量守卫检查新增文件及旧文件中新增或挪动的调用点，同时限制历史豁免上限。它是词法检查，跨文件别名、宏展开和参数语义需要行为测试与代码审查。

主线要求候选提交通过 `CELLAN / Windows Gate`。先推任务分支，在可信 Windows 工作树中审阅候选代码与验证脚本，确认工作区干净，再运行下列命令。禁止在持有写权限凭据的机器上运行未受信任的外部代码。

```powershell
git fetch origin main
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\verify-main.ps1 -Publish
if ($LASTEXITCODE -ne 0) { throw 'Admission failed' }
git push origin HEAD:refs/heads/main
```

[验证脚本](../scripts/verify-main.ps1) 每次创建独立报告，重跑 Metrics 和 Gate，检查提交、基线、测试组和忽略数。省略 `-Publish` 仅本地验证。启用后使用已有 GitHub HTTPS 凭据向当前提交登记状态，需有写入提交状态的权限。主线变化、合并或变基生成新提交后要重新验证。此检查信任有权发布状态的维护者。仓库规则拒绝缺少成功状态的提交。

[托管工作流](../.github/workflows/admission.yml) 可手动发起独立复核，使用只读仓库权限。个人样本、发布凭据及本机数据不进入托管环境。
