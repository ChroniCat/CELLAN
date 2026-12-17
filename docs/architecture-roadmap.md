# CELLAN 架构治理路线图（M0 → M10）

> **历史基线**采用 `origin/main` 的 `5ab1f87859c8b8e87fdabf5b9480fdbeb571feab`（v1.99 + `drag-drop-images`）。M4.1 合入基线为 `d1966eded846d9f76e78f2f6b08cc6a61b2e4989`（数据完整性门禁扩至 103 项）。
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
                     │
                     ▼
        M4.1 跨功能回归验收（d1966ede，103 项数据完整性门禁）
                     │
                     ▼
        M5 跨模块语义统一与写入闭环（M5.1 → M5.2 → M5.3 → M5.4 → M5.5）
                     │
                     ▼
        M6 新增功能准入与防回流
                     │
                     ▼
        M7 多工作簿响应 · M8 大数据量计算 · M9 长时间稳定性 · M10 协作数据一致性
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
- 客户端发现签名验证通过且可安装的新版后，用户必须点击「立即更新」，无法跳过或转到后台继续编辑。重启前须处理未保存的修改，重启后新版生效。协议代际调整分三步发布。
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

### M4.1　跨功能回归验收（已于 `d1966ede` 合入）

> **合入记录**：M4.1 已于 `d1966ede`（`Merge codex/m41-boundaries into main`）合入主干，[数据完整性门禁](../scripts/test-data-integrity.ps1) 已由 58 项扩充至 **103 项**必测用例。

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

---

### M5 — 跨模块语义统一与写入闭环

**背景与目标**：M4.1 在真实跨功能边界上暴露了 7 类系统性脆弱点（动态数组派生尾格与真实输入混用、受保护表内容与格式权限分裂、大范围/阈值切换后的历史与广播分叉、多入口退出协作排空不一致）。M5 不靠零散补丁继续堵洞，而是以**5 个严格有序的子里程碑**建立跨模块的统一输入语义、类型态提交骨架、按家族一次性迁移、提交时定序的协作发送队列，以及跨入口/阈值等价矩阵与编译期边界收紧。

#### 施工顺序（经评审修订，严格按 M5.1 → M5.5 推进）

```text
M5.1 统一输入状态与属性语义（CellInputState / InputOrigin / authored_input / G4 守卫）
   │
   ▼
M5.2 统一提交骨架与类型态约束（PreparedEdit + CommitGuard / AccessRequirements / finalize_local_commit / TxCollabSync 穷尽解构 / trim 原型）
   │
   ▼
M5.3 按业务家族一次性迁入闭环（粘贴·剪切 → 填充 → 查找替换，每家族一轮完成权限+提交）
   │
   ▼
M5.4 CollabOutbox 与统一会话退出生命周期（提交序 ≡ CRDT 序 ≡ 发送序，统一五类退出排空）
   │
   ▼
M5.5 跨入口与算法阈值等价矩阵 + 编译期边界收紧（终验收题：trim_selected_cells）
```

#### M5.1 — 统一输入状态与属性语义（已完成，已于 `019b0857` 合入主干）
- **唯一事实源**：引入显式的 `CellInputState` 与 `InputOrigin` 语义抽象，将 `Sheet::authored_input` 确立为公式重算、撤销/重做、文件保存与协作同步的**唯一事实源**，清晰区分真实用户输入、派生动态数组溢出结果与空白格语义。
- **普通历史与压缩历史等价**：系统验证普通逐格增量历史（`Action` / `TxDelta`）与压缩 CoW 历史（`CowBatchAction`）在普通动态公式、显式声明动态公式、同值覆写、手动计算与自动计算组合下的正逆序回放严格等价。
- **G4 派生值误用守卫**：在 `arch_guard_tests.rs` 落地基于词法引擎的 **G4 静态架构守卫**（非空壳正则/放水白名单），自动拦截生产代码中以裸 `get()`/`value()` 替代 `authored_input` 读取用户输入的回流风险，并接入严格棘轮 `CELLAN_ARCH_STRICT_RATCHET=1`。

