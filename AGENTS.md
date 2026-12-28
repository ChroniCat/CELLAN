# AGENTS.md — CELLAN 开发、测试与一键发版规范

本文件供所有在本仓库工作的 AI 编程助手（GPT / Codex、Claude Code、Gemini / Antigravity 等）共同遵守。

---

## 1. 仓库与工具链环境（必读）

- **项目定位**：`CELLAN` 是纯 Rust 编写的 Windows 原生单文件电子表格桌面应用（`x86_64-pc-windows-msvc`），包含两个 crate：
  - `crates/core`（包名 `sheetcore`）：表格核心引擎、公式计算、OOXML/BIFF8 读写、局域网协同协议（`sync.rs`）。
  - `crates/app`（包名 `app`，产物 `CELLAN.exe`）：Windows GPU 原生界面（`wgpu` + `glow`）、局域网实时协作（`net.rs`）、内网签名自更新（`update.rs`）、内置 AI 助手（`ai_agent.rs`）。
- **工具链位置（重要）**：
  - 本仓库使用 **Windows 原生 MSVC Rust 工具链**（位于 Windows 侧 `%USERPROFILE%\.cargo\bin\cargo.exe`）。
  - **若当前 Agent 运行在 WSL / Linux Bash 环境**：必须通过 `powershell.exe` 调用 Windows 侧的 `cargo` 与脚本，并始终附带 `-NoProfile -NonInteractive -InputFormat None` 及 `< /dev/null` 防止标准输入挂起。
  - 优先追加 `--offline` 使用本地依赖缓存构建与测试。
  - **目录收敛约束**：所有开发、测试与发布 worktree 统一创建在本仓库根目录的 `.worktrees/` 下（已在 `.gitignore` 中忽略），**严禁**在仓库外部（如 `../LANCell-*` 或 `F:\` 等盘符根目录）散落临时目录。`scripts/verify-main.ps1`、`scripts/arch-baseline.ps1`、`scripts/test-data-integrity.ps1`、`scripts/test-performance.ps1`、`scripts/test-shared-performance.ps1`、`scripts/test-workbook-cycles.ps1` 在调用方未显式设置 `CARGO_TARGET_DIR` 时，默认使用当前 worktree 自己的 `target/`，同时自动补齐 `%USERPROFILE%\.cargo\bin` 到 `PATH`。`scripts/publish.ps1` 的验证产物同样写入发布 worktree 的 `target/`，正式 `fat LTO` 产物单独写入其 `target/dist/`，两类产物互不覆盖。**禁止让多个 worktree 共用同一个 `CARGO_TARGET_DIR`**：Cargo 为各 worktree 的 `sheetcore` 和 `app` 生成同名产物，只按文件时间判断新旧，目录锁只能排队，不能防止混用。共用时，一个 worktree 会在没有任何报错的情况下链接并测试另一个 worktree 的核心代码。显式设置到当前 worktree 之外时脚本会给出警告。代价是每个新 worktree 首次构建需冷编第三方依赖（2026-12-22 实测 Gate 所需的测试程序冷编约 10 分钟，依赖就绪后约 1.5 分钟），完整跑过一次 Gate 后 `target/` 约占 30 GB 以上，任务合入后应及时 `git worktree remove`，`target/` 会随之删除。旧的 `<主仓库>\.worktrees\.release-cache\verify-target` 与 `dist-target` 已停用，确认没有旧分支仍在使用后可整目录删除。同级的 `admission\` 仍保存准入记录，不要一并删除。

### 每个任务使用独立 worktree

- 开始编辑前，先用 `git worktree list` 查看已有工作目录，用 `git status --short --branch` 检查当前目录。每个 AI 任务使用专属 worktree 和分支；续做同一任务时复用自己的 worktree。
- 新任务默认从最新的远端 `main` 开始。在主仓库目录运行 `git fetch origin main`，再运行 `git worktree add --no-track -b codex/<任务名> .worktrees/<任务名> origin/main`。将占位符替换为实际名称，后续编辑、测试和提交都在 `.worktrees/<任务名>` 中进行，不要在仓库外部新建目录。用户指定基线时遵照指定基线。
- 不在其他 AI 或用户使用的目录切换分支、暂存、提交、覆盖、还原或清理文件。不要对共享工作目录执行 `git stash`、`git reset --hard` 或 `git clean`，也不要移除其他未完成任务的 worktree。
- 自己的任务分支合入 `main` 并确认不再需要后，先核对工作区干净且无进程占用，再在主仓库执行 `git worktree remove .worktrees/<任务名>` 及时清理，避免 `target/` 和旧目录堆积。
- 开工时说明自己负责的文件或模块。若同一文件已由其他 AI 修改，先协调归属和集成顺序；独立 worktree 只能隔离磁盘写入，合并时仍可能有逻辑冲突。等待协调期间可以继续处理互不重叠的文件。

### 集成到 main

- 在任务分支审阅差异、运行相关测试和构建，仅提交本任务的改动，并推送任务分支。交接时报告分支名、提交号、验证结果，以及是否已合入远端 `main`。
- 由负责集成的 AI 或维护者将通过验证的任务分支合入 `main`。如果其他任务已经更新 `main`，先核对合并结果，再运行受影响的测试。保留其他任务的提交历史，不强制推送覆盖远端。

### 测试分层与重复验证控制（必守）

1. **开发时按影响范围验证。** 下方命令供选用。按调用链、行为契约和风险选直接回归，保留 M6 要求的 Fast 和适用的专项实测。已知失败先单独复现、定位、修复并复测失败项及相邻回归。除非需要诊断套件间干扰，不带着未解决的失败反复跑全量。
2. **按机制或批次收口。** 关联修复一起跑模块和跨模块契约，覆盖适用的文件往返、协作及架构检查。禁止按问题编号逐条跑全量。公共接口、基础数据结构、广泛的数据完整性风险、跨模块回归或影响范围难以界定时，在候选稳定后集中跑受影响 crate 全量。用户或正式脚本指定的测试照常执行。
3. **重跑全量前说明依据。** 记录上次命令、代码状态、范围和结果，说明后续变化、待验证风险和针对性测试为何不足。同一开发批次中，代码、依赖、构建配置、环境和相关行为均未受影响时可沿用开发结论。局部客户端改动不默认重跑核心全量。性能实测避开其他编译、全量测试和大规模验收，原有熔断条件不变。
4. **每个合入候选统一准入。** 先推任务分支，再在可信 Windows 干净工作树执行下文的 `verify-main.ps1 -Publish` 流程。无具体诊断需要时，不在它前面另跑同一套 Metrics、Gate、数据完整性、Perf 或 Release。开发结果、其他提交或其他工作树的通过记录均不能替代本次正式准入。主线前进或候选改变后重新集成验证，等待同一提交的 Windows Gate 成功再快进。
5. **正式发版**仍通过 `scripts/publish.ps1` 完成，按第 2 节核验同提交准入记录，保留完整发版检查。

### 常用测试命令

以下命令均从当前任务的 worktree 根目录运行。

- **在 Windows PowerShell 中**（默认写入当前 worktree 的 `target/`，不要把 `CARGO_TARGET_DIR` 指向多个 worktree 共用的目录）：
  ```powershell
  $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
  cargo test --offline -p sheetcore
  cargo test --offline -p app --no-default-features --features glow --bin app <测试过滤名>
  ```
- **在 WSL / Bash 中**：
  ```bash
  powershell.exe -NoProfile -NonInteractive -InputFormat None -Command '$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"; cargo test --offline -p app --no-default-features --features glow --bin app <测试过滤名>' < /dev/null
  ```
- **测试隔离约束**：客户端测试必须使用 `crates/app/src/test_env.rs` 中的 `TestEnv` / `scratch` 隔离 `TEMP` 与 `LOCALAPPDATA`，严禁污染本机真实的 `%LOCALAPPDATA%\CELLAN`。

### M6 新增编辑功能准入（必守）

1. 动工前阅读 [新增编辑功能指南](docs/feature-development-guide.md)，在任务说明中列出编辑类型、真实 UI 入口、所需权限和复用的提交入口。选区命令以 `selection_edit.rs` 的 `SelectionEditHost` 为范例。业务模块只接收必要的标量、只读信息和操作能力，不传入可变的应用、工作簿、工作表、历史或网络对象。
2. 区分显示结果与 `authored_input` / `input_state`。普通批量写入使用 `CellBatchIntent` 和 `execute_cell_batch_edit`。复合写入分别声明内容、格式、对象、剪切清源和受影响工作表。现有入口无法表达需求时，先扩展公共能力并为所有受影响调用者补回归。
3. 禁止业务模块手写撤销、修改标记、版本、重算或协作发送。禁止通过抬高白名单、等量替换旧写入点、更改测试文件名或忽略测试绕过守卫。
4. 给每个新入口登记行为契约，覆盖拒写、无变化、历史、文件往返、协作和适用的算法阈值。将必要的测试全名加入 `scripts/test-data-integrity.ps1`。开发时运行 `./scripts/arch-baseline.ps1 -Mode Fast`，合入时再跑下述 Metrics 和 Gate。交付时报告复用入口、测试名、门禁结果及未覆盖的范围。
5. 先推任务分支，在可信 Windows 干净工作树执行 `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\verify-main.ps1 -Publish`。等候候选提交的 GitHub 必过检查 `CELLAN / Windows Gate` 成功，再将同一提交快进到 main。若主线前进，集成最新主线后重新验证。不得跳过、伪造或临时关闭检查。

### M7–M10 性能与可靠性准入（必守）

1. 涉及运行行为的改动，动工前按[性能与可靠性准入](docs/performance-governance.md)识别影响。M7 关注多工作簿响应，M8 关注大数据量计算，M9 关注长期运行与资源释放，M10 关注协作与保存一致性。一项改动可涉及多项，新增编辑入口同时遵守 M6。
2. 按受影响场景选回归，记录操作、规模、预期和验证方式。对引入的性能风险补可复现的工作量或生命周期检查。对写入、重连和保存路径检查拒绝、过期结果、重放与落盘边界。复用现有门禁，不能为提速放松权限或数据完整性约束。
3. 交付时报告适用项、测试名与结果、未覆盖范围。区分自动门禁、单独实测和待校准目标。未执行的专项不得记为通过。纯文档等无运行行为变更的任务可说明无运行影响并核对引用。所有任务合入和发版仍执行下述既有流程。
4. `verify-main.ps1` 在性能相关改动时、`publish.ps1` 在正式构建前自动运行[性能成绩单](docs/performance-governance.md#性能成绩单)。交付时列出候选提交、固定基准与稳定版对比、告警和复测结论。必测样本缺失、正确性或共享耗时硬限制失败、已校准指标连续三轮超限时停止准入。禁止用候选成绩自动改写固定基准。

### 防返潮架构护栏（必守）

以下约束由 `crates/app/src/arch_guard_tests.rs` 自动门禁并已接入 `scripts/test-data-integrity.ps1`（每次发版自动强制执行）：

1. **右侧侧边栏统一入口与单一槽位契约**：所有功能侧边栏必须使用 `ui_kit::side_panel_card`（内置防撑宽/防回弹宽度锁定与统一外框），禁止在业务模块散写 `egui::SidePanel::right(...)`。画布对象焦点与非 AI 右侧栏须分别通过 `CanvasFocusSlot`（`CanvasFocus` + `set_canvas_focus`/`clear_canvas_focus`）与 `NonAiSidebarSlot`（`RightSidebarSlot` + `open_non_ai_sidebar`/`close_non_ai_sidebar`）管理，显式区分被顶掉（`CloseReason::Preempted`）与用户手动点 `×` 关闭（`CloseReason::UserDismiss`），由 `legacy_scattered_focus_and_sidebar_fields_must_not_reappear` 自动拦截旧分散字段回流。
2. **滚动区、筛选列表与输入框统一交互**：所有 `egui::ScrollArea` 必须显式设置 `.auto_shrink(...)`（常规列表弹窗与侧栏统一 `[false, false]` 以保证全宽滚轮响应）；筛选下拉列表统一使用 `ui_kit::filter_list_box`；文本输入框统一走 `ui_kit` 封装（自带右键剪切/复制/粘贴/全选与中文 IME 守卫），由 `bare_text_edit_must_use_ui_kit` 棘轮锁死存量、零新增裸 `TextEdit`。
   - 新增界面先查 [小组件复用表](docs/feature-development-guide.md#小组件复用) 和 `ui_kit`。已有控件缺少变体时扩展公共实现并补交互回归。业务页面复用公共控件与全局主题，避免另写同类控件。由 `arch_guard_tests::ui_components` 检查标准入口。
3. **面向用户的单元格展示格式与多变体能力矩阵**：弹窗、切片器、标签、预览、透视筛选项等展示入口统一使用 `Workbook::display_cell` 或 `sheetcore::style::format_cell_display`，禁止对可能含日期/数字格式的单元格裸调 `Value::display()`；图表与 52 种形状的属性控件须分别查询 `ChartLabelCapabilities` / `ShapeCapabilities` 单一真源，杜绝无效果的假按钮。
4. **单一透视表架构**：透视表统一收敛在 `pivot_engine` + `pivot_parts2` + `pivot_xml` + `pivot_ui`，禁止重新引入已退场的旧 1 代/2 代结构（`pivots_pending*`、`pivot_parts.rs`、`pivot_dialog` / `pivot2_dialog` 等）。
5. **交互准入自检与典型 `.xlsx` 端到端验收**：新增或改动 UI/手势/弹窗前须逐项对照 [新增编辑功能指南](docs/feature-development-guide.md) 的「交互层准入自检（6 条）」；大改或发版前，按 `docs/ACCEPTANCE_CHECKLIST.md`（含「复合交互场景回归矩阵」）使用 `python scripts/acceptance_e2e.py` 对本机外置样本目录（默认 `D:\CELLAN-acceptance`，**严禁将业务 `.xlsx` 提交进仓库**）跑一遍“打开 → 交互/重算/透视刷新 → 保存 → Excel 重开”验证，并过一遍 5 分钟人工 UI 冒烟清单。
   - 复合交互矩阵共 17 项。第 6–12 项覆盖透视图绑定、整列合并与继承样式、反向拖选及表尾定位、筛选后手排和拒绝无副作用、零勾选统计菜单、不连续格式混合态、输入法和菜单按键。第 13–17 项覆盖智能填充、纠正、多列验证、预览、混合字段和汇总公式。改动时同步维护真实操作回归和 `scripts/test-data-integrity.ps1` 的逐名清单。
   - `ai_composer_must_share_text_edit_input_guards` 与 `bare_text_edit_must_use_ui_kit` 共同禁止 AI 草稿恢复独立 IME 状态或裸输入框。画布命令应以当前对象的唯一绑定为准，选区命令应在成功替换选区时才清除合并闭合范围。
6. [架构治理路线图](docs/architecture-roadmap.md)覆盖 M0–M10。现行 Fast、Gate、Release 使用隔离环境、锁定依赖和严格架构检查。
   - **每次合入必跑的统一入口**（含 Metrics 结构基线比较和 `-FailOnRegression`、严格 Gate 及适用的性能成绩单）
     ```powershell
     powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\verify-main.ps1 -Publish
     ```
     Metrics 防止结构指标回退。Gate 检查 `arch_guard_tests` 严格棘轮、M1–M3 核心事务、属性传递、协作协议代际、M4 BIFF8/OOXML 契约与跨功能不变量，并把本轮的测试程序和通过的用例全名交给 `scripts/test-data-integrity.ps1`。单独排查可运行 `scripts/arch-baseline.ps1 -Mode Metrics -CompareJson .\docs\architecture-baseline-structural.json -FailOnRegression` 或 `scripts/arch-baseline.ps1 -Mode Gate -DiffBase <主线提交>`。

     Fast 和 Gate 各自合并同一程序、同一配置下有重叠的客户端筛选组。每组独立核验通过数，组内不得引入忽略项。报告中 `batch_filters` 相同的组共用一次计时，`reused` 表示已计入前组的通过数。修改分组或解析时运行 `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-arch-batches.ps1`。数据完整性的小规模正确性检查与性能成绩单的计时负载分别执行。
   - **独立全量 Go/No-Go 预检档位（按需干跑，发版时已由 `scripts/publish.ps1` 单遍内置覆盖）**：
     ```powershell
     powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Release -CompareJson .\docs\architecture-baseline-m0.json
     ```
     （顺序执行 `Metrics` 基线对比 + `Gate` 严格棘轮全量门禁 + `Perf` 核心 19 项 / 6 组核心回归 / App 5 项基准并输出 Go/No-Go 验收汇总表；其中测试与基准二进制默认使用与 `test-performance.ps1` 一致的 `lto=off/codegen-32`，需显式测 fat LTO 基准时追加 `-FatLtoPerf`；`-FailOnRegression` 仅用于 `-Mode Metrics` 结构校验，正式性能准入以 `test-performance.ps1` 同配置固定/稳定基线为准。正式发版直接运行 `scripts/publish.ps1` 即可单遍完成全部 `Metrics` + `Gate` + 性能成绩单与最终 `fat LTO` 打包，无需再手工前置重复跑一轮 `-Mode Release`。）
   - **架构债务零回流红线**：禁止新增 `Sheet::get_mut()` 生产调用、绕过 `tx_exec.rs` 的裸 `.undo.push*`/`wb.dirty = true`、绕过统一事务广播的 AI 批量写入、随意向 `SheetApp` 顶层堆叠新业务状态字段或回流 `ParkedDoc`，以及在 `Msg::Hello` 未登记代际归属的情况下新增临时布尔能力开关。

---

## 2. 如何发版 / 打包更新（AI Agent 标准流程）

当用户要求 **“发版”、“发布新版本”、“打包更新”、“打个新包”**，或在改完需求/Bug 后要求直接发布给同事时，**必须且只能通过 `scripts/publish.ps1` 完成**。

正式打包前，`scripts/publish.ps1` 在独立发布目录中单遍依次执行：`arch-baseline.ps1 -Mode Metrics -FailOnRegression`、`arch-baseline.ps1 -Mode Gate`（开启严格棘轮，涵盖全部 30 个架构/M1–M6 套件及 `scripts/test-data-integrity.ps1` 全部必跑用例，并按 `HEAD^` 校验增量与清单防删）以及 `scripts/test-performance.ps1`（完整性能成绩单，含 19 项核心基准、6 组核心性能回归、5 项客户端基准与 60 秒双端共享表实测），通过后再切至发布 worktree 的 `target/dist/` 以完整 `fat LTO` 编译签名正式 `CELLAN.exe`。`verify-main.ps1` 通过后按提交号把 Gate 报告和性能成绩单记录在 `<主仓库>\.worktrees\.release-cache\admission\<完整提交号>\`。`publish.ps1` 发布同一提交时，如果记录文件未被改动、本机 CPU/内存/系统/Rust 工具链与记录一致、Gate 的比较起点是该提交的祖先，就直接复用 Gate 而不重跑；成绩单还须是与当前稳定版比较得出的，才一并复用，否则只重测性能。`Metrics` 每次都重跑（约 20 秒）。发版中途失败时，已通过的部分同样会记录，重试时跳过。需要强制全量重跑时追加 `-ForceGate`；仅当用户明确要求跳过准入时追加 `-SkipAdmission -SkipReason "<原因>"`：必须提供跳过原因，仍会执行轻量 `Metrics (-FailOnRegression)` 与 `Fast` 检查，并在 `版本.txt` 和签名发布说明中显式标注“未过准入”及原因（用户明确要求更新说明不带该标注时再追加 `-NoSkipLabel`，`版本.txt` 仍照常记录）；不记录该版本的性能成绩单，同时在 `版本.txt` 沿用并显式写入上一份有成绩单的稳定版提交指针（`PerformanceStable:`），打包、签名和热发布照常；显式设置了 `CELLAN_ARCH_DIFF_BASE` 时，只复用以同一提交为起点的记录。工作簿与导出目标冲突、整笔协作移动、保存重开后的财务公式及附件对应关系均须通过。新增同类写入或记录移动入口时，把该入口的回归加入脚本。任一必跑用例失败、改名或缺失都会中止发布。可单独运行 `scripts/test-data-integrity.ps1` 或 `arch-baseline.ps1 -Mode Release` 预检当前提交。

### 发布前选定 main 提交

1. 先将本次要交付的代码、发版脚本和“关于”版本号和 Git 短提交号显示合入远端 `main`，通过相关测试。版本号变更随最后一个候选提交一起准入：在该任务或集成分支上运行 `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <版本> -PrepareOnly`，审阅并提交它改写的版本号、公钥和 `Cargo.lock`，再对这个提交执行一次 `verify-main.ps1 -Publish`，通过后快进合入 `main`。不要在合入后另起只改版本号的提交，否则它要再跑一轮完整准入（约 20–25 分钟）。构建时从 Git 取得提交号并嵌入程序，正式发布时校验其与选定的提交一致，无法取得时停止发布。
2. 在主仓库目录运行 `git fetch origin main` 和 `git rev-parse origin/main`，记录完整提交号。用 `git worktree add --detach .worktrees/release-<短提交号> <完整提交号>` 在项目内部创建专用发布目录（不要建在仓库外的 `F:\` 根目录）。进入该目录，核对 `git rev-parse HEAD` 与记录一致，且 `git status --porcelain` 输出为空。
3. 在 `.worktrees/release-<短提交号>` 根目录调用下文的脚本，将签名产物输出至该目录自己的 `dist/`（构建产物只写入该目录自己的 `target/`，不与其他 worktree 共用）。脚本会在编译前同步版本号及签名公钥；正式发布应先将目标版本、对应公钥和依赖锁文件的必要变更合入 `main`，再显式传入相同版本，确保实际编译的源码与记录的提交一致。在执行过 `verify-main.ps1` 的同一台机器上发布，脚本即可复用该提交已通过的 Gate 和成绩单。私钥始终留在仓库外。

### 严禁手工裸拷 `target/release/app.exe`
**不要**只跑 `cargo build --release` 然后手动复制 `target/release/app.exe` 到 `dist/CELLAN/CELLAN.exe`！原因：
1. 裸编译产物未注入默认内网更新地址（`CELLAN_DEFAULT_UPDATE_URL`）；
2. 未生成 ECDSA P-256 数字签名清单 `manifest.txt`；
3. 未写入 `CELLAN.exe` 尾部的 `CLNUPD01` 签名标记（缺少该标记将无法在局域网实时协作中给其他同事接力供种）；
4. 未同步热更新本机后台静默发版目录 `%LOCALAPPDATA%\CELLAN\publish-server\`。

### 标准一键发版命令

发版前请先确保相关测试通过，并准备好一句**面向普通用户的简明中文更新说明**（同事客户端收到更新弹窗时会直接展示这段文字）。

#### 方式 A：当前 Shell 为 Windows PowerShell / CMD
```powershell
# 自动将当前次版本号 +1（例如 1.70 -> 1.71），并附上中文更新说明（脚本支持的自动升版用法；正式发布使用下方显式版本命令）：
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 "" "修复透视表刷新问题，优化筛选性能"

