# CELLAN 架构治理路线图（M0 → M4）

> **定稿基线**：`origin/main` `5ab1f87859c8b8e87fdabf5b9480fdbeb571feab`（v1.99 + `drag-drop-images`）  
> **定位**：分阶段架构巩固路线图（保留现有核心引擎与持续发版能力，不推倒重写）  
> **配套工具**：[scripts/arch-baseline.ps1](../scripts/arch-baseline.ps1)（结构指标、严格棘轮分级门禁与 Release Go/No-Go 性能基准）
>
> **实测基线**：M0 历史基线 [docs/architecture-baseline-m0.md](./architecture-baseline-m0.md) / [docs/architecture-baseline-m0.json](./architecture-baseline-m0.json)；M4 终验收基线（v2.00 候选） [docs/architecture-baseline-v2.md](./architecture-baseline-v2.md) / [docs/architecture-baseline-v2.json](./architecture-baseline-v2.json)

---

## 一、核心判断与总体原则

CELLAN 当前的核心矛盾不是底层路线错误，而是**上层业务高速扩张的速度超过了底层统一机制的覆盖速度**：

- **保留并强化**：`sheetcore` / `app` 双 crate 分层、列式分页稀疏存储 `Store`、`WorkbookTx` / `TxEffects`、16 类 `CoordParticipant`、原生 GPU 渲染、大表稀疏/批量优化、以及现有的状态机/不变量回归测试体系。
- **重点治理**：`main.rs` 高度集中（4.6 万行 / 96% 为生产代码）与 `SheetApp` 528 字段的生命周期混杂、`Sheet::get_mut()` 裸暴露导致的延迟元数据补丁、粘贴/填充/扩表规则分散、本地事务与协作广播脱节、协作协议历史开关堆积、以及 BIFF8/OOXML 往返保真契约。
- **横向硬约束**：
  1. **不以架构纯粹性牺牲大表性能**：保留稀疏存储、区间操作、后台计算与 CoW 批处理路径；关键性能场景耗时退化 >10% 或内存增长 >15% 作为需排查预警线（最终阈值可随硬件波动校准）。
  2. **多 AI / 多 worktree 协同纪律**：重构按小步可回退的边界分批合入 `main`；在进入 M2 拆分 `SheetApp` / `main.rs` 前，先收敛已有并行分支，避免大面积合并冲突。

---

## 二、执行顺序总览

```text
       M0 最小测试与性能基线（M4 前置）
                     │
                     ▼
        M1 止血与立规矩（受控写入 & 守卫门禁）
                     │
                     ▼
        M2 状态生命周期解耦与主文件拆薄
                     │
                     ▼
        M3a 单元格属性传递规则统一（CellTransferPolicy）
                     │
                     ▼
        M3b 编辑事务、AI 写入与协作广播一体化
                     │
                     ├──────────► M3c 协作协议代际治理与开关退役
                     │
                     ▼
        M4 完整 BIFF8/OOXML 契约与不变量验收
                     │
                     ▼
              架构巩固基线（v2.00 候选）
```

---

## 三、各阶段详细设计、边界与验收标准

### M0 — 建立最小测试基线、性能基线与结构度量（本阶段落盘）

**目标**：在任何大规模重构前冻结当前稳定提交（`5ab1f878`）的正确性、结构健康度与性能基准，让后续每个里程碑都有可量化、可自动化比对的参照物。

**交付物**：
- `docs/architecture-roadmap.md`：本定稿路线图与协作规范。
- `scripts/arch-baseline.ps1`：统一的离线/隔离基线脚本，支持：
  - `-Mode Metrics`：零编译统计 `main.rs` 生产行数、`SheetApp`/`ParkedDoc` 顶层字段数、30/50 次提交滚动触碰率、`Sheet::get_mut(r, c)` 生产调用面、`app` 层裸写入与事务调用覆盖度、`sync.rs` 协议开关数量。
  - `-Mode Gate`：运行核心不变量/状态机/BIFF8/多表筛选套件 + App 架构守卫与核心回归套件 + 正式发版必跑的 `scripts/test-data-integrity.ps1`。
  - `-Mode Perf`：运行 `--release --locked --offline` 核心 19 项 `perf_wave_bench`、5 组核心性能回归测试与 App 端 `perf_wave_app_suite`（启动、1440px 帧率、连续单格编辑、图表滚动、AI footprint、协作广播）。
  - `-OutJson` / `-CompareJson`：自动落盘快照并与历史基线对比，提示结构反弹或性能退化预警。