**M5.1 验收标准**（实测汇总：`codex/m5-input-semantics` `edc81dc2`；`model.rs` `InputOrigin`/`CellInputState`、`undo.rs` 普通/压缩历史等价、`cell_edit.rs` & `collaboration/events.rs` 广播审计收口、`arch_guard_tests` 严格棘轮 `19 → 20` 项全绿、`m5_input_semantics` 6/6 全绿并接入 `scripts/test-data-integrity.ps1`）：
- [x] `InputOrigin` / `CellInputState` 落地，`Sheet::authored_input(r, c)` 直接委托 `input_state(r, c).input` 保持唯一事实源；`style_of` 与 `explicit_style_of` 成对语义清晰无冗余。
- [x] `Entry::Tx` / `Entry::Cells` 与压缩 `Entry::CowBatch` 在普通/显式动态数组、同/异值覆写、纯样式、正反向冲突与手动/自动计算下严格等价（`crates/core/tests/m5_input_semantics.rs` 6/6 全绿）。
- [x] G4 守卫 `collab_broadcast_must_use_authored_input_ratchet` 落地（0 容忍基线，覆盖全仓 `>= 8` 处生产广播点并自带词法单测），`CELLAN_ARCH_STRICT_RATCHET=1 arch_guard_tests` 20/20 全绿。

#### M5.2 — 统一提交骨架与类型态约束（已完成，已于 `019b0857` 合入主干）
- **类型态 `PreparedEdit` + `CommitGuard`**：
  - 将批量写入预检令牌演进为类型态 `PreparedEdit`（内部字段对 `tx_exec.rs` 外严格私有，只能通过 `prepare_*` 构造，调用方在编译期无法伪造或跳过预检）；
  - 令牌内嵌 `CommitGuard`，绑定 `doc_uid` 与目标工作表 `sheet_identity`（以及规划新建表名守卫），在 `commit` 阶段强制二次核验，根除异步任务、切标签或删/移表后的错位写入。
- **轻量 `AccessRequirements` 权限查询契约**：
  - 支持稀疏坐标与连续矩形范围的混合声明：内容写坐标/矩形、`format_cells` 独立坐标/矩形或整表布尔标记、`format_rows`/`format_cols`/`edit_objects`、以及剪切源清除（`source_clear` 坐标/矩形及源表格式权限）；
  - **严禁将百万行/整列选区物化为百万格坐标数组**：矩形权限检查复用稀疏锁定索引（`local_locked_count`）与 `O(活跃锁)` 矩形锁冲突查询（`host_lock_conflict_rect` + 本地租约表），并统一复用 `preflight_cell_write_access` 与 `write_preflight_on_op`，供 M5.3 粘贴、填充与替换直接接入。
- **唯一本地提交出口 `finalize_local_commit`**：
  - 统一接管无变化严格 no-op 拦截（不入撤销栈、不标 `wb.dirty`、不加 `doc_gen`、不广播、不重算）、`Entry::Tx` 撤销入栈（`push_tx`）、修订日志采样、`wb.dirty` / `doc_gen` / `last_edit`、延迟与立即重算（`RecalcScope`）、渲染与依赖缓存失效、以及协作载荷分发；
  - 硬保证 `TxDeliveryState::RemoteApplied` 绝不入本地撤销栈、绝不触发回环广播；
  - 将 `tx_exec.rs` 既有本地 `TxCommit` 提交入口（`commit_prepared_cell_batch_tx`、`execute_local_tx_with_recalc`、`commit_meta_tx`、`commit_rich_cell_batch_tx`、`commit_chart_tx`、`commit_pivot_tx`、`commit_structure_tx`）统一收口到 `finalize_local_commit`，消除重复的副作用拼装。