# 或显式指定目标版本号（两段式 X.YY）：
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 1.71 "修复透视表刷新问题，优化筛选性能"
```

#### 方式 B：当前 Shell 为 WSL / Bash（在发布 worktree 根目录运行）
```bash
# 自动将当前次版本号 +1（第一参数传空串 ''）：
powershell.exe -NoProfile -NonInteractive -InputFormat None -ExecutionPolicy Bypass -File "$(wslpath -w "$PWD/scripts/publish.ps1")" '' '修复透视表刷新问题，优化筛选性能' < /dev/null

# 或显式指定目标版本号（例如 1.71）：
powershell.exe -NoProfile -NonInteractive -InputFormat None -ExecutionPolicy Bypass -File "$(wslpath -w "$PWD/scripts/publish.ps1")" '1.71' '修复透视表刷新问题，优化筛选性能' < /dev/null
```
*(若更新说明较长或包含引号等特殊字符，也可先写入 UTF-8 临时文件，再传 `-NotesFile 'F:\...\notes.txt'`。)*

---

## 3. `scripts/publish.ps1` 自动完成的事项与注意事项

运行 `scripts/publish.ps1` 会全自动执行以下步骤，Agent **无需手动重复修改版本号或重启服务**：

1. **自动同步全仓版本号**：
   - `crates/app/src/update.rs` 中的 `pub const VERSION: &str = "X.YY";`（支持两段式 `X.YY` 与三段式补丁 `X.YY.Z`，如 `"1.71"`、`"2.13.1"`）。
   - `Cargo.toml`、`crates/core/Cargo.toml`、`crates/app/Cargo.toml` 中的 `version = "X.YY.0"` 或 `"X.YY.Z"`（三段式，须等于 `VERSION` 或以 `"{VERSION}."` 开头，单测 `version_matches_cargo_package_and_migrates_legacy_profile` 会强制校验两者一致）。
   - `packaging/使用说明.txt` 顶部的 `版本：X.YY`（或 `版本：X.YY.Z`）。
   - `README.md` 顶部的 `version-vX.YY`（或 `version-vX.YY.Z`）徽章。
2. **自动加载/初始化官方签名密钥**：
   - 私钥保存在本机 `%USERPROFILE%\.cellan-release\signing-key.blob`（位于仓库外部，且已在 `.gitignore` 中忽略）。
   - **严禁删除、覆盖、重置或提交 `%USERPROFILE%\.cellan-release\signing-key.blob`！** 一旦更换密钥，已分发给同事的旧客户端将因公钥不匹配而拒绝自动升级。
   - 脚本会自动核对并确保 `crates/app/src/update.rs` 中的 `DEFAULT_PUBKEY_HEX` 与本机私钥对应。
3. **自动探测本机内网 IP 并编译静态单文件版**：
   - 优先沿用上一版 `版本.txt` 里的内网地址（只要本机仍有该地址）。否则取唯一一个带默认路由的私有 IPv4（默认端口 `48768`）。开着 VPN 等原因导致无法确定是哪一个时，脚本在编译前中止，核对后用 `-UpdateUrl http://<内网IP>:48768` 指定。地址通过环境变量 `CELLAN_DEFAULT_UPDATE_URL` 编译进 `CELLAN.exe`（不把机器私有 IP 写死进源码）。发布后核对 `版本.txt` 的 `UpdateURL` 是同事能访问的内网地址。
   - 启用 `+crt-static` 与 `--features wgpu,glow` 编译免 VC++ 运行库的单文件 `CELLAN.exe`。