- `docs/architecture-baseline-m0.json` 与 `docs/architecture-baseline-m0.md`：在 `5ab1f878`（Release 性能基准采集于 `0ff7ad5e`）上实测跑通的基线数据记录。

**完成判据**：
- [x] `scripts/arch-baseline.ps1 -Mode All` 在干净 worktree 中 `--locked --offline` 零失败跑通。
- [x] `docs/architecture-baseline-m0.json` 与 `docs/architecture-baseline-m0.md` 记录完整实测基线。
- [x] `AGENTS.md` 已引用本路线图与基线门禁命令。

---

### M1 — 止血与立规矩（建立受控写入与新增门禁，已完成）

**目标**：阻断新架构债务继续流入主干，用低风险示范改造立住规则。

#### 1. 查找与替换查询命中语义统一
- 建立共享的查询对象（复用 `PreparedSearch` + `StyleSearchCache` + 选区作用域判断），避免逐格调用 `cell_matches()` 重复构建样式缓存。
- 单格查找、查找全部、单格替换（`replace_current`）、替换全部共用同一套命中判定；公式保护、透视表保护、工作表保护、空搜索词仅底色查找保护、批注作者名保护等写入资格由独立业务检查负责。

#### 2. 消灭 `Sheet::get_mut(r, c)` 及其 `borrowed_metadata_cell` 延迟补丁
- 当前生产代码中的双参数 `Sheet::get_mut(r, c)` 高度集中在 3 处文件装载路径（`crates/core/src/xls_read.rs:1710`、`crates/core/src/xlsx_load.rs:2536, 2556`），其余均在测试中。
- 明确区分 6 类语义：**用户输入编辑**、**XLSX 共享公式装载**、**XLS 数组公式装载**、**公式缓存更新**、**撤销重做恢复**、**协作回放**。
- 删除对外暴露的 `pub fn Sheet::get_mut()` 以及单槽延迟补丁 `borrowed_metadata_cell` / `finish_metadata_cell_edit()`；装载路径改用 `pub(crate)` 专用受控接口；任何受控写入结束时元数据即时一致。
- **边界说明**：`Sheet` 上其他 `pub` 集合字段（`rich`/`notes`/`hyperlinks`/`styles`/`dv`/`cf` 等）的裸改不在 M1 一次性全部私有化，而是通过下方架构守卫锁定存量基线，交由 M3 逐步收口。

#### 3. 统一架构守卫与存量基线门禁（三层防护）
- 第一层（编译期）：Rust 可见性与受控写入接口。
- 第二层（静态守卫）：整合 `tx_exec.rs` 中的 `phase5_tx_architecture_guardrail_*` 与 `arch_guard_tests.rs`，对 `wb.sheet_mut(`、裸 `.undo.push*(`、裸 `wb.dirty = true` 建立“存量基线白名单”，**存量只减不增，新增绕过直接拒绝**；明确豁免临时工作簿、后台快照与测试夹具。
- 第三层（行为测试）：自动化行为回归验证。

**M1 验收标准**：
- [x] 同一查询条件下，单格命中判断与查找全部一致；`replace_current` 不得修改结果集外单元格，且大样式表无性能退化。
- [x] 生产环境不再存在公开 `Sheet::get_mut()` 与 `borrowed_metadata_cell` 延迟补丁；同值覆盖动态数组、立刻保存重开、撤销重做、加载不产生虚假编辑态均通过测试。
- [x] 架构守卫统一纳入门禁，新增违规裸写被自动拦截。
- [x] 对比 `docs/architecture-baseline-m0.json`，M0 Gate 全绿且无超阈值性能退化。

---

### M2 — 状态生命周期解耦与主文件拆薄（已完成）

**目标**：让新功能与缺陷修复能够在清晰模块边界内独立演进，降低多 AI 并行修改 `main.rs` 的冲突率。