- **`TxCollabSync` 无通配穷尽解构消费**：
  - 明确区分线上传输载荷（`cells`、`styles`、`meta`、`rich`）与所有权/诊断元数据（`overwritten_spills`）；
  - 在 `broadcast_tx_collab_sync` 中强制使用无 `..` 通配符的穷尽解构：
    `let TxCollabSync { cells, styles, meta, rich, overwritten_spills } = sync;`
    编译期强制显式处理 `styles`/`cells`/`meta`，校验并兜底覆盖 `overwritten_spills` 与剥离富文本坐标，对富文本新增 run 明确声明房间事务通道策略，杜绝任何字段被静默吞掉。
- **`trim` 批量值变换原型端到端验收**：
  - 提供基于 `PreparedEdit` + `finalize_local_commit` 的稀疏值/文本变换入口（`execute_cell_batch_edit` / `execute_cell_value_transform` / `execute_text_transform_in_rect`），按 `Sheet::authored_input` 扫描矩形内非空真实输入而不误改派生尾格；
  - 在 `tx_exec::tests` 中以 5 行以内业务代码实现 `trim` 原型，验证受保护表拒写零残留、协作锁冲突拒写零残留、无变化文本严格 no-op、动态数组安全与尾格覆写、Undo/Redo、真实 TCP 双端收敛、`CommitGuard` 防漂移以及 `RemoteApplied` 零回环。

**M5.2 验收标准**（实测汇总：`codex/m5-commit-spine` `cb06c81c`；`tx.rs` 3/3 + `tx_invariants` 15/15、`tx_exec::tests` 16/16、`ai_sandbox::host_ops::unit_tests` 12/12 全绿，关键 M5.2 回归接入 `scripts/test-data-integrity.ps1`）：
- [x] `PreparedEdit`（含 `PreparedCellBatch` 兼容别名）字段私有不可伪造，绑定 `CommitGuard`（`doc_uid` + `sheet_identity`/规划表名）并在提交前复验防漂移。
- [x] `AccessRequirements` 轻量支持稀疏坐标与百万行矩形范围及 `format_cells`/`format_rows`/`format_cols`/`edit_objects`/`source_clear`，零坐标物化开销。
- [x] `finalize_local_commit` 收口 `tx_exec.rs` 全部 `TxCommit` 本地提交入口，`broadcast_tx_collab_sync` 无 `..` 穷尽解构 `TxCollabSync` 全部 5 个字段并保证 `RemoteApplied` 零入栈、零回环。
- [x] 4 行 `trim` 验收原型及 `execute_cell_value_transform` 全覆盖受保护表拒写零残留、协作锁冲突零残留、严格 no-op、动态数组+Undo/Redo+真实 TCP 双端收敛。

#### M5.3 — 按业务家族一次性迁入闭环（已完成，三家族一轮闭环落地）
- **迁移顺序**：**① 粘贴 / 剪切家族 → ② 填充家族 → ③ 查找与替换家族**。
- **一轮闭环原则**：每个业务家族在单轮改造中同时完成「统一 `AccessRequirements` 权限计划 + 统一 `PreparedEdit` / `finalize_local_commit` 提交出口」，避免先改权限再改提交导致的二次翻修与中间态语义漂移。
- **高性能路径保护**：大范围稀疏粘贴、整列格式复制、CoW 批量快照与异步分片替换沿用原有稀疏/区间/CoW 策略，仅将权限声明与提交终结器接入统一闭环。