4. **数字签名与自包含尾部封装（`CLNUPD01`）**：
   - 计算原始二进制的字节大小与 SHA-256，使用本机 ECDSA P-256 私钥签名生成 `manifest.txt`，并将 `manifest + 长度 + CLNUPD01` 追加到 `dist/CELLAN/CELLAN.exe` 末尾。
5. **热发布至本机后台静默 HTTP 服务**：
   - 原子替换 `%LOCALAPPDATA%\CELLAN\publish-server\CELLAN.exe` 与 `manifest.txt`（后台发版进程每次请求按需读盘，热替换即刻生效）。
   - 若后台静默服务 `cellan-update-server.exe` 版本过旧，脚本（`scripts/update-service.ps1`）会先备好新程序再停旧服务并替换；文件仍被占用时自动重试，始终无法替换则重新拉起旧服务并告警。
   - 若后台静默服务 `cellan-update-server.exe` 未运行，脚本会自动无窗口拉起、注册 `HKCU\...\Run\CELLANUpdateServer` 开机自启，并在管理员权限下放行内网 TCP `48768` 防火墙规则。

### 发版成功的判定标准

脚本退出码为 `0`，且终端末尾输出如下两行即代表发版与内网热部署全部就绪：
- `[serve] Live at http://<内网IP>:48768/manifest.txt (silent background daemon active)`
- `Published CELLAN v<版本号> successfully!`

内网服务就绪后，还须验收实际交付的文件：

1. 从发布 worktree 的 `dist/CELLAN/CELLAN.exe` 启动已签名的程序，打开“关于”。产品版本与完整版本号须与脚本的目标版本一致，Git 短提交号至少 7 位并与第 2 节记录的完整提交号前缀一致，且 `版本.txt` 中的完整 Git 提交号与第 2 节记录一致。任一项缺失或不匹配时，停止交付并报告差异。验收完成后关闭该测试进程。
2. 将验收通过的签名发布包（`dist/CELLAN/` 下完整文件，含 `CELLAN.exe`、`manifest.txt`、`版本.txt` 等）归档至**主仓库**的 `dist/<短提交号>/`，并同步更新主仓库的 `dist/CELLAN/`（同时保留内网服务路径 `%LOCALAPPDATA%\CELLAN\publish-server\`）。
3. 确认归档完成且无进程占用后，在主仓库执行 `git worktree remove --force .worktrees/release-<短提交号>` 清理临时发布目录（仅保留主仓库 `dist/` 中的归档产物）。
4. 交接时报告产品版本、完整 Git 提交号、主仓库归档产物路径和验证结果。