#### 推荐施工顺序（分小步合入，避免万行大 diff）
1. **M2-1（最高性价比第一刀：`ParkedDoc` 扶正）**：将现有的 `ParkedDoc`（~40 个单文档生命周期字段）升级为统一的单文档会话结构 `DocSession`（或 `DocumentState`），`SheetApp` 改为持有 `active: DocSession` + `parked: Vec<DocSession>`，直接消除顶层重复字段并从类型层根除切文档标签时的状态串扰。
2. **M2-2（按生命周期收敛其余状态域）**：逐步归拢 `AppState`（偏好/更新/窗口/最近文件）、`SheetViewState`（选区/滚动/缩放）、`EditorState`（单元格编辑/剪贴板/填充/查找）、`CollaborationState`、`BackgroundTasks`。
3. **M2-3（拆离 `main.rs` 热点业务逻辑）**：按“查找替换 → 填充拖动 → 单元格编辑与提交 → 快捷键/帧调度分发（`handle_keys` / `update`）”依次拆出模块；**已拆分模块只接收所需子状态引用，禁止继续通过 `impl SheetApp` 随意读写无关字段**。

**M2 验收标准**（实测汇总：`SheetApp` 顶层字段 `534 → 28`［vs M0 `528 → 28`］，`main.rs` `46,985 → 15,651` 行［vs M0 `46,383 → 15,651` 行，内联测试 `1,715 → 0`］，29 个零 `SheetApp` 窄接口模块，`main.rs` 裸 `.undo.push*` `12 → 0`）：
- [x] 新增业务状态原则上不再直接挂在 `SheetApp` 顶层（`arch_guard_tests` 锁定顶层 28 字段白名单与 9 个 `DocCore` 投影，严格棘轮拦截违规新增）。
- [x] 查找、填充、单元格编辑及热点业务域（主页/后台页/无头探针/弹窗族/文档 I/O 与多标签/帧管线与右键菜单/重算调度与结构操作）完成 29 个零 `SheetApp` 窄接口独立模块迁移，不直接写入无关状态域。
- [x] 活动文档与后台标签文档统一为 `doc_session::{DocSession, DocCore, DocState}`（`ParkedDoc` 全局清零），工作簿切换与多标签回归全绿无状态串扰。
- [x] `scripts/arch-baseline.ps1 -Mode Metrics` 已接入结构追踪与防退化对比，持续滚动跟踪最近 30～50 个非发版/非机械搬迁功能提交的 `main.rs` 触碰率，目标逐步压降至 **< 25%**（作为后续滚动验证指标，不鼓励机械凑数）。

---

### M3 — 统一属性传递、事务提交与协作协议（已完成，三条独立验收线合并落盘）

#### M3a：统一单元格属性传递规则（`CellTransferPolicy`）
- 建立声明式属性参与契约矩阵，覆盖数值、公式、样式、数据验证、条件格式、富文本、批注、超链接、合并区域、动态数组在“普通粘贴 / 仅值 / 仅格式 / 填充 / 剪切移动 / 自动扩表”中的明确语义。
- 分离三层职责：
  - `CellTransferPolicy`（声明哪些属性复制/保留/移动/清除/仅补缺失）；
  - `CellTransferPlan`（实际源/目标范围映射与筛选可见行过滤）；
  - 执行器（保留大表稀疏、区间合并与 CoW 批处理高性能路径，禁止将百万格粘贴强行展开为百万个重型对象）。

**M3a 验收标准**（实测汇总：`crates/core/src/transfer.rs` 编译期穷尽 10 类 `CellAttribute` × 20 类 `TransferOpKind` 无通配契约矩阵，扫描线 `fill_missing_dv_mask` 兜底无序/跨行重叠 DV，7 大入口收敛，`undo_paste_500k` `cow_batch=11.76ms` / `xmlss_parse_sparse_100k=5.61ms` 优于 M0 基线）：
- [x] 普通、小块、大块、稀疏、跨表、筛选粘贴与拖动/填充/扩表在相同语义下结果一致。
- [x] 自动扩表保留已有独立数据验证；新增单元格属性时具备编译期或守卫提醒机制。
- [x] 大范围粘贴耗时与峰值内存通过 M0 基准验证。