**M5.3 验收摘要（实测汇总：`codex/m53-paste-family` `e4d3f75c`、`codex/m53-fill-family` `c66e4cfa`、`codex/m54-outbox-replace` `3c8776ab` + M5.5 集成去重与富文本撤销等价补齐；`clipboard/*`、`column_clip.rs`、`fill_ops.rs`、`find_navigation.rs`、`find_replace.rs`、`wps_menus.rs`、`wps_tools.rs` 裸 `undo.push*` 全部清零）**：
- [x] 粘贴 / 剪切家族完成一轮权限计划 + 提交闭环迁移（`clipboard/*` + `column_clip.rs` 接入轻量 `AccessRequirements`/`preflight_access` 与统一 `tx_exec` 出口，裸 `undo.push*` / 裸 `wb.dirty` 彻底清零；`m53a_*` 3/3 接入数据完整性门禁）。
- [x] 填充家族完成一轮权限计划 + 提交闭环迁移（`fill_ops.rs` 保持 0 `SheetApp` 引用，裸 `undo.push*` 9→0、裸 `wb.dirty` 7→0、`wb.sheet_mut` 26→12；同步收口 `wps_menus.rs`/`wps_tools.rs` 遗留填充出口并补齐填充覆写富文本撤销恢复；`m53b_*` 4/4 接入数据完整性门禁）。
- [x] 查找与替换家族完成一轮权限计划 + 提交闭环迁移（单格/同步全部/异步 `>= 1,024` 全部替换统一接入 `AccessRequirements` + `ReplacementGuard`/`CommitGuard` 与 `tx_exec` 出口，补齐大小批全部替换一致的富文本条件剥离、`rich_dirty`/`display_style_revision` 同步与撤销恢复，裸 `undo.push*`/`wb.dirty` 彻底清零；`m53c_*` 2/2 接入数据完整性门禁）。

#### M5.4 — `CollabOutbox` 与统一会话退出生命周期（已完成）
- **文档/会话级发送队列**：建立零 `SheetApp` 依赖的按文档会话隔离队列 `crates/app/src/collab_outbox.rs`（`COLLAB_OUTBOX_FRAME_BUDGET = 8_192`，已加入 `M2_ZERO_SHEET_APP_MODULES`），收拢单元格、样式、合并、元数据与批注同步出口，彻底移除 `find_jobs.replace_broadcast` 并按 `(doc_uid, session_id)` 隔离防串扰。
- **强制提交时确定单调 Lamport 时间戳顺序**：**提交序 ≡ CRDT 序 ≡ 发送序**。所有可协作本地变更（手工编辑含自动样式与 `Ctrl+Enter`、`CellStyleHost`/`ReviewSecurityHost` 样式与合并、粘贴、填充、AI、查找替换、`trim_selected_cells`）在提交点同步签发单调递增 Lamport `ts` 与不可变 `authored_input` 快照并按严格 FIFO 入队，帧排空仅消费已定序不可变分片，根除跨帧编辑与样式广播倒挂乱序。
- **统一会话退出排空生命周期**：将关闭活动标签、关闭后台标签、主动退出房间、关闭窗口与导航/切换文档五类退出路径收口至 `collaboration/session.rs` 唯一三阶段状态机（`CollabOutbox → Net → 访客 ACK`，共享 `DEFAULT_EXIT_FLUSH_TIMEOUT = 2s` 上限，如实返回 `Delivered` / `TimedOut { remaining_ops }` / `Disconnected` / `Rejected` / `NoSession`），并由词法级 **G6 守卫**锁死。

**M5.4 验收摘要（实测汇总：`collab_outbox` 7/7 全绿、G6 守卫 `collab_voluntary_exit_must_use_unified_session_exit_ratchet` 及其自测全绿并全部接入 `scripts/test-data-integrity.ps1`）**：
- [x] 文档/会话级 `CollabOutbox` 落地并强制满足 **提交序 ≡ CRDT 序 ≡ 发送序**（含实时 TCP 跨帧并发防倒挂与 `T-1/T/T+1` 分帧预算验证）。
- [x] 五类退出路径统一至有界超时排空状态机并通过多端并发/断开/拒写/超时回归，G6 词法守卫零绕过锁死。

