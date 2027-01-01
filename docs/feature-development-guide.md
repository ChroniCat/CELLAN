# 为 CELLAN 增加一个编辑命令

先写一句可验收的操作定义。比如“对多选区中未被筛除的数值常量乘以同一个因子，重复坐标只处理一次，任何结果溢出则整批拒绝”。再确定操作修改内容、格式还是两者，以及撤销需要恢复哪些状态。

选入口前按[性能与可靠性准入](performance-governance.md#开发准入)标记受影响的场景。比如给多选区批量写入公式，要同时考虑前台输入、依赖更新、取消后释放和协作者接收顺序。把具体风险写进行为契约，复用下表的提交入口。

## 从需求选入口

| 场景 | 入口 | 调用方负责 |
|---|---|---|
| 大小写、数值换算、数字显示 | [SelectionEditHost](../crates/app/src/selection_edit.rs) | 纯标量变换、标签和参数校验 |
| 已有通用文本或值转换 | [execute_text_transform_in_rects、execute_cell_value_transform](../crates/app/src/tx_exec.rs) | 明确富文本和过滤策略。旧的去空格命令允许清理字符格式，新大小写命令跳过富文本 |
| 每格写入不同内容或样式 | [CellBatchIntent](../crates/core/src/tx.rs) → execute_cell_batch_edit | 只声明实际变化的维度。仅改样式用 CellWrite::style，避免写回公式缓存 |
| 粘贴、剪切、填充 | [传递策略](../crates/core/src/transfer.rs) 和对应家族入口 | 声明目标、清源、格式、属性、跨表范围。先完成所有预检再修改 |
| 异步计划 | [PreparedEdit / CommitGuard](../crates/app/src/tx_exec.rs) 及相应后台任务入口 | 提交前复核文档、工作表、坐标和计划依赖。相同显示值可能已换了输入所有者 |
| 批注、列宽、筛选等 | commit_meta_tx 和统一元数据出口 | 队列发送使用 enqueue_collab_sheet_meta。需要即时结果及回滚时使用 send_ordered_sheet_meta |
| 结构变更 | [structural_ops](../crates/app/src/structural_ops.rs) 和 CoordTransform | 保留坐标映射、待发队列顺序及协作冲突处理。多段单元格删除后上移用 [TxIntent::from_delete_band_row_intervals](../crates/core/src/band_delete.rs) 一次提交，不循环执行单次位移。协作房间走 [DeleteBandRowsPatch](../crates/core/src/band_delete_sync.rs) 房间事务（协议第 10 代，`PROTOCOL_GEN_BAND_DELETE`），单个矩形碰到透视表数据源或筛选区时同样改走该补丁；宿主按自己的工作簿复核被删内容摘要、编辑锁和保护后整笔确认，成员重放同一操作。v2.15 及更早的客户端（第 10 代以下）不能与新版同房，入房时提示升级。撤销载荷超过 20 万格时仍可删除，但协作期间不可撤销 |
| 几张表一起改内容或样式 | `prepare_sheet_batches` → `commit_sheet_batches`，范例为[两表核对](../crates/app/src/wps_data_tools/reconcile.rs) | 每张表一个 `CellBatchIntent`，不能重复。先对所有表做完保护和协作锁检查，任何一张不通过就不写。整批只占一个撤销步骤。不支持富文本和列宽 |
| 一次新增多张工作表 | `SheetTabIntent::AppendMany` → execute_local_tx，范例为[拆分工作表](../crates/app/src/wps_data_tools/split.rs) | 在工作线程生成好整批 `Sheet`，提交前用 `settle_sheets` 按最新状态换算样式并避开同名表。整批只占一个撤销步骤。协作房间自动转为一笔事务，单次上限 256 张表、20 万单元格，超出时在发送前说明 |
| 批量管理工作表结构与标签色 | `SheetTabIntent::{DeleteMany, DuplicateMany, Replace}` / `SheetTabPatch::prepare_ops` → `execute_local_tx`；多表标签色走 `commit_batch_tab_colors`，范例为[批量管理工作表](../crates/app/src/wps_data_tools/manage.rs) | 批量删除/隐藏前必须保证至少保留一张可见工作表；离线全部单步撤销重做，协作房间按原子 `SheetTabPatch` 或 Gen-6 `TabColor` 同步，且受工作簿结构保护统一约束 |

显示可读取计算结果。复制输入、生成历史和发送编辑应使用 `authored_input` 或 `input_state`。通过公共执行层处理保护、租约、历史、版本、重算及协作。业务代码不取得 `&mut Workbook`、`&mut Sheet`、`&mut UndoStack` 或 `&mut Net`。如果新功能需要额外能力，先为公共层设计一项有明确写入范围和回放语义的能力。

### 复制、位移和数组公式

| 真实入口 | 提交前核对 | 成功与拒绝的验收 |
|---|---|---|
| 格内编辑、编辑栏、富文本窗口、按值替换 | 区分原始输入、打开时的文字和主动替换。按值替换确认的常量即使以等号开头也保留为文本。 | 未改动直接确定不增加历史，不触及同组其他表。只改格式保留数值精度、公式及并发字符格式。 |
| 固定数组输入、模拟运算表、区域命令 | 通过 `partially_covers_legacy_array` 和 [区域覆盖](../crates/core/src/transfer/coverage.rs) 核对实际输出区。新增登记用 `ArrayEdit::plan_registration` 复用覆盖计划。复核工作表保护、对象权限和协作锁。 | 部分覆盖保留原组及编辑状态。完整覆盖可以同时替换多个锚点。手动计算时，撤销只恢复这次变化的组和计算结果。 |
| 剪贴板、插入已复制行列、拖动、筛选导出 | 用 [传递计划](../crates/core/src/transfer.rs) 在复制时记录输入、生成结果及物理来源。显式常规和无单格覆盖是两种状态。只复制值时保留每个字段的边界。 | 完整组在目标登记一次。筛选、乱序、截断后只保留投影允许的结果。跨表剪切先核对两端及来源归属，拒绝时两端都不写。 |
| 局部插删、排序、分段删除、分表与工资条 | 复用位移或房间事务，同步移动原生单元格图片的绑定。跨文件生成副本通过 [目标文件中的图像映射](../crates/core/src/xlsx_native_projection.rs) 查找图片。 | 校验图片字节与金额、图片与姓名的对应关系。只有图号或相同的错误占位值不能证明图片相同。中途保存后再撤销也须复查文件。 |

当前协议为第 14 代，最低支持第 13 代，代际定义和能力判断见 [sync.rs](../crates/core/src/sync.rs)。普通位移保留上一代兼容路径。涉及原生图片、手动计算结果或需要带外声明的操作由 `supports_native_shift()` 判断。主持人基于实际工作簿复核，并在排序提交前再检查成员能力。访客收到缺少必要信息的旧版位移时保留本地内容并提示升级。委托保存必须覆盖此前的修改和本次实际接收的变更。重新复制图片还要确认原件与当前保存回执连续，单次重新定位到同名文件不提供这项证明。

## 从命令走到界面

1. 在 [selection_edit.rs](../crates/app/src/selection_edit.rs) 定义命令、标签和参数。大写命令只需要将 `str::to_uppercase` 传给 `host.transform_plain_text`。新增类似命令时无需复制遍历、锁检查和提交逻辑。
2. [tx_exec.rs](../crates/app/src/tx_exec.rs) 是宿主适配器。它稀疏扫描已存储单元格，按坐标去重，跳过自动筛选隐藏行，包含手动隐藏行。内容变换只改直接输入的常量。格式变换可改数值公式与数值溢出结果的显示，保留实际输入。多选区作为一次操作提交。
3. 在 [功能区资源](../crates/app/assets/ribbon/customUI.xml) 和 [动作分发](../crates/app/src/ribbon/actions.rs) 注册同一个命令名。需要参数时，参考[参数窗口](../crates/app/src/app_dialogs/data.rs)捕获工作表和选区，确认时重新校验。取消、切表、插行或目标失效不能写入旧坐标。新增带文字的小按钮时，同时看窄窗效果：最短标签登记在 [`narrow_label`](../crates/app/src/ribbon/ui.rs)，放不下的组整组收起，不能只剩图标（`narrow_ribbon_keeps_text_on_every_visible_labelled_button`）。
4. 在 [行为契约](../crates/app/src/edit_contract_tests.rs) 的 `CASES` 登记真实调用、输入、预期值和目标格式。预期值独立给出。至少加入一条从功能区触发的测试，并为新类型补充特殊边界。把必跑测试逐项登记到[数据完整性脚本](../scripts/test-data-integrity.ps1)，名称缺失或只匹配到零项都应失败。

### 按键和命令交接

一次按键以触发该命令的按下事件为准。在 `key_dispatch` 里读取该次事件的修饰键。按下普通 Enter 再按 Ctrl+S，只提交当前格并保存。真正的 Ctrl+Enter 才执行选区填充。提示键只取走命中的按键和它产生的字符，松手后重新输入同一字母仍是一次新输入。

在格内或编辑栏里，`edit_input` 和 `frame_pipeline` 先把按键前的编辑交给原来的输入框，保留光标、中文组字和富文本。命令等待编辑器处理纠错时，再次核对文档、工作表、输入位置和视口。后续字符由实际接手的编辑器处理。取引用后仍在原公式里，跨格连续录入则会新建下一格的草稿。

点击命令需要先结束编辑时，调用 `finish_edit_for_sheet_command`。还依赖当前选区的操作使用 `finish_edit_for_selection_command`。延后执行的菜单保留打开时的目标，提交前复核。目标不明、组字未完成或验证待确认时，保留草稿和原坐标。跨表公式已回到起点时，停下原表上的后续命令。

新接入的命令至少核对单独触发、同帧连续操作、拒绝和保存重开。可复用 [整窗输入回归](../crates/app/src/perf_typing_input_tests.rs) 和 [命令目标回归](../crates/app/src/command_target_tests.rs)，将用例全名登记到 [完整性清单目录](../scripts/integrity-manifests)。

### 展开前的容量检查

可见区域粘贴、网页合并格和透视报表在生成矩形或矩阵之前检查展开规模。复用 `sheetcore::capacity::checked_total(used, count, per_item, limit)`。`used`、`count × per_item` 和 `limit` 须使用相同单位，恰好到上限允许执行，加乘溢出或超过上限就停止。稀疏路径仍按实际工作量计算。网页表格中完全被跨行合并占住的空行仍占一行。

透视表先校验工作表剩余行列，再按单张报表的 128 MiB 布局预算核算稠密格值、行容器、标题和补空项的额外开销。源记录、文本和进程总内存另计。调用方先检查 `ComputedPivot::check_capacity()` 再读取结果。超限时显示原因，保留上次可用的报表及其数据源，不能提交一张空表。联动计数使用临时起点，失败时提示用户并保留勾选。

修改定义还在计算时，普通保存等待回执，成员另存并加入、已延后的副本写入及显示明细要求用户稍后重试。另一报表的历史、同步补丁和摘要必须使用同一份已提交定义。撤销只作用于用户请求时对应的历史记录。切换工作簿后，失败通知和联动进度应回到原工作簿。

备份预览只读取窗口内需要的共享文本。工作表和共享文本都沿用正式打开的 XML 命名空间规则，找不到可用的快速预览时交由常规读取器处理。新增入口的反例与对照登记在 [机制 20 回归清单](../scripts/integrity-manifests/m1-20-pilot.txt)。

## 产品验收

在“数据”选项卡的“表格工具”菜单选择下列命令。输入的工作表可以同时包含文本、常量、公式和动态数组。

| 操作 | 验收要点 |
|---|---|
| 迷你图（插入 → 迷你图、编辑迷你图） | 「数据范围」可跨表，「位置范围」限原表且最多 4096 格。两个输入框共用地址拾取，完成仅回填所选字段，取消保留原输入。批量编辑时新拾取的位置行列数须与数据匹配，过期来源不得写入。确认沿用 `spark_commit` 与 `commit_peer_eq_meta`，见[整窗回归](../crates/app/src/command_target_tests/sheet_link_picker.rs) |
| 跨表取数（数据 → 跨表取数） | 选定目标起点，点「拾取」后可切换工作表、点选单格或拖选一个连续区域。拾取最多 50 万格，沿用密集矩形的安全上限。Enter 或「完成拾取」回填含表名的地址，Esc 或「取消」保留手输草稿，两者都返回原表并恢复完整选区。点「确定」才经 `start_sheet_link` 建立可刷新来源。来源被替换、目标失效或写入被拒时不增加历史。见[整窗回归](../crates/app/src/command_target_tests/sheet_link_picker.rs) |
| [对话框及图表设计的区域拾取](dialog-range-picking.md) | 拾取只改当前字段，取消保留草稿，结束时恢复原表与选区。图表设计的源区域由「应用」确认，单系列引用沿用即时编辑和撤销。切换工作簿须丢弃未完成的拾取和预览。见[整窗回归](../crates/app/src/command_target_tests/sheet_link_picker/fields.rs)与[图表回归](../crates/app/src/chart_ui/range_picker_tests.rs) |
| 文本转为大写或小写 | 普通文本按 Unicode 转换。保留富文本、源字符数据、公式和数值。字符扩展超过 32,767 个 UTF-16 码元时整批拒绝 |
| 选中数值乘以或除以 | 只处理数值常量。日期和百分比也是数值，按底层数值换算。除零、非有限参数或结果溢出时不提交任何格 |
| 设置小数位和千分位 | 支持 0 到 15 位小数和可选千分位。设置普通数字显示格式会替换原日期、百分比等数字格式，原值和其他样式保持不变 |
| 按列拆分（数据 → 多表与重组） | 前几行为空、有大标题或多级表头时，列名仍取真正的表头。可手动改表头行。预览组数与实际输出一致，取消勾选的组不输出。末尾的合计行和下方的落款默认带进每份，合计公式按删行规则收缩到本组，手填的合计数改为本组求和，算不出本组值的格子留空。源表不变。本工作簿结果一次撤销全部移除。导出时不覆盖已有文件夹，停止后不留半成品 |
| 查找录入（数据 → 多表与重组） | 按最多三列关键字从另一张表取数，写入的是结果，不是公式。文本型与数值型编号互认，`001` 不等于 1，16 位以上的数值不和文本比。同一关键字查到多条不同记录时默认不填。默认只填空白格，选择覆盖时公式仍保留。末尾合计、落款和筛选隐藏行不参与。目标没有数字格式时带上来源的，新增列同时带上表头和列宽。预览格数与实际写入一致，预览后数据有变化则不写入。整次录入一次撤销。经 `execute_sheet_paste_edit` 提交，实现见[查找录入](../crates/app/src/wps_data_tools/lookup.rs) |
| 批量处理文本（数据 → 清洗与整理） | 给选区里的文字加头加尾、按位置截取或删除、按字符类型筛、清理换行和空格，先预览再写入。只处理直接输入的普通文本。公式、日期、部分文字带单独格式的格子和筛选隐藏行不动，并列出各有多少格。数值默认不处理，勾选后按显示的样子处理，结果是文本，显示不全的长数字仍跳过。`001` 处理后仍是文本。数字中间的小数点和最前面的负号跟着数字走。结果为空时清空内容、保留样式，任一格超过 32,767 个 UTF-16 码元时整批拒绝。预览后选项、选区或数据有变化则不写入。整批一次撤销，没有变化时不产生历史。规则在 [text_batch](../crates/core/src/text_batch.rs)，经 `execute_cell_batch_edit` 提交 |
| 两表核对（数据 → 多表与重组） | 按最多三列关键字把两张表逐行配对，匹配规则与查找录入相同。列出内容不同、只在一张表里、匹配列重复和匹配列为空的记录，重复的不参与比较，也不影响其余记录。数值相差不超过允许误差算一致，日期必须相同，错误值一律列出。写成文本的金额按数值比，`001` 不转换。末尾合计和落款不参与，筛选隐藏的行照常核对。可以生成结果表、在两张原表上标色，或两样都要。标色只改底色，两张表合为一步撤销，结果表是另一步。再次核对时清掉不再适用的旧标色，用户自己的底色不动。预览后数据有变化则不写入。标色经 `prepare_sheet_batches` 和 `commit_sheet_batches` 提交，先确认两张表都能改再动手。房间里先发标色、再加结果表，因为等主持人核对加表期间有新编辑会作废。右表可以来自另一个文件，见下一行。实现见[两表核对](../crates/app/src/wps_data_tools/reconcile.rs) |
| 从另一个文件取数（查找录入的数据源、两表核对的右表） | 支持 xlsx、xlsm、xls、xlsb、csv、tsv，后台读取，不把那个文件的工作表带进当前工作簿，也不改动那个文件。没算完的公式先算好，两边日期起点不同时按同一天换算，文本文件里有 `001` 这类编号的列整列按文本读。已经在别的标签里打开时用打开着的内容，没保存的改动也算。有打开密码的文件会先问密码，输错可以重输，取消就不读。同一个标签里问过的密码会记住，关闭标签后忘掉。用的是读取时的内容，点“重新读取”取最新，并保留选好的表和列。两表核对只给当前工作簿的左表标色。读取失败时原来的选择不变。规则在 [other_book](../crates/core/src/other_book.rs)，选文件在 [pair](../crates/app/src/wps_data_tools/pair.rs) |
| 导入与导出 CSV、TSV | 用逗号、制表符或分号导出的文件必须能被 CELLAN 自动识别并原样读回，回归见 [往返用例](../crates/core/src/csv/export_roundtrip_cases.rs)。为此，字段含这三种分隔符中的任何一个都加引号。竖线不参与自动识别，多列表格用它导出时只给含竖线、引号或换行的字段加引号，金额里的逗号不受影响。只有一列时按自动识别的要求加引号，空行和纯空白行也写成带引号的字段。导入仍跳过没有引号的空行。预览后确认导入时，内容还在内存里就直接用，已释放的要重新读取并核对摘要，文件变了就整次拒绝，让用户重新预览。 |
| 打开密码 | 设置、修改和取消都在“文件 → 信息”，取消前要确认，保存后生效。Office 的默认密码 `VelvetSweatshop` 等于没设，打开时不问，也不让用户拿来设。读取别的加密文件一律经 `sheetcore::other_book::load_workbook` 和 [file_password](../crates/app/src/file_password.rs) 询问，不另写密码框。打不开的原因用 `OpenDenied` 区分，不比对提示文字：只有 `WrongPassword` 才重新要密码，文件损坏和受权限管理的文件直接说明。主持人的原文件有密码时，受邀者另存前要先选加密或不加密。密码本身不发给对方 |
| 合并多表（数据 → 多表与重组） | 支持四种模式：按表头名称纵向合并、按列位置纵向合并、按表头合并并分类汇总（求和/计数/平均/最大/最小，文本与数值编号按查找录入规则互认并保留前导零）、多工作簿合为多工作表。来源覆盖当前工作簿、多文件（xlsx/xlsm/xls/xlsb/csv/tsv，复用已开标签未保存快照）及整文件夹扫描（上限 500 文件，自动跳过 `~$` 与 `.~CELLAN` 临时文件并报告损坏文件告警）。支持多行大标题自动识别与手动表头行、跳过合计/小计与隐藏行、可选来源列与行去重、1900/1904 日期换算、样式与单元格图片保留。后台预览与执行均可取消，落回本簿经 `SheetTabIntent::AppendMany` 单步撤销，或输出至新工作簿。规则在 [merge_tables](../crates/core/src/merge_tables.rs)，界面见 [merge](../crates/app/src/wps_data_tools/merge.rs) |
| 批量管理工作表（数据 → 工作表管理） | 统一列出可见、隐藏与深度隐藏工作表并提供搜索和快捷勾选。支持五大模式：批量重命名（前缀/后缀/编号/查找替换/按单元格显示文本命名并自动清洗非法字符与 31 字截断）、批量结构与状态（复制/删除/隐藏/取消隐藏/标签颜色，严格确保至少保留一张可见工作表）、工作表排序（中文拼音升降序、按标签颜色分组、反转顺序）、按工作表拆分导出独立 `.xlsx` 文件（后台进度与停止取消、跨表公式自动定格为值或整表转数值快照、不覆盖已有目录且取消不留半成品）、生成或原地更新超链接目录。工作簿结构保护时整批零副作用拒绝，离线全部单步撤销，协作房间原子同步。规则在 [sheet_manage](../crates/core/src/sheet_manage.rs)，界面见 [manage](../crates/app/src/wps_data_tools/manage.rs) |
| 生成工资条（数据 → 多表与重组） | 自动识别单行及 1–3 行多级合并表头、大标题横幅与底部合计/落款行，支持手动调整表头起止行、列隐私筛选、每条记录上方重复完整表头（含合并与样式）、0–5 行分隔空行与虚线裁剪线、每 N 条自动插入横向分页符并继承页面设置，以及纯数值快照或同行公式相对平移。支持输出至本工作簿新表（单步撤销且协作安全）、新工作簿，或按姓名/工号列拆分为每人独立 `.xlsx` 文件（后台可取消、不覆盖已有文件）。超 1,048,576 行上限时提前报错。规则在 [payslip](../crates/core/src/payslip.rs)，界面见 [payslip](../crates/app/src/wps_data_tools/payslip.rs) |
| 行列与空值处理（数据 → 清洗与整理） | 三模式后台预览工具：批量填充空单元格（向下/向上/向右/向左取邻近非空值或固定值，自动裁剪整列选区、跳过筛选隐藏行/合并从属格/数组溢出尾格与已有公式、可选同步数字格式，经 `execute_cell_batch_edit`/`execute_sheet_paste_edit` 单步撤销）；高级批量插行（按每 N 行或列值变化分组插 M 行，离线经 `TxIntent::from_multi_insert_with_inserted_borders` 单步撤销并拒绝切裂纵向合并或越界，协作多点安全拒绝）；按条件批量删行（整行空/指定列空/文本匹配/为 0/错误值/筛选隐藏行及反向删除，合并区间后经 `execute_delete_row_intervals` 离线与协作统一单步提交）。预览后数据、选区或保护状态变更则不写入。规则在 [row_col_clean](../crates/core/src/row_col_clean.rs)，界面见 [clean](../crates/app/src/wps_data_tools/clean.rs) |
| 二维/一维表互转（数据 → 多表与重组） | 支持双向重构并后台预览：二维转一维（逆透视）自动推荐标识列并排除末尾合计列，支持自定义属性/数值列名、跳过空白/0/合计/隐藏行、保留日期与数字格式及单元格图片，超 1,048,576 行时提前拒绝；一维转二维（交叉表展开）支持 1–3 列行标签、1 列列标题（出现顺序或自然排序）及 8 种聚合（求和/计数/非空计数/平均/最大/最小/去重文本拼接/取首条）、空值填 0、自动生成 `=SUM(...)` 行列合计并拦截 >2,000 列爆炸。支持输出至本工作簿新表（`AppendMany` 单步撤销、协作安全）或新工作簿。规则在 [table_reshape](../crates/core/src/table_reshape.rs)，界面见 [reshape](../crates/app/src/wps_data_tools/reshape.rs) |

验收成功路径时比较编辑前、编辑后、撤销、重做、保存重开和真实 TCP 对端。拒绝与无变化路径应保留重做分支，不新增历史、不改工作簿、不推进版本或协作时钟。分别验证锁定、允许格式、协作租约、数组/透视表和多选重叠。涉及分块或算法切换时覆盖阈值前一项、阈值本身和后一项。

### 格内预判输入

在“港口”列已有 `Conakry` 和 `Conakry-Guinea` 时，隔几行输入 `c`，格旁会列出候选。单击可填入本格，也可按 ↑/↓ 选中，再按 Enter 向下或 Tab 向右提交。出现多个匹配时直接回车会保留手输内容。只有一个前缀匹配时，沿用格内灰字补全。第一次 Esc 收起列表，下一次 Esc 取消编辑。开关在“文件 → 选项 → 常规与主题 → 编辑与浏览”。

候选取自同一工作表、同一列上下各 2,048 行内的可见文本常量。匹配忽略大小写，同文去重，按完整匹配、前缀、词首、片段分级，同级按出现次数、距离排序，最多显示 8 项。单个 ASCII 字符匹配前缀或词首。超过 384 字节的长文本、公式及溢出结果跳过。中文输入法上屏后再显示匹配。候选只保留在本次编辑中。

单击或键盘接受均复用单格 `commit_edit`。候选浏览不生成历史。提交复核保护和协作锁，数据验证失败保留草稿。选中已有文本编号会保留前导零和原文，保存重开、撤销、重做和协作回放遵循普通单格编辑。回归见[交互测试](../crates/app/src/cell_prediction/tests.rs)与[提交测试](../crates/app/src/cell_prediction/commit_tests.rs)。

## AI 侧栏执行、审批和恢复

这些规则适用于现有的工作簿工具、兼容工具和沙箱桥接。单元格仍走 `CellBatchIntent` 和 `WorkbookTx::execute_cell_batches`。其他操作继续使用原有权限、锁、事务和协作回执。

- **目标与预览**。工具参数经校验后生成有序补丁。单元格地址与数字坐标冲突时整笔拒绝。先切表再写入，后续省略的表名按操作顺序确定。新建或改名后的其他操作须分开提交。审批摘要由宿主生成，多项预览可逐项查看、定位。预览时记录的工作簿版本、工作表身份和读取来源在提交时必须仍然有效。
- **授权与中止**。自动模式下，单格授权不能覆盖跨表、不同类别或单次覆盖至少 50 个已有值的操作。普通 Python 暂存写入按原表非空单元格去重计数。有写权限的分片脚本须在首批提交前确认，后续分片只接受上次提交回执中的版本。改成更严格的模式立即约束尚未提交的操作。停止后，排队中的写入失效，已经提交的撤销记录保留，已交给主持人的操作继续核对回执。取消或放宽工作表保护在任何模式下都先询问，包括“跳过确认”，由预览的 `lifts_sheet_protection` 标明。请求没有点名却会被覆盖的内容（联动下拉的辅助区、超链接文字等）计入预览的覆盖数。
- **复用原生命令**。排序和删除重复行由 `ai_reorder.rs` 转成功能区使用的 `data_reorder::Operation`，整行移动、重算筛选，房间内按一笔事务提交。超级表的列标题同时是公式和文件里的列名，AI 写入前用 `ensure_table_headers_kept` 检查，改名走 `table` 操作的 `rename_column`。定义名称和条件格式的公式先经 `formula_refs.rs` 检查。同义参数互相矛盾时拒绝执行，`spec` 内外的同名字段由 `nested_spec` 合并核对。
- **字段与默认值**。模型常用空字符串填充不用的字段，样式解析一律视为未给，清除须写 `default`、`auto`、`none` 或 null（`fill_hex` 的空值仍为清除填充）。不认识的格式键、缺少的 `action` 直接报错。更新透视表字段时，保留下来的字段沿用原筛选、排序、标题和数字格式，请求未提到却会被移除的筛选写进预览。图表改类型与界面共用 `chart_ui::set_chart_kind`，图型不支持的趋势线和参考线按 `chart_control_capabilities` 拒绝。
- **预览先行检查**。合并、分列和填充在预览时就执行 `ai_check_sheet_paste`，会被拒绝的操作不再请求确认。房间内有未确认的编辑时同样先拒绝。表格操作用 `table_effects` 列出将改写的标题和汇总格。用户查看其他工作表、或本轮移动隐藏其他工作表时，未写表名的后续操作仍指向本轮的工作表。
- **失败与恢复**。同一轮重试沿用提问时的视图和读取记录。来源变化后必须重新读取，模型收到新读数后才能重新生成写入。同一响应中和重新读取一起给出的旧写入会被拒绝。未变化的独立区域可继续使用。搜索、概览等不能按范围核验的查询需在版本变化后重查。保留至多 64 项详细来源，淘汰后如版本不一致需重新发起任务。恢复历史对话可继续使用已保存的消息和完整压缩窗口，旧撤销编号和旧授权一律失效。历史不完整时显示提示。
- **模型与性能**。原生模式仅调度结构化工具调用。文本兼容模式只接受独立的协议消息。Responses 消息阶段与请求结束原因分开保存。评测记录实际请求次数、字节和用量完整性。增量缓存测试逐轮与完整请求比对，报告 1、16、64 轮的准备时间、序列化时间、请求字节和测试进程峰值工作集。时间不作为固定门槛。

入口回归见[端到端执行测试](../crates/app/src/ai_agent/execution_contract_tests.rs)，模型评测见[请求计量测试](../crates/app/src/ai_agent/model_eval.rs)，缓存与压缩见[上下文回归](../crates/app/src/ai_runtime/context.rs)。新增用例须同步登记[数据完整性清单](../scripts/test-data-integrity.ps1)。

## AI 对话中的 Python 执行契约

- 在 AI 侧栏发起任务后，未指定工作表的读写绑定提问时的工作表身份。确认期间切换标签不改变目标。脚本显式切表或创建并激活工作表成功后才更新目标。
- 同一任务的多次调用可以复用变量。再次写入前核对读过的区域，以及脚本查询过的工作表列表。脚本执行期间工作簿版本变化会取消提交。脚本失败或提交被拒后回退本次变量修改，已成功新建的导出文件保留在原消息。收到 `session_reset` 时需重新初始化。
- 内嵌图片沿用单元格内容与样式预检。由 `CellBatchIntent` → `WorkbookTx::execute_cell_batches` 统一生成历史，撤销和重做一起核对公式、样式与图片资源。协作中的房主通过 `ConditionalPastePatch` 提交，收到成功回执才登记撤销记录。跨表内嵌、行高变更、浮动图片和工作表结构变更应拆开提交，无法表达的组合整次拒绝。
- 浮动图片与单元格图片互转统一走 `cell_images/float_embed.rs`。裁剪、旋转、翻转、大小和裁剪前的原图由 `sheetcore::picture_origin` 记在图片文件内，把图片取出工作簿（导出、另存、交给 AI）前须调用 `picture_origin::strip`。协作中转为浮动图片并清空原格由 `CanvasObjectsPatch::prepare_float_cell_pictures` 一次提交，能力由 `cell_float_version` 协商，房间内有旧客户端时改用保留原格的提取。
- 协作中新建、重命名工作表时，AI 侧栏的 `manage_sheet` 与 `run_python` 都需要通过原有结构权限和锁检查。主持人确认且本机按事务号应用后才返回成功、绑定目标表并登记本轮撤销。删除和复制工作表在房间内不留撤销记录，由 `confirm_ai_room_sheet_without_undo` 按事务号确认，预览和回执都要说明不能撤销。等待期间停止生成仍会核对在途回执。主持人拒绝时恢复脚本变量并跳过同批后续操作。断线或换会话导致结果无法核实时，先核对工作簿，避免重复提交。同步脚本入口不提交需要等待回执的编辑。
- 一个脚本最多插入 500 张、处理后共 128 MiB 的图片。重复插入逐次计入额度。目录超过 5,000 项时使用 `list_files_page`，保持筛选条件不变，按 `next_offset` 续查。分页期间若目录内容变化，重新从第一页核对。

回归见 [Python 任务与回执测试](../crates/app/src/ai_agent/python_run_tests.rs)、[批量图片与 TCP 协作测试](../crates/app/src/ai_sandbox/host_ops/image_batch_tests.rs)及[数据完整性清单](../scripts/test-data-integrity.ps1)。

### 长任务、恢复与结果核对

1. 对大量图片先在 Python 中保存原始清单，执行 `plan_image_batches(paths, batch_size=100, max_dim_px=1200)`。每批的 `start` 含起点、`end` 不含终点。支持一个目录分页的 5,000 项，按张数和处理后字节预算分组。需转码的图片按像素估算，真正插入时再校验编码结果。
2. 同一脚本按独立区间执行时，给一次 `run_python` 调用传入 `slice`。由程序记录本次已完成的区间和提交回执。单独发起的新调用从头执行，不能靠手工指定批号防止重复写入。
3. 失败后先看 `slice_report`、错误信息和导出记录，逐项核对来源、工作簿与文件。附件清单改变、会话重置或前一次结果不确定时，只在核实缺项后为剩余工作发起新请求。
4. 本批最后一次读文件或插图后使用 `verify_files(paths, kind='reads')` 或 `verify_files(paths, kind='images')`。前者按成功读取的唯一文件核对，后者按最终有效的插图次数核对。核对后再次变更对应集合会标记过期。工作簿提交后调用只读的 `verify_workbook_result`，同时检查 `compared` 和 `matched`。若未提供预期，只能报告统计或基础检查结果。
5. 区域核对上限为 100,000 行且最多 1,000,000 格。`expected_rows` 按非空行统计，`header=true` 排除第一行。浮图以左上锚点归属行，延迟加载的图片只检查部件引用。金额使用十进制定点累加，合计后四舍五入到分。单项和合计绝对值须小于 10 的 13 次方，错误、日期和缺失金额均报告差异。
6. 完成日志展示本任务模型等待、Python、宿主调用、工作簿提交、重算的累计毫秒数。Python 包括进程启动和通信，已扣除直接宿主调用时间。重算包含等待后台结果的时间。确认等待和协作往返另行发生，分项之和不代表任务总时长。

### 本次调用内的分片执行与失败核对

AI 侧栏为同一段脚本分派独立区间，沿用 Python 沙箱、工作簿保护、提交回执和整轮撤销。每批应能从来源和区间确定目标，避免依赖上一批留下的 Python 变量。

下面的调用在当前表 A 列写入 1 至 1,000。是否需要确认取决于执行模式和操作权限。程序注入从零开始的 `batch_start` 和 `batch_end`，区间包含起点，不含终点。

```json
{
  "name": "run_python",
  "arguments": {
    "summary": "在 A1 至 A1000 写入顺序号",
    "slice": {"mode":"workbook","unit":"rows","total":1000,"batch_size":100},
    "code": "for i in range(batch_start, batch_end):\n    wb_set_cell(i + 1, 1, i + 1)"
  }
}
```

- `mode=workbook` 不提供输出目录。禁止切表、新建或重命名工作表。`mode=export` 每批须在独立的输出目录中新建文件，不提交工作簿更改。导出目录不能位于授权输入目录内。
- 执行区间数只表示脚本完成的范围。用 `verify_files` 核对已读文件或插图，用 `verify_workbook_result` 核对工作簿。导出结果另查回执，重开输出文件核对内容。
- `total` 为 1 至 1,000,000，`batch_size` 为 1 至 10,000。可用 `bytes_per_item` 提供单项预估字节数。遇到内存或耗时压力时，只有确认本次尝试没有提交或导出副作用，且还有重试额度，程序才可在同一位置缩批重试。
- 模型收到一次汇总，批次之间不另发模型请求。失败时查看 `next_start` 和 `check_partial_effects`。一批的脚本在导出后失败时，文件可能已经写出。
- **当前正式版本不支持重启后续跑分片。** 重开对话可以恢复历史，不能从对话推定哪些修改已经保存。先检查原簿和导出文件，再决定下一次操作。
- 普通回归运行小样本。全量离线基准使用 `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\bench-agent-business.ps1 -Repeat 3`，可追加 `-DebugBuild` 快速复测。脚本在隔离目录生成 1,000 张图片、100 份表格、10 万行清洗和 1 万行分部门导出样本，每个场景独立运行并重开核对。JSON 报告分别列出宿主工作集峰值、子进程提交内存峰值、耗时、调用次数与正确率。固定脚本不经过在线模型和 UI，调试结果与发布构建分开比较。

### Monty 适配、只读编号匹配与执行前预检

- Monty 系列依赖使用官方包。构建从工作区锁文件读取实际版本。解释器初始化、编译、热会话快照与回滚、对象转换和非稳定节点接口集中在 `ai_sandbox/runtime`。进程控制和宿主文件授权继续由 `ai_sandbox` 管理。
- 首次需要运行时说明时，用固定样例在无宿主回调的独立解释器里检测语法、模块和内置函数，结果在本进程内复用。模型收到当前版本的实测清单，用户可在工具日志查看版本和预检耗时。模块能导入只说明该次导入成功。未测试项保留为未知。
- `run_python` 的预检检查脚本与参数，不执行用户代码，也不创建导出目录。预检失败不进入确认或提交，按回执修正后另行提交。
- 静态检查侧重明确的参数错误、宿主函数名、行列边界、A1 区域、输入文件、目标表以及字面量批次大小。条件分支、运行时拼接的路径、动态参数和变量重绑定仍由执行时检查。预检成功不保证业务结果正确。写入仍须经过现有执行模式的审批、工作簿保护、事务和回执。文件在预检后也可能发生变化。
- 图片匹配、汇总、拆分、查重、跨表关联、金额核对和清洗按请求获得对应的工具建议。建议不赋予写入权限。`match_keys(keys, candidates)` 只建立 Rust 索引，不修改工作簿。两侧各最多 50,000 项，使用字符串、精确整数或 `None`，文本仅去首尾空白，保留前导零和大小写。只有两侧各出现一次才返回零基来源下标。例如 `match_keys(['01','1','2'], ['2','2','01'])` 的 `indices` 为 `[2,None,None]`，`missing` 为 `[1]`，`ambiguous` 为 `[2]`。重复目标、重复来源、空白项另行报告，不自动猜配。

### 附件表格预览与续读

`read_table(virtual_path, sheet=None, max_rows=5000, max_cols=100, offset=0, col_offset=0)` 读取授权文件的一页。两个偏移从 0 开始，以首个预览窗口为基准。`start_row`、`start_col` 从 1 开始，标识本页在原表中的位置。每次续读沿用相同来源、工作表和行列上限。

先按 `next_offset` 读取当前列段的下一页。它为空而 `next_col_offset` 有值时，令 `offset=0` 并把后者传给 `col_offset`。两者都为空才结束。`truncated` 表示单页只覆盖部分内容，末页也可能为真。跨列段要按原坐标拼接，不能把各段行数累加。若来源有变化，丢弃先前的分页结果并重新核对。

每页按矩阵槽位和序列化后的字节取完整行。单行过大时缩小列宽并从第一页重读，单格过大时拆分源文件。整表分析保持既有限额，读取过一页不能作为全表已经核验的依据。

### Agent 表格识别、字段对应与逐笔对账

在 AI 侧栏中附加来源，说明目标表、编号和金额口径。例如“按订单编号逐笔核对当前销售明细与回款表，区分币种，列出缺失、重复和金额不符的原始行号，只核对不改表”。模型可在一次 `run_python` 内调用只读宿主函数，用户仍按原执行模式确认脚本。

```python
analyze_tables(
    {"sheet": "销售明细", "range": "B4:G300", "header_row": 4,
     "key_col": "B", "amount_col": "F", "currency_col": "G"},
    {"path": "/input/回款.xlsx", "sheet": "回款", "header_row": 2,
     "key_col": "C", "amount_col": "D", "currency_col": "E"},
    reconcile=True, limit=8,
)
```

- 单个来源识别表头和明细。两个来源同时返回字段对应。只有 `reconcile=True` 才做逐笔核对。每侧必须指定当前表的 `range`（A1 区域或 `used`）或授权附件的虚拟 `path`。工作表名可省略，分别使用执行目标表和附件首表。文本附件不接受工作表名。当前表每个区域最多 5 万格，附件每表最多 5 万行、500 列、50 万格。不会用截断的样本代表全表。
- 表头自动探测检查范围开头的 32 行。两级表头按标签和空白位置推断，复杂布局可指定 `header_row` 和 `header_depth`（1 或 2）。行列均为原表从 1 开始的绝对坐标。CSV 保留空记录，引号内换行属于同一条记录。报告分别列出识别出的合计行和重复表头。明细核对不验证被排除的合计公式。
- `alignment` 列出唯一对应的列、依据和未匹配或歧义的列，样本超限时标记截断。编号、金额和币种列可以成对明确指定。自动推断要求两侧角色均唯一且列名可对应。编号去首尾空白，保留大小写和文本前导零。两侧均无币种字段时，只能在已确认同币种的前提下解读 `unspecified` 汇总。需要换算单位、转换汇率或多笔合并时应先明确业务规则。
- `status=needs_review` 时看 `reason`，核实来源或列号后重试。只在 `compared=true` 时读取 `matched`。对账差额为左侧减右侧，单位为分。`issue_counts` 按问题计数，同一行可有多项异常。`examples` 返回原行号，用 `limit` 控制 1 至 20 项。每种币种的合计包含所有有效明细金额，包含重复和单边记录。金额或币种无效时 `totals_complete=false`，不可据此确认总额。
- 工作簿待重算、未完整加载或本脚本已有待提交内容修改时先完成提交和重算。外部文件对账列含公式缓存时先核实计算结果。脚本输出过长、吞掉异常或只返回其他值时，另有 `business_check` 保存检查次数、异常数、待确认次数和首条差异。单次分片调用（`slice`）只累计已完成切片，当前正式版本不支持跨重启恢复分片进度。核对后又在脚本内改表的回执会标记 `stale`，应重新核对。
- 本功能复用 `WorkbookBridge` 的工作簿读取记录、既有附件挂载和文件读取回执，无新增编辑入口。真实工作流测试使用本地模拟模型和独立沙箱进程。测试中一轮工具调用完成两份来源的结构分析与逐笔核对，实际模型请求数取决于任务和模型选择。

### 多文件汇总、核销与报告交付

在 AI 侧栏附加文件或目录。需要 Excel 时再选择导出目录。工具在 `run_python` 内调用，沿用原有确认、取消、授权挂载、工作簿快照与新文件导出流程。两个函数都不修改当前工作簿，不产生撤销或协作编辑。示例假定两个目录分别存放同一口径的订单与回款，且覆盖全部挂载表格。

```python
reconcile_ledgers(
    {"folder": "/input/订单", "party_col": "B"},
    {"folder": "/input/回款"},
    mode="one_to_many", verify_all=True, report="回款核对.xlsx"
)
```

- 每侧接受来源字典或列表。沿用 `analyze_tables` 的 `range` 或 `path` 及列号，还可用 `folder` 递归读取支持的表格文件。多工作表附件须明确指定 `sheet`，需要多张表时分别列出。目录清单复查通过会设置 `folder_verified`。只有 `verify_all=True` 且所选文件与全部挂载表格清单一致，才会设置 `coverage_verified`。文件覆盖不证明已核对每个工作表。重叠区域、截断、已变化的清单会中止任务。
- 通用合并使用 `combine_tables(sources, report=None, verify_all=False)`，按首表字段与明确的同义字段对应。手动映射时，每份来源都要提供同一组目标字段，如 `columns={"订单号":"C","金额":"A"}`。导出包含汇总明细、来源清单和字段映射。只读预览返回行数和映射样本。
- 核销用 `reconcile_ledgers(left, right, mode="strict", report=None, limit=8, verify_all=False)`。左侧为应收订单或应付单据，右侧为对应的实收或实付流水。默认逐笔匹配，`one_to_many` 允许分次付款，`many_to_one` 允许合并付款，`auto` 同时允许两种。依据共同业务编号和币种分组。异名业务键需逐表明确指定 `key_col`，可用 `party_col` 核实往来方。双方均多笔、往来方冲突、金额无效或正负混杂的组暂缓核销，不自动分摊。
- `issue_count` 按异常组计数。分币种的 `totals_by_currency` 以整数分表示，未收齐和未分配回款按绝对额列示。币种未声明时仅能按同币种假设解读。Excel 按主单位展示，包含核销汇总、未收齐、金额差异、未匹配、异常清单、核销明细、来源清单。不同清单可能包含相同组，通过组号、来源序号和原始行号追溯。
- 单次最多 128 份来源、25 万行、200 万格，每份来源还受单表限制。核销关键列文本最多 32 MiB，合并导出明细和映射文本最多 64 MiB。整份导出最多 20 万格。超限时按完整业务键分区，避免同一组被拆开。
- 仅在明确要求新建报告时传 `report`。工作簿重开并核对表名、单元格和最终写出字节后才会记录 `report_verified`。同名文件不会被覆盖。后续脚本失败仍须检查 `exported_files`，避免重放已交付的文件。
- 任务清单来自原始请求。程序只用宿主返回的 `ledger_check`、`combine_check` 等证据逐项确认范围、字段、核销和交付，不能靠脚本返回值或模型声明补全。来源变化、多个独立任务的回执或最后一个分片批次不能证明全量完成。发现差异仍可完成核对，差异会保留复核提示。额外清洗、去重和分拆规则须另行确认。

### 业务规则与大批核对

- 核对前先看表头及交易类型。应收对应实收，应付对应实付。含税、未税和未声明口径不能混用。显式列号同样要校验。退款、红冲、冲销可能以正数记账，依据不明时先复核，不按正负号自行抵扣。应付报告按付款方向显示余额和差异。
- 合并按来源累积。核销在内存中按 16,384 行分段排序，按业务编号及币种归并，同一键的明细完整处理后才结算分区。`partitions` 记录分区数，`partitioned_rows` 必须与有效明细行数一致。取消或超限时不返回部分成功。大批量预览仍受来源和内存限制，导出上限单独校验。
- 工具失败后查看 `recovery` 中的来源序号和建议。停止尚未执行的同轮后续调用。仅当未交付且映射等错误可修正、模型却提前声称完成时，程序再提醒一次。修正后继续走原有审批。若已交付，保留文件并检查回执，同一任务失败后改名也不能重复交付相同报告。
- 同一对话可说“按刚才的规则再处理这几份”。只从已完成且没有失效的宿主核验记录中提取规则。列号作为提示，重新检查当前来源、表头和金额口径。合并映射仅保留受支持的统一字段。新要求优先，未再次要求导出时只预览。可说“清除规则”，清空对话或切换文档也会清除记录。

### 附件任务与本机业务模板

- 通过 AI 侧栏附加文件或文件夹，明确要求合并或核销。单一附件任务只发送对应的 `combine_tables` 或 `reconcile_ledgers` 工具和 `inspect_sources`，不发送无关的工作簿编辑工具及图片操作说明。用户同时要求修改当前表、清洗、拆分、执行 Python 等操作时保留完整工具集。
- 模型提交结构化来源参数，程序根据已识别的请求固定核销模式、全部来源检查和导出条件。工具参数校验通过后转为一条只含字面量的宿主调用，沿用 `run_python` 的预检、确认、取消和导出核验。参数错误或本轮未提供的操作会退回重新规划，整批不执行。预览不需要导出授权。
- 同一轮的只读请求可复用附件解析、表头和汇总结果。每次重新打开授权文件，核对挂载、参数及文件字节的 SHA-256。目录覆盖还需复查清单。缓存最多 24 项，按保守估算共 16 MiB，批量预读最多 8 MiB。超限仍可正常处理。当前工作簿、导出和历史交付凭据不走预览缓存。
- 核验成功后，在聊天框单独输入 `保存为模板 月度回款`。可用 `列出模板` 查看，用 `使用模板 月度回款 处理所有附件，先预览` 复用，或用 `删除模板 月度回款` 移除。保存、列出和删除都由本机完成，使用模板时重新附加来源并明确是否导出。新要求覆盖旧规则。
- 模板保存在 `%LOCALAPPDATA%\CELLAN\ai-business-templates.json`。每台设备的当前用户最多保存 64 个名称，每个名称 1–32 个字母、汉字、数字、下划线或短横线。同名拒绝覆盖。仅保留业务类型、核销模式、收付及税额口径、往来方要求和支持的合并目标字段，不含旧路径、工作表、历史列号、业务明细、脚本或授权。模板名称由用户自定，避免写入敏感信息。

### Agent 自然语言业务评测

在任务工作树执行以下命令。默认使用本机固定响应回放。`-Suite Core` 覆盖原有的目录合并、含税分次回款、合并付款和指定列重映射。`-Suite Extended` 增加未税应付、同号多币种、往来方冲突和超额付款。默认 `-Suite All` 执行全部八题。通过应用的对话与工具循环执行，重开报告并检查宿主回执、金额、异常和来源。回放的用量数字仅用于校验统计逻辑。

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\evaluate-agent.ps1
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\evaluate-agent.ps1 -Live -UseAppConfig
```

`-BaselineJson <上次的报告路径>` 按相同模式、题号及提示词比较共同题目。新增题目单列。`comparison` 包含逐题和汇总的调用、用量、执行时间等变化。用量缺失时不补零。对照时保持模型和部署条件一致，多次复测后再判断趋势。

显式使用 `-Live -UseAppConfig` 时只读当前 CELLAN 模型设置，沿用所选服务和凭据。每题使用隔离目录，只挂载合成输入，服务可能计费。也可单独指定 `-Live -BaseUrl <地址> -Model <名称>`，按需在调用进程设置 `SC_CELLAN_EVAL_API_KEY`。两种方式互斥。只确认限定的只读工具和目标为 `result.xlsx` 的业务调用，其他脚本停止评测。

`-OutJson` 指定未占用的报告路径，默认输出到 `target`。报告区分 `live` 和 `loopback_replay`，列出成功率、错误率、请求数、耗时及逐题结果。服务不支持流式用量请求时可用 `-NoUsageRequest`，用量缺失记作 `null`。评测不通过时仍保留报告并返回非零退出码。

### 验收 Monty 上游升级

在同一台 Windows 机器上使用相同 Rust 工具链和同一份基准脚本。先在当前干净工作树生成基线，再在仓库内的独立候选工作树准备并提交依赖升级。脚本使用本机缓存和锁定依赖，不下载新版、不修改依赖、不发布应用。报告必须选择新路径。

```powershell
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File .\scripts\verify-monty-upgrade.ps1 -OutJson .\target\monty-before.json
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File .\scripts\verify-monty-upgrade.ps1 -CandidateRoot .\.worktrees\monty-update -BaselineJson .\target\monty-before.json -OutJson .\target\monty-after.json -FailOnRegression
```

升级脚本先从本次构建的客户端核对 18 项回归、1 项运行时能力报告和 4 项业务基准的完整名称及忽略标记，再逐项检查执行结果。分片相关回归覆盖本次执行中按已提交位置缩批重试、导出后失败与文件核对、批次之间重算、一次父回执与撤销、业务技能的预览和导出指引。失败后先核对已提交的修改和已生成的文件。恢复对话历史不会在重启后接着执行未完成的分片。旧测试名单生成的升级基线必须用当前名单重新采集。

默认使用 Release 构建和三轮全量业务样本。快速验证时两边同时传 `-DebugBuild` 和同一 `-Repeat`。`-Development` 仅用于诊断未提交的改动，不能作为正式对比基线。验收核对实际运行版本、能力增减、必跑用例及四类保存重开结果。能力丢失、基线不完整、正确率下降或必要用例缺失都会失败。耗时中位数增加超过 10% 或任一内存峰值增加超过 15% 时默认告警，传入 `-FailOnRegression` 后按失败处理。两类内存峰值的口径不同，不应相加。业务基准不包含模型、预检进程或界面等待，模型轮次和预检流程另有端到端用例。

## 我的模板

用户模板是 `%LOCALAPPDATA%\CELLAN\templates` 里的普通表格文件，`index.json` 只缓存使用时间和缩略图。代码在 `my_templates/`：`store.rs` 负责磁盘读写并只在后台线程调用，`view.rs` 供首页、模板库和「文件 → 新建」共用。

- 从模板新建走 `sheetcore::xlsx::detach_as_new_document`，得到没有路径的副本。任何入口都不能直接打开模板文件。
- 存入时去掉修改记录，保留现有数据和宏，相对外部链接按新位置换算。新建时链接改为绝对路径。
- 带打开密码、整簿签名或读取不完整的文件不收，提示里要写明原因。
- 写入先落到同目录的 `.staging-*` 文件再改名。同名不覆盖，用户确认替换时除外。

## 小组件复用

添加控件前先查 [ui_kit.rs](../crates/app/src/ui_kit.rs) 和 [公共组件目录](../crates/app/src/ui_kit)，再查同类页面的调用。页面提供值、文案、权限和响应动作。外观、命中区、焦点、键盘与辅助功能由组件维护。缺少的尺寸或语义样式在原组件中扩展，并补一条实际交互回归。

| 需求 | 优先使用 | 使用要点 |
| --- | --- | --- |
| 确认、取消、删除 | `footer_ok_cancel`、`footer_split`、`primary_button`、`secondary_button`、`danger_button` | 模态框仅一个默认确认动作。删除、还原、工具栏操作不要接管默认回车。 |
| 紧凑操作、选项、链接 | `compact_button`、`compact_primary_button`、`compact_toggle_button`、`small_action`、`action_chip`、`dialog_chip`、`selectable_item`、`link_button` | 用 `ui.add_enabled_ui` 表达禁用。关闭和清空按钮复用 `close_icon_button`，翻页使用 `nav_button`，状态标签使用 `StatusBadge`。 |
| 输入、搜索、口令 | `text_input`、`password_input`、`singleline_edit_with_id`、`multiline_edit_with_id`、`EditField` | 定制尺寸或富文本仍走同一编辑器。保持焦点 ID 稳定。用 `text_edit_enter_submitted` 确认，查找方向用 `search_enter_backwards`。输入法或剪贴菜单占用键盘时，外层不能误提交或关闭。 |
| 地址输入与确认拾取 | [`ui_kit::pick_input`、`pick_sheet_input`、`pick_button`](../crates/app/src/ui_kit/range_input.rs) | 按[字段表](dialog-range-picking.md)登记地址形状和工作表范围。已有专用草稿的跨表取数、迷你图使用 `range_input`。三者共用[拾取条、网格交互与选区恢复](../crates/app/src/cell_edit.rs)。业务窗口保留原提交入口和权限校验。 |
| 预览与固定页脚 | `body_above_footer`、`body_height_above_footer`、`preview_column_width` | 按可用高度预留标准页脚。用滚动区内部的剩余宽度计算列宽，使纵向滚动条占用的宽度只扣一次。保留窄屏下必要的滚动。 |
| 菜单、下拉、筛选 | `popup_frame`、`popup_item`、`combo_box`、`combo_box_custom`、`combo_option_row`、`filter_list_box` | 普通单选和复选沿用全局主题下的 egui 控件。定制行复用 `check_row`、`checklist_row` 或 `paint_tristate_check`。 |
| 对话框初始尺寸 | `ui_kit::window`、`body_above_footer`、`body_height_above_footer` | 普通表单给出常用宽度，高度随内容收缩。首次显示会补足小幅溢出，手动调整优先。固定页脚时用 `.scrollable(false)` 配合 `body_above_footer`。嵌套列表根据实测剩余高度预留页脚和状态行，在滚动区内部按可用宽度分列。 |
| 对话框多列列表 | `list_table`、`list_above`、`list_table_height` | 表头固定，表头与各行共用列宽，只绘制可见行。外层窗口设 `.scrollable(false)`，列表下方的表单和按钮放进 `list_above`。 |
| 步进、滑杆、进度 | `spin`、`VectorSlider`、`slider_edit_finished`、`progress_bar` | 缩放比例使用 `vector_zoom_slider`。需要确认的弹窗跨帧保存草稿，确认后才走既有提交入口。 |
| 标签和侧栏 | `dialog_tabs`、`side_panel_card(...).with_header()`、`side_panel_header`、`side_panel_body` | 复用页签、外框、留白与裁剪。专有画布和图标可以定制绘制，沿用已有调色板与交互。 |

`arch_guard_tests::ui_components` 扫描业务代码中的标准控件构造、局部重写控件底色与常见的失焦回车提交模式。它识别常用导入别名和跨行调用。对画笔逐笔绘制的同类控件，审查时仍需核对上表并优先提取公共实现。

## 交互层准入自检（6 条）

除数据事务边界外，任何新增或改动的 UI 控件、画布手势、侧边栏或弹窗在提测前必须逐项通过以下 6 条交互准入自检：

1. **`ui_kit` 输入框与中文 IME 守卫**：所有单行/多行文本输入统一走 [ui_kit.rs](../crates/app/src/ui_kit.rs)（`singleline_input` / `singleline_edit` / `multiline_input` / `multiline_edit` / `text_input` / `password_input`）并使用 `text_edit_enter_submitted` 处理回车确认，自动获得 Fluent 右键菜单（剪切/复制/粘贴/全选）与中文 IME 组字/上屏保护（杜绝候选词上屏按 `Enter` 误提交或插入换行）。禁止在生产代码绕过 `ui_kit` 新增裸 `egui::TextEdit::singleline` / `multiline` 或 `.text_edit_{singleline,multiline}(`，由 [arch_guard_tests.rs](../crates/app/src/arch_guard_tests.rs) 的 `bare_text_edit_must_use_ui_kit` 棘轮自动拦截。
2. **指针点击、微抖、缩放与冻结命中**：画布及表头命中测试（参见 [grid/gestures.rs](../crates/app/src/grid/gestures.rs)）必须基于真实物理/逻辑坐标统一处理缩放（如 100% / 125% / 150%）与冻结窗格分象限裁剪；按下与松开存在 `2px` 级微抖时仍按点击语义收敛（不得误触发拖选或吞掉提交），表头分隔线双击命中须对左右两侧对称生效。
3. **多选区 `sel_rects()` 与 `SelectionIndex` 缩放性**：所有面向选区的渲染、统计、右键预检、复制与批填路径禁止只看主矩形 `(sel, sel_end)` 而忽略 `extra_sel`，也禁止对上千离散矩形做 `O(N²)` 全量扫描或按格逐一提交；须统一遍历 `sel_rects()` 并借助 [selection_index.rs](../crates/app/src/selection_index.rs) 的 `SelectionIndex` 走视口裁剪与快路径，确保万行级定位空值（约 5,000 个离散矩形）下多帧渲染、状态栏统计与 `Ctrl+Enter` 批填不卡顿。
4. **统一画布焦点与单一非 AI 右侧栏槽位**：画布对象（普通格、透视表、图表、形状/文本框、图片）的选中、上下文功能区页签可见性与右侧属性侧边栏必须由单一真源 `CanvasFocus`（`CanvasFocusSlot`：`set_canvas_focus` / `clear_canvas_focus` / `focus_shape_multi`）与 `RightSidebarSlot`（`NonAiSidebarSlot`：`open_non_ai_sidebar` / `close_non_ai_sidebar`）驱动（参见 [app_state.rs](../crates/app/src/app_state.rs) 与 [main.rs](../crates/app/src/main.rs)，面板外壳一律走 `ui_kit::side_panel_card`，禁止回流旧分散字段，由 `legacy_scattered_focus_and_sidebar_fields_must_not_reappear` 静态守卫锁死）。切换焦点或切文档时自动清理旧对象拖拽、内联编辑与未落盘滑块撤销草稿；被其他侧边栏或画布对象顶掉（`CloseReason::Preempted`）不得写入用户手动关闭抑制标记，仅用户主动点 `×`（`CloseReason::UserDismiss`）才单次抑制且离开对象后自动恢复；`CenterChromeKey` 与阶段 4 末尾 `request_discard("sidebar_slot_transition")` 共同保证焦点和侧栏开关当帧零滞后生效。
5. **多变体能力矩阵防“假按钮”**：面对多类型对象（图表多图型、形状 52 种变体等），UI 控件的显隐、启用态与合法取值范围必须直接查询核心层的单一真源能力矩阵——图表查询 [chart_engine.rs](../crates/core/src/chart_engine.rs) 的 `ChartLabelCapabilities`（`chart_label_capabilities`），矢量形状查询 [textbox.rs](../crates/core/src/textbox.rs) 的 `ShapeCapabilities`（`ShapeKind::capabilities` / `TextBox::capabilities`，已在 [shape_ui.rs](../crates/app/src/shape_ui.rs) 全量接通）。对某变体不产生真实渲染或模型变化的开关（如线条对象的填充/文本/旋转、非饼图的引导线）禁止裸露为可点空壳控件。
6. **WPS 高频入口与共享交互夹具核对**：凡改动财务高频工作流（合并标题+冻结+整列复制、万行定位空值+批填、透视表/图表/形状切换、窄列常规数字+双击自适应、状态栏统计单击复制与中文万/亿分隔），须对照 [ACCEPTANCE_CHECKLIST.md](./ACCEPTANCE_CHECKLIST.md) 的「复合交互场景回归矩阵」逐项核对，并优先复用 Headless `egui` 共享交互契约夹具（`DirtyFinanceSheetFixture` 真实财务脏表底座与 `FragmentedSelectionFixture` 万行碎片化选区底座，位于 `interaction_contract_tests`）以真实 `RawInput` 驱动多帧验证并接入 `scripts/test-data-integrity.ps1`；客户端测试一律使用 `TestEnv::new(...)` 隔离临时与配置目录。

### 复合交互的测试写法

- 在 `DirtyFinanceSheetFixture` 中用 `cell_center`、`drag_full` 和 `press_key` 驱动反向拖选与批填。先断言定位失败时活动格和完整选区不变，再检查成功后仅目标空格变化且可单步撤销。末端短选区与工作表真实边界分开测试。
- 不连续格式读取和提交均基于 `sel_rects()` 与相同的筛选可见范围。小范围按有效样式比较，整行整列按样式段和继承关系判断。整列复制区分未显式设置和显式样式 0，并对照权限预检、撤销重做与保存重开。
- 透视图测试先选另一张报表，再通过 `ribbon_action` 调用实际命令。检查绑定报表和旁观报表两边的状态。筛选先在草稿里验证，拒绝时模型与历史不变。移动可见项后清除筛选，检查隐藏成员的位置。
- 固定焦点的多行框使用 `ui_kit::multiline_edit_with_id`。用多帧 `RawInput` 打开菜单后检查 Enter、Tab、Esc、IME 上屏和关闭后的正常提交。状态栏分别测统计图标与右键「就绪」，覆盖关闭全部统计后换选区的情况。
- [回归矩阵第 6–12 项](ACCEPTANCE_CHECKLIST.md#三复合交互场景回归矩阵)的用例逐名登记到 `scripts/test-data-integrity.ps1`。每个测试都用独立的 `TestEnv`，无需连接真实 AI 服务。

## Tier 3 WPS 数据与多模态 AI 工具

- **PDF 表格导入（`PdfImport`）**：入口在「数据 → 导入工作簿下拉 → 导入 PDF 表格…」。纯 Rust 解析原生 PDF 文本与框线/三线表（支持多页合并去重表头或分表、加密 PDF 口令提示、扫描件识别）。识别到纯图片扫描页时支持一键转交「图片转表格（AI 视觉）」弹窗；写入当前工作簿走 `commit_settled_tool_sheets`（`SheetTabIntent::AppendMany`，单步撤销与协作），写入新建工作簿走独立未保存标签页。
- **图片转表格与多模态 AI 侧栏（`ImageToTable` + `ai_runtime`）**：入口在「数据 → 导入工作簿下拉 → 图片转表格…」，AI 侧栏 `+` 菜单支持粘贴截图或附加图片作为多模态上下文。纯视觉模型调用共用 `ai_runtime::provider::complete_single_turn`（兼容 OpenAI Chat Completions 与 Responses API），不引入本地 OCR 引擎；识别结果可在线编辑预览并分别写入活动单元格（`execute_sheet_paste_edit`）、当前簿新表或新建工作簿。
- **单元格 AI 翻译与右键 AI 快捷操作（`TranslateCells` + `ai_quick_actions`）**：入口在「审阅 → 校对 → AI 翻译…」、「数据 → 清洗与整理 → AI 翻译…」及单元格右键「AI 助手」子菜单（解释公式/诊断错误、清洗建议、总结数据、基于选区提问、AI 翻译选中区域）。翻译自动跳过公式/数值/日期/错误/隐藏行/编码类单元格，按去重分批并发调用并在落盘前通过 `SheetTranslateStamp` 校验防陈旧覆盖；支持原地替换、右侧新建译文列（带列宽与样式）和新建双语对照表三种原子撤销落盘模式。
- **批量格式转换（`BatchConvert`）**：入口在「数据 → 多表与重组 → 批量格式转换…」、「文件 → 打印 → 批量格式转换」及 Backstage「导出 → 批量格式转换…」。支持 `.xlsx`/`.xlsm`/`.xls`/`.csv`/`.tsv` 互转与批量导出 PDF（复用 `print_studio::build_pdf_font_pack()` 多字体回退链与书签目录），后台线程可随时取消且零残留半成品；默认自动重命名或跳过防覆盖，并可将转换汇总单步写入报告表。
- **斜线表头、编辑区水印与修改密码（`DiagonalHeader` / `ToggleGridWatermark` / `FileSharing`）**：
  - 斜线表头入口在「开始 → 边框下拉 → 斜线表头…」与单元格右键菜单；支持单斜线（原生 `diagonal_down` 边框）与双斜线（合并单元格与锚定矢量线，通过 `TxIntent::DiagonalHeader` 单步撤销/重做与 `.xlsx` 往返）。
  - 编辑区水印入口在「视图 → 显示 → 编辑区水印」，复用 `PageSetup::watermark`，仅在网格正文区低不透明度绘制且零交互拦截，深浅主题自动校正对比度，首次启用空白水印时自动预置默认防泄密文案。
  - 修改密码与只读建议入口在「审阅 → 保护 → 修改密码」与 Backstage「权限与加密」，统一读写 OOXML `<fileSharing>`（SHA-512 口令哈希与 `patch.rs::set_file_sharing` 增量保真保存）。

## 各阶段怎么验证

按[验证记录](performance-governance.md#验证记录)交付功能与性能证据。涉及共享时，分别报告[双人三表回归](shared-performance.md)实际使用的规模和构建配置。缩量测试检查正确性，优化构建专项单独报告耗时。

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

[验证脚本](../scripts/verify-main.ps1) 每次创建独立报告，重跑 Metrics 和 Gate，检查提交、基线、测试组和忽略数。修改 Rust 仓库代码、依赖、构建配置、性能脚本或基准时还会运行[性能成绩单](performance-governance.md#性能成绩单)。记录报告路径，并核对基准和本次变更相关的告警。通过后，脚本按提交号把 Gate 报告和成绩单记录到 `.worktrees\.release-cache\admission\`，发布同一提交时 `publish.ps1` 直接复用。省略 `-Publish` 仅本地验证。启用后使用已有 GitHub HTTPS 凭据向当前提交登记状态，需有写入提交状态的权限。主线变化、合并或变基生成新提交后要重新验证。此检查信任有权发布状态的维护者。仓库规则拒绝缺少成功状态的提交。

[托管工作流](../.github/workflows/admission.yml) 可手动发起独立复核，使用只读仓库权限。个人样本、发布凭据及本机数据不进入托管环境。