#### M3b：统一事务提交产物、AI 写入与协作广播
- 当前 AI 写入（`ai_sandbox/host_ops.rs`、`ai_agent.rs`）虽已调用 `execute_cell_batch_tx_opts()`，但因 `tx_exec` 从 `RecalcScope::Cells` 推导广播且覆盖不到纯样式修改，被迫传 `broadcast_touched = false` 并在外部手拼广播。
- 改造 `TxCommit` 产物，明确分离以下互不等价的集合：
  1. 实际数据变化（值/公式）
  2. 样式变化
  3. 元数据变化（批注/验证/条件格式/超链接等）
  4. 可逆历史记录（Undo/Redo）
  5. 重算影响范围（`RecalcScope`）
  6. 协作同步载荷（**不再由 `RecalcScope` 反推**，延迟重算不丢广播）
- 明确区分**本地提交**、**协作宿主确认**、**远端应用**三个状态，覆盖锁冲突、断网草稿、重连与幂等重放。

**M3b 验收标准**（实测汇总：`TxCommit` 分离 `changes`/`collab_sync`/`effects`/`delta`/`delivery`，`ai_agent.rs`/`ai_sandbox/host_ops.rs`/`cell_edit.rs`/`rich_edit.rs` 统一经 `tx_exec` 广播，`app_undo_push_raw_prod` `30 → 29`，新增 `m3b_guardrail_no_manual_ai_cell_batch_broadcast_bypass` 纳入发版门禁，`app_ai_set_cells_footprint_500x1500styles` 零退化）：
- [x] 普通批量编辑与 AI 批量编辑共享统一事务提交与广播路径。
- [x] 仅样式修改、同值覆盖、延迟重算、空变更操作在撤销、保存、协作三端语义完全一致。
- [x] 被协作拒绝的操作不落盘已确认撤销记录；重复消息幂等；本地执行与协作回放最终状态等价。

#### M3c：协作协议代际治理与历史开关退役（独立分支、独立验收）
- 将兼容性清晰拆成三层：**产品版本**（展示/更新）、**协作协议代际**（支持 `N` 与 `N-1` 互操作，主动淘汰陈旧代际）、**用户文件格式**（长期保护历史 XLS/XLSX 读取）。
- 兼顾客户端“稍后提醒（24h）”和未保存编辑会话，分三步发布：
  1. **Step 1**：引入协议代际号，保留旧兼容逻辑，对即将淘汰的旧客户端给出明确升级引导；
  2. **Step 2**：宿主与客户端正式执行最低协议代际检查（覆盖首连、重连、宿主切换），拒绝协作的同时保护旧客户端本地编辑、未同步数据及独立升级通道；
  3. **Step 3**：在最低代际保证某项能力后，按开关逐批删除 `Msg::Hello` 历史降级分支，并重验旧文件与持久化恢复数据。

**M3c 验收摘要（已验收落盘）**：
- [x] 建立三层兼容模型与协议代际机制：`PROTOCOL_GEN_CURRENT = 3` / `PROTOCOL_GEN_MIN_SUPPORTED = 2` 与产品版本彻底解耦，`Msg::{ChallengeSalt, Hello, Welcome}` 与 `.lock` 发现卡携带代际号并经 `ProtocolNegotiation` / `ProtocolCapabilities` 统一评估。
- [x] 首连、断线重连（Rejoin）与宿主切换/选主接管三路径全链路执行最低协议代际检查；拒绝时通过 `handle_protocol_mismatch_rejection` 完整保留本地未保存编辑与离线 `rejoin_outbox`、解锁单机编辑并保留内网自动更新通道，`N ↔ N-1` 互通给出非阻塞升级引导。
- [x] 清理握手后不可达的 `Net::reorder_tx_cap` 与 `capture_intro` 死分支并将 `RoomRoster` 9 张独立能力表收拢为单张 `peer_caps`；新增 `HELLO_CAPABILITY_REGISTRY` 与 `sync_hello_bool_flag_governance_ratchet` 锁定 `sync_hello_bool_flag_count <= 14`（只减不增），发版数据完整性门禁由 52 项扩充至 54 项（接入 M3b/M3c 双防回退守卫），`CELLAN_ARCH_STRICT_RATCHET=1 arch_guard_tests` 19/19 全绿、XLS/XLSX/AutoRecover 兼容完好、`app_collab_watermark_and_broadcast` 零退化。

---

### M4 — 完整 BIFF8/OOXML 契约与跨功能不变量验收（已完成，三条独立验收线合并落盘，架构巩固基线 v2.00 候选就绪）