#### M5.5 — 跨入口与算法阈值等价矩阵 + 编译期边界收紧（已合入，后续复核见下文）
- **跨入口语义等价矩阵**：`crates/app/src/m5_equivalence_tests.rs` 实测验证「手工编辑 / 粘贴 / 选择性粘贴 / 填充 / AI `set_cells` / AI 沙箱 `wb_set_cells` / 查找单格替换 / 查找全部替换 / `trim_selected_cells`」共 9 路入口在统一初始态 `S0 → S1 → S2(≡S0) → S3(≡S1)`、动态数组溢出尾格覆写、有效/显式样式与富文本 runs、XLSX 保存重开往返、真实 TCP 双端收敛，以及三类拒绝原子性（受保护表内容拒写、受保护表格式拒写、协作锁冲突）零残留上的严格等价（测试同时暴露并一并修复 `fill_ops`/`wps_tools`/`wps_menus` 与 `Replace All` 两处富文本撤销等价缺陷）。
- **算法阈值 `T-1 / T / T+1` 边界等价验证**：全部直接引用生产源码命名常量（零硬编码魔数），覆盖 `ASYNC_REPLACE_THRESHOLD (1,024)`、`COLLAB_OUTBOX_FRAME_BUDGET (8,192)`、`COW_BATCH_THRESHOLD (16,384)`（含大范围粘贴溢出尾格恢复与异步替换并发同值常量覆写保留）、`SYNC_RECALC_CELL_THRESHOLD (2,000)` 与 `STYLE_PALETTE_CHUNK_ITEMS (4,096)` 五大阈值三点等价回归。
- **编译期边界收紧与棘轮锁定**：收紧 `tx_exec.rs`（`CommitGuard`、`PreparedEdit`/`ReplacementGuard`/`PreparedReplacement` 全字段及 `finalize_local_commit`/`broadcast_tx_collab_sync`/`prepare_cell_batch_edit`/`commit_prepared_edit`/`commit_action_with_refs_and_sync` 严格私有）与 `collab_outbox.rs`（`CollabOutbox`/`OutboxChunk` 全字段严格私有）；新增 `m5_migrated_families_and_visibility_boundary_ratchet` 守卫锁死可见性与已迁移家族零回流，`CELLAN_ARCH_STRICT_RATCHET=1 arch_guard_tests` 升级至 **23/23 全绿**。
- **最终架构验收题**：产品级命令 `trim_selected_cells` 落地并接入真实功能区「数据 → 财务与行政 → 表格工具 → 去除首尾空格」（`customUI.xml` `TrimSpaces` + `ribbon/actions.rs`），业务核心仅十余行代码直接委托 `execute_text_transform_in_rect(s)`，零手写保护/锁/撤销/脏标记/重算/广播样板代码，端到端通过多选区、溢出尾格安全、受保护表/协作锁原子拒写、严格 no-op、Undo/Redo、XLSX 往返及与 `CollabOutbox` 积压分片并发的真实 TCP 双端收敛验证。
- [x] 五大入口 + `trim_selected_cells` 等价矩阵与五大生产常量 `T-1 / T / T+1` 阈值边界回归全绿（`m5_equivalence_tests` 7/7 全绿并接入 `scripts/test-data-integrity.ps1`）。
- [x] `crates/app` 受控可变访问边界收紧与存量棘轮压降验收通过（`raw_undo_push 29→12`、`raw_wb_dirty 144→122`、`wb.sheet_mut 422→405`，严格棘轮 23/23 全绿）。
- [x] 产品级「批量去首尾空格（`trim_selected_cells`）」完成功能区接入与端到端架构终验收。

#### M5 明确不做的事项（永久边界约束）
1. **不搞目录大拆**：维持现有 `sheetcore` / `app` 双 crate 与稳定子域文件布局，不做无业务收益的大规模文件搬迁与目录重构。
2. **不做巨型编辑器**：不把手工输入、剪贴板粘贴、拖动填充、查找替换与 AI 代理合并为单一臃肿状态机；统一的是“输入事实源、权限预检契约、提交终结出口与协作发件顺序”。
3. **不堆零散 helper**：禁止继续为单点 bug 追加绕过主干的临时补丁函数；新逻辑必须落在类型态契约、声明式权限与统一提交骨架中。
4. **不牺牲 CoW / 稀疏 / 分帧性能**：保留列式分页稀疏存储、CoW 批处理历史、区间扫描与分帧调度，严禁将大范围操作展开为百万格重型对象；继续执行 Release 性能预警线（耗时退化 >10%、内存增长 >15%）。
5. **不放宽棘轮**：严格棘轮（`CELLAN_ARCH_STRICT_RATCHET=1`）、数据完整性门禁、零新增编译器警告与零新增 `#[ignore]` 只能收紧，绝不临时豁免或回退上限。