**目标**：建立长期防退化闭环，让每次合入与正式发版都能自动化证明核心数据与性能行为无退化。

- **全链路状态等价验证**：覆盖 `S0（初始）→ S1（编辑）→ S2（撤销 ≡ S0）→ S3（重做 ≡ S1）`，每个节点均校验保存/重开与多角色协作端（发起端、宿主端、在线端、晚加入端、断线重连端）业务状态等价。
- **XLS（BIFF8）与 XLSX（OOXML）三类格式契约**：
  1. 双方共同支持特性：保存重开后业务语义严格一致；
  2. 格式独有特性：在对应格式内验证完整保留；
  3. 目标格式不可表达特性：在覆盖原文件前按策略拒绝、提示或明确降级，**绝不静默丢数据**。
- **分级自动化门禁**：
  - 每次合入检查：运行 `scripts/arch-baseline.ps1 -Mode Metrics -CompareJson docs/architecture-baseline-m0.json -FailOnRegression` + `-Mode Gate`（自动开启严格棘轮 `CELLAN_ARCH_STRICT_RATCHET=1` 并在结束后还原环境变量）；
  - 正式发版验收：运行 `scripts/arch-baseline.ps1 -Mode Release -CompareJson docs/architecture-baseline-m0.json`（顺序执行 `Metrics` + 严格棘轮 29 套件 `Gate` + Release `Perf` 并输出 Go/No-Go 汇总表），配合 `scripts/publish.ps1` 内嵌的 `scripts/test-data-integrity.ps1`（58 项）构成双保险。

**M4 验收摘要与 M0 → M4 收官对照（实测提交 `a0c2f959`，完整数据见 [docs/architecture-baseline-v2.md](./architecture-baseline-v2.md) 与 [docs/architecture-baseline-v2.json](./architecture-baseline-v2.json)）**：
- [x] **M4-1 BIFF8/OOXML 三类格式契约**：`crates/core/tests/format_contracts.rs`（12/12 全绿、0 忽略）覆盖三档业务语义等价比对、双格式财务与 1900/1904 日期 `S0→S1→S2→S3` 全节点往返、XLSX 独有（动态数组同值溢出覆盖未重算即保存、多表独立筛选、透视+线程+迷你图+图表+图片+4类CF、未知部件透传、导入透视位移与 `pageFields`）、BIFF8 独有（字符资源、`CONTINUE`、就地补丁），以及第三类不可表达边界/有损覆盖拒保存原文件字节与 SHA-256 零损毁硬断言；并同步修复实测暴露的导入透视表结构插删后 `<location ref>` 静默错位缺陷（`crates/core/src/xlsx.rs::sync_imported_pivot_locations`）。
- [x] **M4-2 跨功能不变量与 5 角色端到端闭环**：`crates/core/tests/m4_cross_invariants.rs`（5/5 全绿）覆盖 6 种子复合随机序列每节点 `S2≡S0`/`S3≡S1` 与增量≡全量干净重算、失败事务原子回滚与 5 角色协作收敛；`crates/app/src/m4_e2e_invariant_tests.rs`（2/2 全绿，全 `TestEnv` 隔离）覆盖真实 `SheetApp` M1+M2+M3（含 XLSX/BIFF8 多标签切换）端到端闭环与真实 TCP 5 角色收敛 + M3c 旧代际拒连安全降级；并同步修复实测暴露的跨表结构撤销丢失 `declared_dynamic_formulas` 与溢出尾格空写/阻断格撤销跳过两处 Core 缺陷（`crates/core/src/{tx.rs,undo.rs,undo_references.rs,undo_structural_history.rs}`）。
- [x] **M4-3 分级自动化门禁升级与全仓健康体检**：`scripts/arch-baseline.ps1` 新增 `-Mode Release` Go/No-Go 验收档位、`-Mode Gate`/`Release` 默认开启 `CELLAN_ARCH_STRICT_RATCHET=1` 并在 `finally` 还原环境变量、补齐 M1–M3 关键覆盖并零配置自动纳管 3 个 M4 套件（硬断言 `passed > 0`）；更新 `AGENTS.md` 分级门禁规范；`scripts/test-data-integrity.ps1` 扩充至 58 项（接入 M4 4 项纯 Core 防静默丢数据/撤销不变量回归）。
- [x] **M0 → M4 终验收总基线落盘（v2.00 候选）**：`scripts/arch-baseline.ps1 -Mode Release -CompareJson .\docs\architecture-baseline-m0.json -OutJson .\docs\architecture-baseline-v2.json` 退出码 `0`，全量 **29 套件 / 364 项门禁全绿**（严格棘轮 `arch_guard_tests` 19/19、`test-data-integrity.ps1` 58/58）、结构指标零退化（`main.rs` `46,383 → 15,664` 行、`SheetApp` 顶层字段 `528 → 28`、`Sheet::get_mut(r,c)` `3 → 0`、`ParkedDoc` 清零、`app_undo_push_raw_prod` `30 → 29`、`Msg::Hello` 14 项全登记锁定）、Core 19 项 + 5 组 Release 性能回归（30/30）+ App 5 项基准确认无代码性能退化；全仓体检同时将 2 项源于 M2 前 `ca3da5aa` 的存量无关 UI 失败用例记录于 `docs/architecture-baseline-v2.md` 供后续独立修复。

---

### M4.1　跨功能回归验收

[数据完整性门禁](../scripts/test-data-integrity.ps1) 按测试名核验 M4.1 的回归用例。日常 Gate、Release 和发版前检查都会运行这份清单。删除、改名、忽略或过滤掉必测用例都会使检查失败。

| 涉及的操作 | 验收条件 |
|---|---|
| 动态数组的清空、覆盖、保存和历史回放 | 普通输入和显式声明的动态公式都要覆盖。清锚点并清尾格样式后，正逆序回放都能恢复样式与派生归属。手动计算时覆盖尾格，保存重开仍保留用户输入。 |
| 协作广播、撤销与重做 | 合并、填充、排序和回放均按用户输入广播。已重新溢出的尾格发送空输入，接收端保留仍有效的派生结果。纯格式操作保留原数值作者，仍须通过锁与样式冲突检查。 |
| 异步替换与导入 | 导入结果仅归发起文档。按格式替换会复验变化的候选项。替换跨过 1,024 个命中和 16,384 个历史变更两条阈值后仍可正确撤销和重做，并保留并发写入的同值常量。 |
| 主动退出协作 | 关闭活动或后台标签、关窗、导航和退出房间时，正常连接的接收端能收到完整替换。退出前排空界面分片，网络发送队列和访客等待宿主确认共用每会话两秒上限。断线、拒写或超时可能无法交付。 |
| 受保护表粘贴 | 内容和格式分开校验。格式变化没有授权时整批拒绝，保留剪切源、目标和历史。可编辑格可粘贴纯值。获准仅粘贴格式时保留目标锁定和隐藏公式属性，列宽单独校验。 |
| AI 多表与混合写入 | 首次修改前逐格校验内容与格式权限。后续表拒绝时，本机、历史、样式表和协作端均无残留。 |
| 富文本复制与粘贴 | 复制时保存字符格式，按可见行、平铺和转置映射。相同文本也能独立撤销字符格式，粘贴值时清除字符格式。 |

## 四、所有开发与 AI 代理共同遵守的日常约束

1. **动工与合入前执行分级自动化门禁**：涉及核心模型、编辑入口、粘贴/填充、协作、AI 写入或 `main.rs` 改动时，合入前执行：
   ```powershell
   powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Metrics -CompareJson .\docs\architecture-baseline-m0.json -FailOnRegression
   powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Gate
   ```
   正式发版前执行全量 Go/No-Go 验收档位（配合 `scripts/publish.ps1` 内嵌的 `scripts/test-data-integrity.ps1`）：
   ```powershell
   powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\arch-baseline.ps1 -Mode Release -CompareJson .\docs\architecture-baseline-m0.json
   ```
2. **禁止新增同类架构债**：
   - 不新增 `Sheet::get_mut()` 生产调用；
   - 不在 `tx_exec.rs` 外新增绕过事务的裸 `.undo.push*` 或裸 `wb.dirty = true`；
   - 新功能优先放入独立子域模块，不把新的业务状态随意堆进 `SheetApp` 顶层字段；
   - 新功能如需同步协作，不再随手在 `Msg::Hello` 叠加临时布尔开关而不规划代际归属。