#### M5 合入时的治理指标（历史快照，覆盖范围以后续复核为准）

| 治理维度 | M4.1 基线（`d1966ede`） | M5.1+M5.2 基线（`019b0857`） | M5 终态实测（`codex/m5-arch-closure`） | 验证方式 |
|---|---|---|---|---|
| 数据完整性门禁（`scripts/test-data-integrity.ps1`） | 103 项全绿 | 118 项全绿（+15 项） | **143 项全绿**（+25 项 M5.3–M5.5；0 失败 / 0 忽略） | `scripts/test-data-integrity.ps1` |
| 静态架构守卫（`arch_guard_tests`，严格棘轮） | 19/19 全绿 | 20/20 全绿（+G4） | **23/23 全绿**（新增 G4、G6 与 M5.5 防回流/可见性锁守卫） | `CELLAN_ARCH_STRICT_RATCHET=1` |
| 全量 Gate 门禁（`arch-baseline.ps1 -Mode Gate`） | 29 套件全绿 | 29 套件全绿 | **29 套件 / 481 项测试全绿**（0 失败） | `arch-baseline.ps1 -Mode Gate` |
| `Sheet::get_mut(r, c)` / `SheetApp` 字段 / `impl` 文件 | `0` / `28` / `85` | `0` / `28` / `85` | **`0` / `28` / `85`**（0 新增顶层字段、0 新增 `impl SheetApp` 文件、`main.rs` `15,664 → 15,649`） | `arch-baseline.ps1 -Mode Metrics` |
| 派生值与真实输入语义 | 部分路径直接读 `get()`/`value()` | `CellInputState`/`InputOrigin` + G4 | **已闭环**：`authored_input` 唯一事实源 + G4 零容忍词法守卫 + 全入口等价矩阵验收 | M5.1 / M5.5 测试 + G4 守卫 |
| `tx_exec.rs` 本地提交出口与可见性边界 | 多处重复拼装副作用；`TxCollabSync` 未穷尽解构 | `PreparedEdit`+`CommitGuard` / `finalize_local_commit` / 穷尽解构 | **已收紧锁死**：去重统一 `tx_exec` 出口、全核心类型态字段与私有出口编译期+词法双重锁死 | M5.2 / M5.5 守卫与编译期检查 |
| 权限预检与三家族闭环迁移 | 粘贴/填充/替换分散校验 | `AccessRequirements` 骨架就绪 | **三家族全部闭环**：粘贴/剪切、填充、查找替换零百万行物化并清零全部裸 `undo.push*`/`wb.dirty` | M5.3a/b/c + M5.5 等价与拒写测试 |
| 协作发送顺序与会话退出 | 散落多处发件箱，异步提交与时钟解耦 | 待 M5.4 落地 | **已闭环**：零 `SheetApp` `CollabOutbox`（全入口提交序≡CRDT序≡发送序）+ 五类统一退出 2s 有界状态机 + G6 守卫 | M5.4 + M5.5 并发/断开回归 |
| `app` 裸写棘轮（`raw_undo_push` / `raw_wb_dirty` / `wb.sheet_mut`） | `29` / `144` / `422` | `29` / `144` / `422` | **`12 (-17)` / `122 (-22)` / `405 (-17)`**（已迁移 M5.3/M5.4 家族永久 0 豁免） | `arch-baseline.ps1 -Mode Metrics -FailOnRegression` |
| 编译器警告与 Release 性能基线 | `sheetcore <= 55`、`app <= 439`；v2.00 基线全绿 | `sheetcore 55`、`app 439` | **`sheetcore 55`、`app 439`（0 新增警告、0 新增 `#[ignore]`）**；Core 19 + 5 组 Release 回归（30/30）+ App 5 项基准零代码退化（热态复测 `cold_init=3.11ms`、`recalc_narrow=8.98ms`、`delta_save=121.22ms`、`styles_3000=19.05ms`） | `cargo test` + `arch-baseline.ps1 -Mode Release` |

---

#### M5 合入后复核（基于 `d8a70fb4`）

上表记录合入时的测试范围。新增入口需验证下列行为，单靠统计写入点或检查函数名无法证明入口等价。

* **输入和回放**　查找可以匹配显示结果。生成历史、恢复粘贴或填充选项、发送协作编辑时，使用 `input_state` / `authored_input` 区分常量、声明和派生尾格。向尾格写入同值常量会改变所有权，空白写入则保留尚未被覆盖的派生值。异步替换提交前需复核坐标、所有权及影响重做的样式。
* **写入范围**　通过 `preflight_access` 分别申报目标内容、格式和剪切清源。稀疏坐标与矩形共同决定是否完整覆盖数组公式，内容检查同时覆盖原生和外部透视表。仅格式操作独立检查格式权限和协作锁。多表操作先检查全部目标，再写入第一张表。
* **提交与历史**　普通批量写入走 `PreparedEdit`。大范围替换、稀疏粘贴和带元数据的操作保留各自的执行方式，必须满足同样的拒写、无变化、撤销和提交顺序约束。单次粘贴携带的列宽和单元格一同撤销，出现冲突时保留历史。
* **协作顺序**　可延迟的元数据由 `enqueue_collab_sheet_meta` 入队。批注、布局、筛选等需要当场判断发送结果的入口调用 `send_ordered_sheet_meta`，先派发旧队列，保留同步拒绝和回滚语义。结构操作也先派发已排队编辑。收到远端结构变化时，仅映射尚未派发的内容。局部位移导致冲突时隔离相交编辑并重新同步。
* **网络边界**　退出的两秒预算包含排队时间。访客单元格和样式分别检查确认水位和未确认样式数。普通合并及部分元数据没有逐条确认，写出成功不能证明对端已持久化。

新增复现用例以 `m5_audit_` 开头，随 `scripts/test-data-integrity.ps1` 执行。运行 `scripts/arch-baseline.ps1 -Mode Gate` 时同时检查数据完整性和严格架构守卫。

---

## M6 新增功能准入与防回流

新增功能从[开发入口索引与验收流程](feature-development-guide.md)开始。五项能力分别由仓库规范、选区命令的窄接口、按 Git 变更位置检查的架构守卫、参数化编辑契约、Windows 合入工作流承担。大小写、数值乘除和数字格式三个功能共用同一执行边界。M5 的历史指标保留作对照，日常准入以当前代码和测试清单为准。

## M7–M10 性能与可靠性

M6 继续约束编辑入口。下列四项是贯穿开发、合入和发版的维护责任，可以同时适用。按[性能与可靠性准入](performance-governance.md)选择场景、指标和证据，具体测法见[多文件共享性能回归](shared-performance.md)。

| 范围 | 评审要回答的问题 | 验证方向 |
| --- | --- | --- |
| M7 多工作簿响应 | 前台输入能否及时处理，后台文件是否仍能同步和计算？ | 同时加入共享、连续切页、后台堆积后恢复 |
| M8 大数据量计算 | 局部改动触及多少无关数据，结果是否正确？ | 依赖与缓存失效、访问单元格或数据块数量、全量对照 |
| M9 长时间稳定性 | 反复开关文件后资源能否回落，卡死能否被发现？ | 关闭与取消、重复操作后的资源趋势、独立监测 |
| M10 协作数据一致性 | 哪些输入已获确认，哪些修改已落盘？ | 并发冲突、重连和接任、保存重开与新成员加入 |

第一阶段确立开发和评审规则。第二阶段在合入和发版流程接入[性能成绩单](performance-governance.md#性能成绩单)，校验必测样本，分别与固定基准和稳定版对比。第三阶段统一[多工作簿调度与内存释放](performance-governance.md#多工作簿任务调度与内存释放)，在慢帧日志中记录排队、结束、撤回和释放。后续按长时间测试、协作故障模拟、大表专项优化推进。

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
