# CELLAN 公式差分测试 Bug 全量分诊与零冲突并发拆分组方案

- **生成时间**：2026-12-06（Asia/Shanghai）
- **代码基线**：worktree `F:\finance-native-sheets-ready\.worktrees\formula-diff-testing`（分支 `codex/formula-diff-testing`，最新提交 `a8933156`）
- **数据来源**：`work\formula_diff\summary.json`、`work\formula_diff\corpus\book_*\com_verified.jsonl`、`work\formula_diff\matrix\diff_records.jsonl`、`work\formula_diff\fuzz\diff_records.jsonl`、`work\formula_diff\fuzz\shrink\minimized_bugs.json`
- **分诊总量**：**461 项**（100% 全量覆盖、零遗漏、零重复计数）
  - 真实工作簿 Corpus (b)：**6 项** `CELLAN_BUG`（全部非 locale）
  - 全函数边界矩阵 Matrix (c)：**448 项** `CELLAN_BUG`（423 非 locale + 25 locale 敏感）+ **1 项** `PRECISION_WARN`（`PPMT`）
  - 语法 Fuzzer (d)：**6 项** `CELLAN_BUG`（全部非 locale，已缩减为 2 个独立根因：`DATE(1900,0,31)`×5、`ISOWEEKNUM(1)`×1）

---

## 1. 总览：4 个互不重叠文件归属组（零写冲突并发方案）

| 分组 | 独占 Rust 文件归属（严格不重叠） | Corpus (6) | Matrix (448+1) | Fuzz (6) | **合计 (461)** | 非 locale / locale | 涉及冻结核心函数数 |
|---|---|---:|---:|---:|---:|---:|---:|
| **Group A (`core-eval`)** | `mod.rs`, `func_id.rs`, `eval_steps.rs`, `compiled.rs`, `lookup_cache.rs`, `scalar_batch.rs`, `conditional_index.rs`, `criteria_ranges.rs`, `value.rs`（注：`OP_CONCAT` 另涉及 `crates/core/src/model.rs:166`） | **6** | **40** (5 函数/运算符) | 0 | **46** | 46 / 0 | 3（`VLOOKUP/HLOOKUP/MATCH`）+ `SUBTOTAL` |
| **Group B (`functions-rs`)** | `functions.rs`, `dist.rs`, `number_text.rs`, `byte_text.rs`, `text_positions.rs`, `casing.rs`, `width.rs`, `ansi.rs`, `ansi/zh_sg_width.rs` | 0 | **76** (30 函数，含 1 `PREC_WARN`) | **5** (`DATE`) | **81** | 81 / 0 | 31（全部命中冻结核心！） |
| **Group C (`extra-rs`)** | `extra.rs`, `extra/*.rs` | 0 | **315** (98 函数) | **1** (`ISOWEEKNUM`) | **316** | 291 / 25 | 86 |
| **Group D (`array-rs`)** | `array.rs`, `array_prefix.rs`, `grouped.rs` | 0 | **18** (9 函数) | 0 | **18** | 18 / 0 | 2（`MMULT`/`GETPIVOTDATA`） |
| **总计** | **4 组文件完全隔离** | **6** | **449** (142 项) | **6** | **461** | **436 / 25** | — |

> **关键发现（以少治多）**：全部 461 项并非 461 个零散 bug，而是高度收敛于 **7 个系统级公共根因**（修复这 7 处即可一次性清零 **>300 项**！）：
> 1. **`func_id.rs:273` `preserves_scalar_reference()` + `mod.rs:11877` 漏列函数**（Group A 拥有）：导致单格引用（`Data!$B$3`/`$B$18`/`$B$23`/`$B$33`/`$B$34`）被当作字面量 `Arg::Val` 强转，影响 `PERCENTILE*`/`QUARTILE*`/`TRIMMEAN`/`LARGE`/`SMALL`/`RANK*`/`PERCENTRANK*`/`NPV`/`IRR`/`MIRR`/`FREQUENCY`/`Z.TEST`/`F.TEST`/`PERCENTOF` 等 **~75+ 例**。
> 2. **`extra.rs:60` `paired_numbers()` 空白单格 vs 区域报错码**（Group C 拥有）：同时影响 `functions.rs`（`CORREL`/`SLOPE`/`INTERCEPT` 6 例）与 `extra.rs`（`COVAR*`/`FORECAST*`/`PEARSON`/`PROB`/`RSQ`/`STEYX`/`SUMX*`/`T.TEST`/`TTEST`/`CHISQ.TEST`/`CHITEST`/`F.TEST`/`FTEST` ~36 例），合计 **~42 例**。
> 3. **ATP / 金融日期函数拒绝 `FValue::Bool` 单元格引用**（Group C `extra.rs:577 date_num` + Group B `NETWORKDAYS`/`GCD`/`LCM`）：影响 22 个函数合计 **~50+ 例**。
> 4. **`extra.rs:4699` `coupon_days()` / `coupon_frame()`**：`basis=2,3` 计息期分数误差（`PRICE`/`YIELD`/`DURATION`/`MDURATION` 20 例）+ `settlement=0` 拒绝（`COUP*` 15 例），合计 **35 例**。
> 5. **`mod.rs:7202-7550` & `functions.rs:4062-4150` 查找优先级与二分算法**：`VLOOKUP`/`HLOOKUP`/`MATCH` 合计 **38 例**。
> 6. **`extra.rs:24` `cum()` 空白格判 `true`**（7 例）+ **`extra.rs:1875` `COT/COTH/CSC/CSCH` 零输入 `#NUM!->#DIV/0!`**（16 例）+ **`extra.rs:2981` `WRAPCOLS/WRAPROWS`**（16 例）。
> 7. **1900 日期下界与 ISO 周数**：`functions.rs:4456` `DATE(1900,0,31)` + `EDATE`/`EOMONTH`（9 例，含 5/6 Fuzzer）+ `extra.rs:3410` `ISOWEEKNUM(1)`（3 例，含 1/6 Fuzzer）。

---

## 2. 跨文件共享 Helper 归属与零冲突接口契约（必读）

4 位并发修复 worker 必须遵守以下边界契约，**严禁跨组编辑他组文件**：

| 共享符号 / 路径 | 实际定义文件 | 独占归属组 | 跨组调用方 | 零冲突契约 |
|---|---|---|---|---|
| `FuncId::preserves_scalar_reference` + `Calc::function_args` | `func_id.rs:273`, `mod.rs:11877`, `eval_steps.rs:747` | **Group A** | 间接影响 Group B/C 全部统计/财务函数 | Group A 新增辅助方法（如 `preserves_scalar_reference_name(id, name)`）同时覆盖 `FuncId::Other` 下的 `extra.rs` 函数，**不改** `Arg` 枚举签名；Group B/C 只需按 `Arg::Range` 语义处理空数值集错误码即可。 |
| `FValue::to_number` / `Arg::numbers` | `value.rs:278`, `mod.rs:2270` | **Group A** | Group B/C/D 全局调用 | **严禁全局改 `FValue::to_number()` 拒绝 `Bool`**（会大面积破坏 14,737 冻结核心中 `=TRUE+1` 等常规强转！）；ATP 拒布尔必须由 Group B/C 各自在局部私有 helper 中实现。 |
| `functions::{num, opt_num, int_arg, date_val, date_arg, first_numbers, numbers}` | `functions.rs:17-211` | **Group B** | `extra.rs:8-11` 导入 | **保持全部 `pub(crate)` / `pub(super)` 签名与默认语义稳定**；`CEILING`/`FLOOR` 显式空参修复在 `functions.rs:2739-2765` 局部处理，勿擅改 `opt_num` 破坏 `extra.rs` 省略参数语义。 |
| `extra::paired_numbers` | `extra.rs:60` | **Group C** | `functions.rs`（`CORREL`/`SLOPE`/`INTERCEPT`） | 由 **Group C 独占修改** `extra.rs:60`，保持返回类型 `Result<(Vec<f64>, Vec<f64>), ErrKind>` 不变；Group B 不需为 `CORREL`/`SLOPE`/`INTERCEPT` 改 `functions.rs`。 |
| `VLOOKUP`/`HLOOKUP`/`MATCH` 双路径 | `mod.rs:7165-7550` & `functions.rs:4062-4150` | **Group A 主责**，Group B 镜像对齐 | 表区域走 `mod.rs`，数组常量/动态结果走 `functions.rs` | 两组统一遵循同一语义：先查键（精确/二分近似）→ 未命中返 `#N/A` → 命中后再校验 `col_idx`/`row_idx` 范围（`<1` 返 `#VALUE!`，`>limit` 返 `#REF!`）；`col_idx` 为不可转换文本/错误时先校验（注意核心 `SEM-VLOOKUP-0098/0099` 与 `SEM-HLOOKUP-0089/0090` 键 `1` 是命中的，仍返 `#VALUE!`！）。 |
| `try_eval_sorted_stat` / `try_eval_db_with_formula_criteria` | `mod.rs:9747`, `mod.rs:12974` | **Group A** | 仅对 `area >= 64` 或公式条件表触发 | 本轮单格矩阵用例 `area == 1 < 64` 均走 `functions.rs`/`extra.rs`，但 Group A 可同步核对大区路径与 B/C 口径一致。 |
| `crate::model::format_number` | `crates/core/src/model.rs:166` | **Group A**（若纳入 `OP_CONCAT`） | `value.rs:269`、`functions.rs:1596`、`extra.rs:638` | `OP_CONCAT`（`1e-12` 串化为 `0.000000000001`）需谨慎评估 `format_number` 对全仓显示与 14,737 核心的影响；**建议优先聚焦 `formula/` 内 45 项，该 1 例由 Group A 在跑完 17,579 基线确认无回归后再决定是否改 `model.rs:166`**。 |

---

## 3. 各 Group 精确 Bug 清单与源码行号

### 3.1 Group A (`core-eval`) — 共 **46 项**（6 Corpus + 40 Matrix，全部非 locale）

**文件归属**：`mod.rs`, `func_id.rs`, `eval_steps.rs`, `compiled.rs`, `lookup_cache.rs`, `scalar_batch.rs`, `conditional_index.rs`, `criteria_ranges.rs`, `value.rs`（可选 `crates/core/src/model.rs:166`）。

#### A-1. 真实工作簿 Corpus 实锤 Bug（6 项）

| 工作簿 / 位置 | 数量 | 公式 | CELLAN | 期望 (缓存 & WPS) | 精确定位与根因 |
|---|---:|---|---|---|---|
| `01_formula_engine.xlsx` `嵌套与长公式!C12` + 下游 `F12` | 2 | `=1+1+1+...+1`（4,096 项连加，8,192 字符） | `#VALUE!`（`F12`→`"ERROR"`） | `4096`（`F12`→`"PASS"`） | **`mod.rs:200` `const MAX_AST_HEIGHT: usize = 256;`**。左结合二元加法链 AST 高度为 4,095 触发高度上限拦截。修复方向：对左结合平面二元链改为迭代构建/求值/显式迭代 `Drop`（或扁平 `Vec` 折叠/提高非嵌套二元链高度限制并防栈溢出）。 |
| `货柜跟踪表.xls` `货柜跟踪表!D15,I15` & `码数数据（2026.2.8日更新）!D6816,I6816` | 4 | `=SUBTOTAL(9,#REF!,#REF!,...)`（及下游 `=D15-G15`） | `#VALUE!` | `#REF!` | **`mod.rs:11740-11745` `Calc::summary_argument()`**。当参数为字面 `Node::Error(ErrKind::Ref)` 时，`resolve_node_rect` / `resolve_range_node` 失败后命中 `None if require_ref => Err(ErrKind::Value)`，将 `#REF!` 覆盖为 `#VALUE!`。应先判断 `Node::Error(e)` 并原样返回 `Err(*e)`。 |

#### A-2. 公共基础设施解锁项（为 Group B & C 扫清 ~75+ 单格引用 Bug）
- **`func_id.rs:273` `preserves_scalar_reference()` + `mod.rs:11877` `function_args()` + `eval_steps.rs:747`**：
  将以下所有“单元格引用与直接字面量强转口径不同”的函数加入单格引用保留白名单（对 `FuncId::Other` 按函数名判断）：
  - `functions.rs` 函数：`NPV`, `LARGE`, `SMALL`, `PERCENTILE`, `PERCENTILE.INC`, `QUARTILE`, `QUARTILE.INC`, `RANK`, `RANK.EQ`, `SUMPRODUCT`, `GCD`, `LCM`；
  - `extra.rs` 函数：`PERCENTILE.EXC`, `QUARTILE.EXC`, `TRIMMEAN`, `PERCENTRANK`, `PERCENTRANK.INC`, `PERCENTRANK.EXC`, `RANK.AVG`, `IRR`, `MIRR`, `FREQUENCY`, `Z.TEST`, `ZTEST`, `F.TEST`, `FTEST`, `PERCENTOF`, `ARRAYTOTEXT`, `TEXTSPLIT`, `WRAPCOLS`, `WRAPROWS`, `MULTINOMIAL`, `DCOUNT`, `DCOUNTA`, `FORECAST.ETS`, `FORECAST.ETS.CONFINT`, `FORECAST.ETS.SEASONALITY`, `FORECAST.ETS.STAT`。

#### A-3. Matrix 差分 Bug（40 项）

| 函数 | 数量 (非locale/locale) | 冻结核心用例 | 实现位置 | 代表公式 | CELLAN | Excel / WPS | 差异签名与根因备注 |
|---|---:|---:|---|---|---|---|---|
| `VLOOKUP` | 23 (23/0) | 110 | `mod.rs:6137,7202 + functions.rs:4062` | `=VLOOKUP("Missing",Data!$O$2:$R$11,-1,FALSE)` | `#VALUE!` | E:`#N/A` / W:`#N/A` | `error:#VALUE!_vs_#N/A`×12; `error:#REF!_vs_#N/A`×9; `error:#VALUE!_vs_#REF!`×1; `number_diff`×1 — 缺键时先验 col_idx(-1/5) 误报 #VALUE!/#REF! 而非 #N/A(21例)；未排序近似查找需对齐二分语义(1例)；col_idx="" 错误优先级(1例) |
| `HLOOKUP` | 13 (13/0) | 92 | `mod.rs:6137,7202 + functions.rs:4062` | `=HLOOKUP("Miss",Data!$O$20:$S$22,4,FALSE)` | `#REF!` | E:`#N/A` / W:`#N/A` | `error:#REF!_vs_#N/A`×6; `error:#VALUE!_vs_#N/A`×6; `error:#VALUE!_vs_#REF!`×1 — 同 VLOOKUP：缺键先验 row_idx 误报 #VALUE!/#REF!(12例) + row_idx="" 优先级(1例) |
| `MATCH` | 2 (2/0) | 89 | `mod.rs:6137,7431 + functions.rs:4115` | `=MATCH(10,Data!$H$2:$H$11,-1)` | `10.0` | E:`1.0` / W:`1.0` | `number_diff`×1; `type:number_vs_error:#N/A`×1 — match_type=-1 在升序区上线性扫描偏离 Excel 二分规则 |
| `OP_CONCAT` | 1 (1/0) | 0 | `mod.rs:13678 -> value.rs:269 -> model.rs:166` | `=Data!$B$16&Data!$B$5` | `"1E-120"` | E:`"0.0000000000010"` / W:`"0.0000000000010"` | `string_diff`×1 — 极小数 1e-12 默认串格式化为 1E-12 而非 0.000000000001（位于 crate 级 `model.rs:166`） |
| `OP_PREC` | 1 (1/0) | 0 | `mod.rs:13722 (BinOp::Pow)` | `=(-8)^(1/3)` | `#NUM!` | E:`-1.9999999999999998` / W:`-2.0` | `type:error:#NUM!_vs_number`×1 — 负底数奇数分母幂 (-8)^(1/3) 实数根返回 #NUM! 而非 -2 |

---

### 3.2 Group B (`functions-rs`) — 共 **81 项**（5 Fuzz + 75 Matrix Bug + 1 `PRECISION_WARN`，全部非 locale）

**文件归属**：`functions.rs`, `dist.rs`, `number_text.rs`, `byte_text.rs`, `text_positions.rs`, `casing.rs`, `width.rs`, `ansi.rs`, `ansi/zh_sg_width.rs`。

#### B-1. Fuzzer 实锤 Bug（5 项，全部收敛至 1 个最小复现）
- **`DATE(1900,0,31)`**（`FUZZ-00028`/`00611`/`00722`/`01005`/`01731`）：CELLAN 返回 `0.0`，Excel & WPS 均返回 `#NUM!`。
- **精确定位**：`functions.rs:4456-4475`（`FuncId::Date`）。当 `y=1900, m=0` 时 `y2=1899, m2=12`，`date_to_serial_in(D1900, 1899, 12, 1)` 算出 `-30.0`，加 `d-1=30` 后得 `serial = 0.0` 并通过 `serial < 0.0` 放行。Excel 中 `DATE(1900,1,0)=0` 但 `DATE(1900,0,31)` 落在 1899 年（或需核对 `DATE(1900,1,0)` 在 14,737 核心的基线用例！）；同族 `EDATE(DATE(1900,1,31),-1)`（`functions.rs:4540`）与 `EOMONTH(DATE(1900,1,31),-1)`（`functions.rs:4561`）也错误返回 `0.0` 而非 `#NUM!`。

#### B-2. Matrix 差分 Bug 与精度警告（76 项，30 个函数）

> 注：下表中的 `CORREL`/`SLOPE`/`INTERCEPT`（共 6 项）在 `functions.rs` 分发，但实际错误源自 `extra.rs:60 paired_numbers()`，由 **Group C** 直接修复，Group B 无需重复修改。另 `functions.rs:4062-4150` 的 `VLOOKUP`/`HLOOKUP`/`MATCH` fallback 路径请与 Group A 保持一致。

| 函数 | 数量 (非locale/locale) | 冻结核心用例 | 实现位置 | 代表公式 | CELLAN | Excel / WPS | 差异签名与根因备注 |
|---|---:|---:|---|---|---|---|---|
| `DEVSQ` | 7 (7/0) | 14 | `functions.rs:3451` | `=DEVSQ(Data!$O$25:$O$28)` | `0.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×7 — 空/无数值集返回 0.0 而非 #NUM! |
| `HARMEAN` | 7 (7/0) | 12 | `functions.rs:3463` | `=HARMEAN(Data!$O$25:$O$28)` | `#NUM!` | E:`#N/A` / W:`#N/A` | `error:#NUM!_vs_#N/A`×7 — 空/无数值集返回 #NUM! 而非 #N/A |
| `LOG` | 5 (5/0) | 30 | `functions.rs:2638` | `=LOG(0.5,1)` | `#NUM!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#NUM!_vs_#DIV/0!`×5 — 底数 base=1 返回 #NUM! 而非 #DIV/0! |
| `PERCENTILE` | 5 (5/0) | 98 | `functions.rs:3470 (+ mod.rs:9874)` | `=PERCENTILE(Data!$B$18,0.5)` | `5.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×3; `error:#VALUE!_vs_#NUM!`×2 — 依赖 Group A `preserves_scalar_reference`（单格文本/布尔引用被强转） |
| `PERCENTILE.INC` | 5 (5/0) | 98 | `functions.rs:3470 (+ mod.rs:9874)` | `=PERCENTILE.INC(Data!$B$18,0.5)` | `5.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×3; `error:#VALUE!_vs_#NUM!`×2 — 同 PERCENTILE |
| `QUARTILE` | 5 (5/0) | 70 | `functions.rs:3482 (+ mod.rs:9884)` | `=QUARTILE(Data!$B$18,2)` | `5.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×3; `error:#VALUE!_vs_#NUM!`×2 — 同 PERCENTILE |
| `QUARTILE.INC` | 5 (5/0) | 70 | `functions.rs:3482 (+ mod.rs:9884)` | `=QUARTILE.INC(Data!$B$18,2)` | `5.0` | E:`#NUM!` / W:`#NAME?` | `type:number_vs_error:#NUM!`×3; `error:#VALUE!_vs_#NUM!`×2 — 同 PERCENTILE |
| `GCD` | 3 (3/0) | 11 | `functions.rs:2677` | `=GCD(Data!$B$2)` | `0.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×3 — ATP 语义：空白/空串/布尔单格引用应返 #VALUE! |
| `LCM` | 3 (3/0) | 11 | `functions.rs:2696` | `=LCM(Data!$B$2)` | `1.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×3 — 同 GCD |
| `CORREL` | 2 (2/0) | 10 | `functions.rs:3498 -> extra.rs:60` | `=CORREL(Data!$B$2,Data!$E$2:$E$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 — 实为 `extra.rs:60 paired_numbers` 根因（由 Group C 统一修复） |
| `DAYS` | 2 (2/0) | 25 | `functions.rs:4574` | `=DAYS(Data!$B$7,DATE(2024,2,15))` | `-45338.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×2 — 负数日期序号(-1)未校验返回 #NUM! |
| `EDATE` | 2 (2/0) | 73 | `functions.rs:4540` | `=EDATE(DATE(1900,1,31),-1)` | `0.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×2 — 结果落到 serial=0 (1900-01-00) 应返 #NUM! |
| `EOMONTH` | 2 (2/0) | 73 | `functions.rs:4561` | `=EOMONTH(DATE(1900,1,31),-1)` | `0.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×2 — 结果落到 serial=0 (1900-01-00) 应返 #NUM! |
| `INTERCEPT` | 2 (2/0) | 10 | `functions.rs:3544 -> extra.rs:60` | `=INTERCEPT(Data!$B$2,Data!$L$2:$L$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 — 实为 `extra.rs:60 paired_numbers` 根因（由 Group C 统一修复） |
| `LARGE` | 2 (2/0) | 40 | `functions.rs:3369 (+ mod.rs:9859)` | `=LARGE(Data!$B$3,0.5)` | `#VALUE!` | E:`#NUM!` / W:`#NUM!` | `error:#VALUE!_vs_#NUM!`×2 — 单格空串引用 `Data!$B$3` 返回 #VALUE! 而非 #NUM!（需 `preserves_scalar_reference`） |
| `NETWORKDAYS` | 2 (2/0) | 16 | `functions.rs:4651` | `=NETWORKDAYS(Data!$B$33,DATE(2024,8,15))` | `32514.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×2 — 起止日期拒绝 Bool 单元格引用（#VALUE!） |
| `NPV` | 2 (2/0) | 36 (含1 profile) | `functions.rs:4775` | `=NPV(0.05,Data!$B$18)` | `4.761904761904762` | E:`0.0` / W:`0.0` | `number_diff`×1; `type:error:#VALUE!_vs_number`×1 — 单格文本引用 `"5"`/`""` 被强转而非忽略（需 `preserves_scalar_reference`） |
| `SLOPE` | 2 (2/0) | 10 | `functions.rs:3523 -> extra.rs:60` | `=SLOPE(Data!$B$2,Data!$L$2:$L$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 — 实为 `extra.rs:60 paired_numbers` 根因（由 Group C 统一修复） |
| `SMALL` | 2 (2/0) | 40 | `functions.rs:3369 (+ mod.rs:9859)` | `=SMALL(Data!$B$3,0.5)` | `#VALUE!` | E:`#NUM!` / W:`#NUM!` | `error:#VALUE!_vs_#NUM!`×2 — 同 LARGE |
| `CEILING` | 1 (1/0) | 44 | `functions.rs:2739` | `=CEILING(4,Data!$B$2)` | `4.0` | E:`0.0` / W:`0.0` | `number_diff`×1 — `opt_num` 把显式传入空白格 `Data!$B$2` 当缺省 1.0 而非 0.0 |
| `FLOOR` | 1 (1/0) | 44 | `functions.rs:2751` | `=FLOOR(4,Data!$B$2)` | `4.0` | E:`#DIV/0!` / W:`#DIV/0!` | `type:number_vs_error:#DIV/0!`×1 — 同 CEILING（sig=0 应返 #DIV/0!） |
| `MODE` | 1 (1/0) | 13 | `functions.rs:3337` | `=MODE(Data!$B$2)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×1 — 单格空白引用 `Data!$B$2` 应返 #VALUE!（多格空白区仍返 #N/A） |
| `NPER` | 1 (1/0) | 109 | `functions.rs:4727` | `=NPER(Data!$B$7,-900,10000)` | `0.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×1 — rate=-1 边界返回 0.0 而非 #NUM! |
| `PMT` | 1 (1/0) | 109 | `functions.rs:4703` | `=PMT(Data!$B$7,12,10000)` | `0.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×1 — rate=-1 边界返回 0.0 而非 #NUM! |
| `PPMT` | 1 (1/0) | 60 | `functions.rs:4761` | `=PPMT(Data!$B$18,3,12,10000)` | `-0.0008269085737993009` | E:`-0.0008269085847758878` / W:`-0.0008269085847758867` | `number_precision_warn`×1 — `PRECISION_WARN`（rate=5, per=3, nper=12 精度末位差 ~1e-11） |
| `PV` | 1 (1/0) | 109 | `functions.rs:4719` | `=PV(Data!$B$7,12,-900)` | `#NUM!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#NUM!_vs_#DIV/0!`×1 — rate=-1 边界返回 #NUM! 而非 #DIV/0! |
| `RANK` | 1 (1/0) | 92 | `functions.rs:3402 (+ mod.rs:9755)` | `=RANK(4,Data!$B$3)` | `#VALUE!` | E:`#N/A` / W:`#N/A` | `error:#VALUE!_vs_#N/A`×1 — 单格空串引用 `Data!$B$3` 返回 #VALUE! 而非 #N/A（需 `preserves_scalar_reference`） |
| `RANK.EQ` | 1 (1/0) | 92 | `functions.rs:3402 (+ mod.rs:9755)` | `=RANK.EQ(4,Data!$B$3)` | `#VALUE!` | E:`#N/A` / W:`#N/A` | `error:#VALUE!_vs_#N/A`×1 — 同 RANK |
| `SUMPRODUCT` | 1 (1/0) | 13 | `functions.rs:2815 (mod.rs:6181 路由)` | `=SUMPRODUCT(Data!$B$2)` | `0.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×1 — 单格空白引用 `Data!$B$2` 在 Excel/WPS 均返 #VALUE!（区别于 `""` 返 0） |
| `SYD` | 1 (1/0) | 38 | `functions.rs:4793` | `=SYD(10000,Data!$B$7,5,2)` | `2666.9333333333334` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×1 — 负数残值 salvage=-1 应返 #NUM! |

---

### 3.3 Group C (`extra-rs`) — 共 **316 项**（1 Fuzz + 315 Matrix：291 非 locale + 25 locale 敏感）

**文件归属**：`extra.rs`, `extra/bessel.rs`, `extra/binomial_inverse.rs`, `extra/ets_model.rs`, `extra/ets_step.rs`, `extra/regex.rs`。

#### C-1. Fuzzer 实锤 Bug（1 项）
- **`ISOWEEKNUM(Data!$B$42)`**（`Data!$B$42 = 1`，即 `1900-01-01`，`FUZZ-00150`，同 Matrix 2 例）：CELLAN 返回 `1`，Excel & WPS 均返回 `52`。
- **精确定位**：`extra.rs:3410-3414`（`iso_week(1900, 1, 1)`：Excel 1900 日历中 `1900-01-01` 被视为星期日（受 1900-02-29 虚闰日偏移影响），按 ISO-8601 属于上一年第 52 周！）。

#### C-2. Matrix 差分 Bug 按系统性根因聚桶（315 项，98 个函数）

建议 Group C 按以下 **8 个根因批次**在 `extra.rs` 中系统清零（每清一批可验证数十例）：
1. **Batch C1 — `paired_numbers()`（`extra.rs:60-87`，约 42 项含 Group B 的 6 项）**：`CHISQ.TEST`(3), `CHITEST`(3), `COVAR`(2), `COVARIANCE.P`(2), `COVARIANCE.S`(2), `F.TEST`(5), `FTEST`(2), `FORECAST`(2), `FORECAST.LINEAR`(2), `PEARSON`(2), `PROB`(2), `RSQ`(2), `STEYX`(2), `SUMX2MY2`(2), `SUMX2PY2`(2), `SUMXMY2`(2), `T.TEST`(2), `TTEST`(2)（+ 自动修复 Group B 的 `CORREL`/`SLOPE`/`INTERCEPT` 6 项）。
2. **Batch C2 — ATP 拒绝布尔引用 & 日期强转（`extra.rs:577 date_num` + 新增私有 `atp_num`，约 44 项）**：`COUP*` bool 项(10), `TBILL*` bool 项(6), `ODDFPRICE`(2), `ODDFYIELD`(2), `ODDLPRICE`(2), `ODDLYIELD`(2), `INTRATE`(2), `PRICEDISC`(2), `PRICEMAT`(2), `RECEIVED`(2), `YIELDDISC`(2), `YIELDMAT`(2), `XNPV`(2), `EFFECT`(2), `NOMINAL`(2), `ERF.PRECISE`(2), `ERFC.PRECISE`(2), `NETWORKDAYS.INTL`(2), `WORKDAY.INTL`(2), `MULTINOMIAL`(3)。
3. **Batch C3 — 债券票息日 `coupon_days` / `coupon_frame`（`extra.rs:4699-4742`，35 项）**：`PRICE`(5) + `YIELD`(5) + `DURATION`(5) + `MDURATION`(5) 的 `basis=2,3` 计息期分数精度问题；`COUPDAYBS/COUPDAYS/COUPDAYSNC/COUPNCD/COUPPCD` 的 `settlement=0` 放行(15 项)。
4. **Batch C4 — `cum()` 空白格误判 `true`（`extra.rs:24-32`，7 项）**：`CHISQ.DIST`(1), `EXPON.DIST`(1), `EXPONDIST`(1), `NORM.S.DIST`(1), `POISSON`(1), `POISSON.DIST`(1), `T.DIST`(1)。
5. **Batch C5 — 三角/双曲余函数零输入（`extra.rs:1875-1879`，16 项）**：`COT`(4), `COTH`(4), `CSC`(4), `CSCH`(4) 在 `0` 处返回 `#DIV/0!` 而非 `#NUM!`。
6. **Batch C6 — 单格引用统计/财务/数组与回归函数（约 75 项，配合 Group A `preserves_scalar_reference`）**：`PERCENTILE.EXC`(5), `QUARTILE.EXC`(5), `TRIMMEAN`(5), `PERCENTRANK`(2), `PERCENTRANK.INC`(2), `PERCENTRANK.EXC`(2), `RANK.AVG`(1), `FREQUENCY`(7), `Z.TEST`(6), `ZTEST`(6), `IRR`(4), `MIRR`(3), `PERCENTOF`(8), `FORECAST.ETS*`(12), `LINEST`(4), `TREND`(4), `GROWTH`(2), `LOGEST`(2), `MODE.SNGL`(1), `MODE.MULT`(1), `DCOUNT`(1), `DCOUNTA`(1)。
7. **Batch C7 — 独立函数语义修复（约 53 项）**：`WRAPCOLS`(8), `WRAPROWS`(8), `COMBINA`(6), `ROMAN`(6), `TBILLYIELD`/`TBILLEQ` 非 bool 项(7), `HYPGEOM.DIST`(4), `RATE`(3), `ARRAYTOTEXT`(3), `ARABIC`(2), `ISOWEEKNUM`(2), `TEXTSPLIT`(2), `ODDLPRICE`/`ODDLYIELD` 数值文本项(2), `IMTAN`(1)。
8. **Batch C8 — Locale 敏感项（25 项，按需确认产品口径）**：`DATESTRING`(9), `RMB`(9), `NUMBERSTRING`(7)（其中 `NUMBERSTRING` 4 例非法 type `#VALUE!->#NUM!` 与 `DATESTRING(-1)` `#NUM!->#VALUE!` 属于非 locale 的错误码问题，建议直接修复；其余 20 例中文格式/币种需与产品约定及 17,579 基线 review 项对照）。

#### C-3. Group C 全量 98 函数明细表

| 函数 | 数量 (非locale/locale) | 冻结核心用例 | 实现位置 | 代表公式 | CELLAN | Excel / WPS | 差异签名与根因备注 |
|---|---:|---:|---|---|---|---|---|
| `DATESTRING` | 9 (0/9) | 0 | `extra.rs:3677` | `=DATESTRING(45306)` | `"二〇二四年一月十五日"` | E:`"24年01月15日"` / W:`"24年01月15日"` | `string_diff`×8; `error:#NUM!_vs_#VALUE!`×1 — locale 敏感（中文日期格式 `24年01月15日` vs `二〇二四年一月十五日`；另 `-1` 报 `#NUM!` vs `#VALUE!`） |
| `RMB` | 9 (0/9) | 0 | `extra.rs:3270` | `=RMB(1234.56,2)` | `"¥1,234.56"` | E:`#NAME?` / W:`"$1,234.56"` | `string_diff`×9 — locale 敏感（本机货币 `$` vs 硬编码 `¥`；Excel 2021 不支持 RMB） |
| `PERCENTOF` | 8 (8/0) | 0 | `extra.rs:3095` | `=PERCENTOF(Data!$B$18,Data!$D$2:$D$11)` | `0.024875621890547265` | E:`#NAME?` / W:`0.0` | `number_diff`×2; `type:error:#VALUE!_vs_number`×2; `error:#DIV/0!_vs_#NUM!`×1; `error:#N/A_vs_#NUM!`×1; `error:#VALUE!_vs_#DIV/0!`×1; `type:number_vs_error:#DIV/0!`×1 — 需 `preserves_scalar_reference` + 除零/错误优先级对齐 WPS |
| `WRAPCOLS` | 8 (8/0) | 0 | `extra.rs:2981` | `=WRAPCOLS(Data!$B$3,2)` | `array(2x1)` | E:`#NAME?` / W:`""` | `type:array_vs_string`×3; `type:array_vs_boolean`×2; `type:array_vs_number`×2; `type:array_vs_error:#VALUE!`×1 — 单元素/空白输入不补 `#N/A`（空白返 `#VALUE!`） |
| `WRAPROWS` | 8 (8/0) | 0 | `extra.rs:2981` | `=WRAPROWS(Data!$B$3,2)` | `array(1x2)` | E:`#NAME?` / W:`""` | `type:array_vs_string`×3; `type:array_vs_boolean`×2; `type:array_vs_number`×2; `type:array_vs_error:#VALUE!`×1 — 同 WRAPCOLS |
| `FREQUENCY` | 7 (7/0) | 19 | `extra.rs:2755` | `=FREQUENCY(Data!$B$3,Data!$I$22:$I$25)` | `#VALUE!` | E:`array(5x1)` / W:`array(5x1)` | `type:error:#VALUE!_vs_array`×3; `array_elem[1,0]:number_diff`×2; `array_elem[0,0]:number_diff`×1; `type:number_vs_array`×1 — 单格文本/空串引用应忽略文本返全 0 频次数组（需 `preserves_scalar_reference`） |
| `NUMBERSTRING` | 7 (0/7) | 0 | `extra.rs:3685` | `=NUMBERSTRING(2,Data!$B$2)` | `#VALUE!` | E:`#NUM!` / W:`#NUM!` | `error:#VALUE!_vs_#NUM!`×4; `string_diff`×3 — locale 敏感（0→`○` vs `零`；另 4 例无效 type 报 `#VALUE!` vs `#NUM!`） |
| `COMBINA` | 6 (6/0) | 11 | `extra.rs:1849` | `=COMBINA(0,1)` | `0.0` | E:`#NUM!` / W:`#NAME?` | `type:number_vs_error:#NUM!`×6 — `COMBINA(0, k>0)` 应返 `#NUM!` 而非 `0` |
| `ROMAN` | 6 (6/0) | 11 | `extra.rs:2054` | `=ROMAN(499,1)` | `"CDXCIX"` | E:`"LDVLIV"` / W:`"LDVLIV"` | `string_diff`×5; `three_way_split:type:string_vs_error:#VALUE!`×1 — form=1..4 简写形态未实现（固定输出 classic）；form=5 未拦截 |
| `TBILLYIELD` | 6 (6/0) | 16 | `extra.rs:2546` | `=TBILLYIELD(Data!$B$2,DATE(2024,6,1),98.5)` | `0.00012063712486880714` | E:`#NUM!` / W:`#NAME?` | `type:number_vs_error:#NUM!`×4; `type:number_vs_error:#VALUE!`×2 — 空白/0 结算日与布尔引用校验（ATP 拒 Bool） |
| `Z.TEST` | 6 (6/0) | 54 | `extra.rs:1302` | `=Z.TEST(Data!$B$2,6)` | `#DIV/0!` | E:`#N/A` / W:`#NAME?` | `error:#DIV/0!_vs_#N/A`×4; `error:#VALUE!_vs_#N/A`×2 — 单格空/空串引用返 `#N/A` 而非 `#DIV/0!`/`#VALUE!` |
| `ZTEST` | 6 (6/0) | 54 | `extra.rs:1302` | `=ZTEST(Data!$B$2,6)` | `#DIV/0!` | E:`#N/A` / W:`#N/A` | `error:#DIV/0!_vs_#N/A`×4; `error:#VALUE!_vs_#N/A`×2 — 同 Z.TEST |
| `COUPDAYBS` | 5 (5/0) | 60 | `extra.rs:3417,4699 (coupon_days)` | `=COUPDAYBS(Data!$B$2,DATE(2024,8,15),2)` | `#NUM!` | E:`0.0` / W:`0.0` | `type:error:#NUM!_vs_number`×3; `three_way_split:error:#NUM!_vs_#VALUE!`×2 — 允许 settlement=0(3例) + 布尔引用返 `#VALUE!`(2例) |
| `COUPDAYS` | 5 (5/0) | 60 | `extra.rs:3417,4699 (coupon_days)` | `=COUPDAYS(Data!$B$2,DATE(2024,8,15),2)` | `#NUM!` | E:`180.0` / W:`180.0` | `type:error:#NUM!_vs_number`×3; `three_way_split:error:#NUM!_vs_#VALUE!`×2 — 同 COUPDAYBS |
| `COUPDAYSNC` | 5 (5/0) | 60 | `extra.rs:3417,4699 (coupon_days)` | `=COUPDAYSNC(Data!$B$2,DATE(2024,8,15),2)` | `#NUM!` | E:`45.0` / W:`45.0` | `type:error:#NUM!_vs_number`×3; `three_way_split:error:#NUM!_vs_#VALUE!`×2 — 同 COUPDAYBS |
| `COUPNCD` | 5 (5/0) | 60 | `extra.rs:3417,4699 (coupon_days)` | `=COUPNCD(Data!$B$2,DATE(2024,8,15),2)` | `#NUM!` | E:`46.0` / W:`46.0` | `type:error:#NUM!_vs_number`×3; `three_way_split:error:#NUM!_vs_#VALUE!`×2 — 同 COUPDAYBS |
| `COUPPCD` | 5 (5/0) | 60 | `extra.rs:3417,4699 (coupon_days)` | `=COUPPCD(Data!$B$2,DATE(2024,8,15),2)` | `#NUM!` | E:`0.0` / W:`0.0` | `type:error:#NUM!_vs_number`×3; `three_way_split:error:#NUM!_vs_#VALUE!`×2 — 同 COUPDAYBS |
| `DURATION` | 5 (5/0) | 37 | `extra.rs:2498,4699 (coupon_days)` | `=DURATION(DATE(2024,2,15),DATE(2028,11,15),0.08,0.09,1,2)` | `4.057956286876618` | E:`4.041289620209952` / W:`4.0412896202099535` | `number_diff`×5 — 同 PRICE（basis=2/3） |
| `F.TEST` | 5 (5/0) | 10 | `extra.rs:2137` | `=F.TEST(Data!$B$3,Data!$E$2:$E$6)` | `#VALUE!` | E:`#DIV/0!` / W:`#NAME?` | `error:#VALUE!_vs_#DIV/0!`×3; `error:#DIV/0!_vs_#VALUE!`×2 — 单格空/空串引用 + `paired_numbers` 维度不匹配 |
| `MDURATION` | 5 (5/0) | 37 | `extra.rs:2498,4699 (coupon_days)` | `=MDURATION(DATE(2024,2,15),DATE(2028,11,15),0.08,0.09,1,2)` | `3.7228956760335947` | E:`3.707605156155919` / W:`3.7076051561559202` | `number_diff`×5 — 同 PRICE（basis=2/3） |
| `PERCENTILE.EXC` | 5 (5/0) | 42 | `extra.rs:2367` | `=PERCENTILE.EXC(Data!$B$18,0.5)` | `5.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×3; `error:#VALUE!_vs_#NUM!`×2 |
| `PRICE` | 5 (5/0) | 37 | `extra.rs:3439,4699 (coupon_days)` | `=PRICE(DATE(2024,2,15),DATE(2028,11,15),0.0575,0.065,10...` | `96.88232404557917` | E:`96.98560628538071` / W:`96.9856062853807` | `number_diff`×5 — basis=2/3 `coupon_days` 计息期分数 `DSC/E` 误差（注意不回归核心 37 例） |
| `QUARTILE.EXC` | 5 (5/0) | 36 | `extra.rs:2386` | `=QUARTILE.EXC(Data!$B$18,2)` | `5.0` | E:`#NUM!` / W:`#NAME?` | `type:number_vs_error:#NUM!`×3; `error:#VALUE!_vs_#NUM!`×2 |
| `TBILLEQ` | 5 (5/0) | 12 | `extra.rs:2556` | `=TBILLEQ(DATE(2024,3,31),DATE(2024,6,1),Data!$B$2)` | `0.0` | E:`#NUM!` / W:`#NAME?` | `type:number_vs_error:#NUM!`×3; `error:#NUM!_vs_#VALUE!`×2 — discount=0 应返 `#NUM!`；布尔引用应返 `#VALUE!` |
| `TRIMMEAN` | 5 (5/0) | 60 | `extra.rs:1291` | `=TRIMMEAN(Data!$B$18,0.5)` | `5.0` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×3; `error:#VALUE!_vs_#NUM!`×2 |
| `YIELD` | 5 (5/0) | 37 | `extra.rs:3439,4699 (coupon_days)` | `=YIELD(DATE(2024,2,15),DATE(2028,11,15),0.0575,95.04287...` | `0.06975974031946985` | E:`0.0700450894266968` / W:`0.07004508942673815` | `number_diff`×3; `three_way_split:number_diff`×2 — 同 PRICE（basis=2/3） |
| `COT` | 4 (4/0) | 6 | `extra.rs:1876` | `=COT(0)` | `#NUM!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#NUM!_vs_#DIV/0!`×4 — input=0 应返 `#DIV/0!` 而非 `#NUM!` |
| `COTH` | 4 (4/0) | 8 | `extra.rs:1879` | `=COTH(0)` | `#NUM!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#NUM!_vs_#DIV/0!`×4 — 同 COT |
| `CSC` | 4 (4/0) | 6 | `extra.rs:1875` | `=CSC(0)` | `#NUM!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#NUM!_vs_#DIV/0!`×4 — 同 COT |
| `CSCH` | 4 (4/0) | 8 | `extra.rs:1878` | `=CSCH(0)` | `#NUM!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#NUM!_vs_#DIV/0!`×4 — 同 COT |
| `FORECAST.ETS.SEASONALITY` | 4 (4/0) | 0 | `extra.rs:3913` | `=FORECAST.ETS.SEASONALITY(Data!$B$3,Data!$G$29:$G$36)` | `#VALUE!` | E:`#N/A` / W:`#NAME?` | `error:#VALUE!_vs_#N/A`×3; `error:#DIV/0!_vs_#N/A`×1 — 同 FORECAST.ETS |
| `FORECAST.ETS.STAT` | 4 (4/0) | 0 | `extra.rs:3913` | `=FORECAST.ETS.STAT(Data!$B$3,Data!$G$29:$G$36,1)` | `#VALUE!` | E:`#N/A` / W:`#NAME?` | `error:#VALUE!_vs_#N/A`×3; `error:#DIV/0!_vs_#N/A`×1 — 同 FORECAST.ETS |
| `HYPGEOM.DIST` | 4 (4/0) | 62 | `extra.rs:888` | `=HYPGEOM.DIST(Data!$B$18,4,8,20,TRUE)` | `#NUM!` | E:`1.0` / W:`#NAME?` | `type:error:#NUM!_vs_number`×3; `type:number_vs_error:#NUM!`×1 — 样本数/成功数边界校验（5>4 累积应返 1.0；负数总体应返 `#NUM!`） |
| `IRR` | 4 (4/0) | 12 (含1 profile) | `extra.rs:1413` | `=IRR(Data!$B$3)` | `#VALUE!` | E:`#NUM!` / W:`#NUM!` | `error:#VALUE!_vs_#NUM!`×2; `error:#DIV/0!_vs_#VALUE!`×1; `error:#N/A_vs_#VALUE!`×1 — 单格引用/错误优先级（需 `preserves_scalar_reference`） |
| `LINEST` | 4 (4/0) | 20 | `extra.rs:2303` | `=LINEST(Data!$B$4)` | `#NUM!` | E:`array(1x2)` / W:`array(1x2)` | `type:error:#NUM!_vs_array`×2; `error:#DIV/0!_vs_#VALUE!`×1; `error:#N/A_vs_#VALUE!`×1 — 单元素 `LINEST(0)` 应返 `{0,0}` + 错误参数返 `#VALUE!` |
| `TREND` | 4 (4/0) | 10 | `extra.rs:2224` | `=TREND(Data!$B$4)` | `#NUM!` | E:`0.0` / W:`0.0` | `type:error:#NUM!_vs_number`×2; `error:#DIV/0!_vs_#VALUE!`×1; `error:#N/A_vs_#VALUE!`×1 — 单元素 `TREND(0)` 应返 `0` + 错误参数返 `#VALUE!` |
| `ARRAYTOTEXT` | 3 (3/0) | 0 | `extra.rs:2024` | `=ARRAYTOTEXT(Data!$B$35)` | `"#DIV/0!"` | E:`#DIV/0!` / W:`#DIV/0!` | `type:string_vs_error:#DIV/0!`×1; `type:string_vs_error:#N/A`×1; `type:string_vs_error:#VALUE!`×1 — 单格空白引用返 `#VALUE!` + 单格错误直接传播错误值（非字符串） |
| `CHISQ.TEST` | 3 (3/0) | 4 | `extra.rs:2153` | `=CHISQ.TEST(Data!$B$2,Data!$D$33:$E$35)` | `#N/A` | E:`#VALUE!` / W:`#NAME?` | `error:#N/A_vs_#VALUE!`×2; `error:#N/A_vs_#DIV/0!`×1 — `paired_numbers` 维度/单格错误语义 |
| `CHITEST` | 3 (3/0) | 4 | `extra.rs:2153` | `=CHITEST(Data!$B$2,Data!$D$33:$E$35)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2; `error:#N/A_vs_#DIV/0!`×1 — 同 CHISQ.TEST |
| `MIRR` | 3 (3/0) | 21 | `extra.rs:1463` | `=MIRR(Data!$B$3,0.1,0.12)` | `#VALUE!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#VALUE!_vs_#DIV/0!`×2; `type:number_vs_error:#DIV/0!`×1 — 单格引用空集返 `#DIV/0!` + reinvest_rate=-1 除零返 `#DIV/0!` |
| `MULTINOMIAL` | 3 (3/0) | 10 | `extra.rs:1821` | `=MULTINOMIAL(Data!$B$2)` | `1.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×3 — ATP 语义：空白/布尔引用应返 `#VALUE!` |
| `ODDLPRICE` | 3 (3/0) | 15 | `extra.rs:3845` | `=ODDLPRICE(Data!$B$33,DATE(2028,11,15),DATE(2028,5,15),...` | `#NUM!` | E:`#VALUE!` / W:`#VALUE!` | `error:#NUM!_vs_#VALUE!`×2; `type:number_vs_error:#NUM!`×1 |
| `ODDLYIELD` | 3 (3/0) | 15 | `extra.rs:3845` | `=ODDLYIELD(Data!$B$33,DATE(2028,11,15),DATE(2028,5,15),...` | `#NUM!` | E:`#VALUE!` / W:`#VALUE!` | `error:#NUM!_vs_#VALUE!`×2; `type:number_vs_error:#NUM!`×1 |
| `RATE` | 3 (3/0) | 109 | `extra.rs:1548` | `=RATE(12,Data!$B$2,10000)` | `-0.9008830504797878` | E:`#NUM!` / W:`#NUM!` | `type:number_vs_error:#NUM!`×3 — pmt=0 退化现金流无解应返 `#NUM!` |
| `ARABIC` | 2 (2/0) | 10 | `extra.rs:2061` | `=ARABIC("-XLII")` | `#VALUE!` | E:`-42.0` / W:`-42.0` | `type:error:#VALUE!_vs_number`×2 — 未支持负罗马数字 `"-XLII"` -> `-42` |
| `COVAR` | 2 (2/0) | 10 | `extra.rs:3082` | `=COVAR(Data!$B$2,Data!$E$2:$E$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `COVARIANCE.P` | 2 (2/0) | 10 | `extra.rs:2799` | `=COVARIANCE.P(Data!$B$2,Data!$E$2:$E$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `COVARIANCE.S` | 2 (2/0) | 10 | `extra.rs:2799` | `=COVARIANCE.S(Data!$B$2,Data!$E$2:$E$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `EFFECT` | 2 (2/0) | 27 | `extra.rs:1576` | `=EFFECT(Data!$B$34,2)` | `#NUM!` | E:`#VALUE!` / W:`#NAME?` | `error:#NUM!_vs_#VALUE!`×1; `type:number_vs_error:#VALUE!`×1 |
| `ERF.PRECISE` | 2 (2/0) | 11 | `extra.rs:1375` | `=ERF.PRECISE(Data!$B$33)` | `0.8427007929497148` | E:`#VALUE!` / W:`#NAME?` | `type:number_vs_error:#VALUE!`×2 |
| `ERFC.PRECISE` | 2 (2/0) | 11 | `extra.rs:1385` | `=ERFC.PRECISE(Data!$B$33)` | `0.15729920705028522` | E:`#VALUE!` / W:`#NAME?` | `type:number_vs_error:#VALUE!`×2 |
| `FORECAST` | 2 (2/0) | 40 | `extra.rs:2189` | `=FORECAST(4,Data!$B$2,Data!$L$2:$L$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `FORECAST.ETS` | 2 (2/0) | 0 | `extra.rs:3913` | `=FORECAST.ETS(9,Data!$B$3,Data!$G$29:$G$36)` | `#VALUE!` | E:`#N/A` / W:`#NAME?` | `error:#VALUE!_vs_#N/A`×2 — 单格非数组输入应返 `#N/A` 而非 `#VALUE!` |
| `FORECAST.ETS.CONFINT` | 2 (2/0) | 0 | `extra.rs:3913` | `=FORECAST.ETS.CONFINT(9,Data!$B$3,Data!$G$29:$G$36)` | `#VALUE!` | E:`#N/A` / W:`#NAME?` | `error:#VALUE!_vs_#N/A`×2 — 同 FORECAST.ETS |
| `FORECAST.LINEAR` | 2 (2/0) | 40 | `extra.rs:2189` | `=FORECAST.LINEAR(4,Data!$B$2,Data!$L$2:$L$11)` | `#N/A` | E:`#VALUE!` / W:`#NAME?` | `error:#N/A_vs_#VALUE!`×2 |
| `FTEST` | 2 (2/0) | 10 | `extra.rs:2137` | `=FTEST(Data!$B$2,Data!$E$2:$E$6)` | `#DIV/0!` | E:`#VALUE!` / W:`#VALUE!` | `error:#DIV/0!_vs_#VALUE!`×2 — 同 F.TEST |
| `GROWTH` | 2 (2/0) | 8 | `extra.rs:2224` | `=GROWTH(Data!$B$35)` | `#DIV/0!` | E:`#VALUE!` / W:`#VALUE!` | `error:#DIV/0!_vs_#VALUE!`×1; `error:#N/A_vs_#VALUE!`×1 — 单格错误参数应返 `#VALUE!` |
| `INTRATE` | 2 (2/0) | 24 | `extra.rs:3531` | `=INTRATE(Data!$B$33,DATE(2024,8,15),100,100)` | `0.0` | E:`#VALUE!` / W:`#NAME?` | `type:number_vs_error:#VALUE!`×2 |
| `ISOWEEKNUM` | 2 (2/0) | 22 | `extra.rs:3410` | `=ISOWEEKNUM(1)` | `1.0` | E:`52.0` / W:`52.0` | `number_diff`×2 — 1900-01-01 (serial=1) 应为第 52 周而非第 1 周（同时修复 Fuzzer 1 例！） |
| `LOGEST` | 2 (2/0) | 16 | `extra.rs:3143` | `=LOGEST(Data!$B$35)` | `#DIV/0!` | E:`#VALUE!` / W:`#VALUE!` | `error:#DIV/0!_vs_#VALUE!`×1; `error:#N/A_vs_#VALUE!`×1 — 同 GROWTH |
| `NETWORKDAYS.INTL` | 2 (2/0) | 163 | `extra.rs:3764` | `=NETWORKDAYS.INTL(Data!$B$33,DATE(2024,8,15))` | `32514.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×2 |
| `NOMINAL` | 2 (2/0) | 27 | `extra.rs:1584` | `=NOMINAL(Data!$B$34,2)` | `#NUM!` | E:`#VALUE!` / W:`#NAME?` | `error:#NUM!_vs_#VALUE!`×1; `type:number_vs_error:#VALUE!`×1 |
| `ODDFPRICE` | 2 (2/0) | 18 (含6 profile) | `extra.rs:3845` | `=ODDFPRICE(Data!$B$33,DATE(2028,11,15),DATE(2023,11,15)...` | `#NUM!` | E:`#VALUE!` / W:`#VALUE!` | `error:#NUM!_vs_#VALUE!`×2 |
| `ODDFYIELD` | 2 (2/0) | 18 (含6 profile) | `extra.rs:3845` | `=ODDFYIELD(Data!$B$33,DATE(2028,11,15),DATE(2023,11,15)...` | `#NUM!` | E:`#VALUE!` / W:`#VALUE!` | `error:#NUM!_vs_#VALUE!`×2 |
| `PEARSON` | 2 (2/0) | 10 | `extra.rs:2814` | `=PEARSON(Data!$B$2,Data!$E$2:$E$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `PERCENTRANK` | 2 (2/0) | 66 | `extra.rs:2327` | `=PERCENTRANK(Data!$B$3,4)` | `#VALUE!` | E:`#N/A` / W:`#N/A` | `error:#VALUE!_vs_#N/A`×2 |
| `PERCENTRANK.EXC` | 2 (2/0) | 47 | `extra.rs:3103` | `=PERCENTRANK.EXC(Data!$B$3,4)` | `#VALUE!` | E:`#N/A` / W:`#N/A` | `error:#VALUE!_vs_#N/A`×2 |
| `PERCENTRANK.INC` | 2 (2/0) | 66 | `extra.rs:2327` | `=PERCENTRANK.INC(Data!$B$3,4)` | `#VALUE!` | E:`#N/A` / W:`#N/A` | `error:#VALUE!_vs_#N/A`×2 |
| `PRICEDISC` | 2 (2/0) | 24 | `extra.rs:3531` | `=PRICEDISC(Data!$B$33,DATE(2024,8,15),0.05,100)` | `-523.1111111111112` | E:`#VALUE!` / W:`#NAME?` | `type:number_vs_error:#VALUE!`×2 |
| `PRICEMAT` | 2 (2/0) | 12 | `extra.rs:3555` | `=PRICEMAT(Data!$B$33,DATE(2024,8,15),DATE(2023,11,15),0...` | `#NUM!` | E:`#VALUE!` / W:`#VALUE!` | `error:#NUM!_vs_#VALUE!`×2 |
| `PROB` | 2 (2/0) | 12 | `extra.rs:2772` | `=PROB(Data!$B$2,Data!$M$2:$M$11,2)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `RECEIVED` | 2 (2/0) | 24 | `extra.rs:3531` | `=RECEIVED(Data!$B$33,DATE(2024,8,15),100,0.05)` | `#NUM!` | E:`#VALUE!` / W:`#NAME?` | `error:#NUM!_vs_#VALUE!`×2 |
| `RSQ` | 2 (2/0) | 10 | `extra.rs:2182` | `=RSQ(Data!$B$2,Data!$L$2:$L$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `STEYX` | 2 (2/0) | 10 (含1 profile) | `extra.rs:2200` | `=STEYX(Data!$B$2,Data!$L$2:$L$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `SUMX2MY2` | 2 (2/0) | 10 | `extra.rs:1781` | `=SUMX2MY2(Data!$B$2,Data!$E$2:$E$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `SUMX2PY2` | 2 (2/0) | 10 | `extra.rs:1781` | `=SUMX2PY2(Data!$B$2,Data!$E$2:$E$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `SUMXMY2` | 2 (2/0) | 10 | `extra.rs:1781` | `=SUMXMY2(Data!$B$2,Data!$E$2:$E$11)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `T.TEST` | 2 (2/0) | 60 | `extra.rs:2068` | `=T.TEST(Data!$B$2,Data!$E$2:$E$6,2,1)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `TBILLPRICE` | 2 (2/0) | 16 | `extra.rs:2536` | `=TBILLPRICE(Data!$B$33,DATE(2024,6,1),0.05)` | `#NUM!` | E:`#VALUE!` / W:`#NAME?` | `error:#NUM!_vs_#VALUE!`×2 — 布尔引用应返 `#VALUE!` |
| `TEXTSPLIT` | 2 (2/0) | 0 | `extra.rs:2849` | `=TEXTSPLIT(Data!$B$2,",")` | `""` | E:`#NAME?` / W:`#VALUE!` | `type:string_vs_error:#VALUE!`×2 — 单格空白引用返 `#VALUE!` |
| `TTEST` | 2 (2/0) | 60 | `extra.rs:2068` | `=TTEST(Data!$B$2,Data!$E$2:$E$6,2,1)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×2 |
| `WORKDAY.INTL` | 2 (2/0) | 259 | `extra.rs:3764` | `=WORKDAY.INTL(Data!$B$33,15)` | `20.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×2 |
| `XNPV` | 2 (2/0) | 35 (含14 profile) | `extra.rs:1485` | `=XNPV(Data!$B$34,Data!$D$22:$D$26,Data!$E$22:$E$26)` | `#NUM!` | E:`#VALUE!` / W:`#VALUE!` | `error:#NUM!_vs_#VALUE!`×1; `type:number_vs_error:#VALUE!`×1 — 布尔利率引用应返 `#VALUE!`（注意核心 14 项负利率 profile 覆盖！） |
| `YIELDDISC` | 2 (2/0) | 24 | `extra.rs:3531` | `=YIELDDISC(Data!$B$33,DATE(2024,8,15),100,100)` | `0.0` | E:`#VALUE!` / W:`#NAME?` | `type:number_vs_error:#VALUE!`×2 |
| `YIELDMAT` | 2 (2/0) | 12 | `extra.rs:3555` | `=YIELDMAT(Data!$B$33,DATE(2024,8,15),DATE(2023,11,15),0...` | `#NUM!` | E:`#VALUE!` / W:`#NAME?` | `error:#NUM!_vs_#VALUE!`×2 |
| `CHISQ.DIST` | 1 (1/0) | 73 | `extra.rs:987` | `=CHISQ.DIST(5,3,Data!$B$2)` | `0.8282028557032656` | E:`0.07322491280963246` / W:`0.07322491280963245` | `number_diff`×1 — `extra.rs:24 cum()` 把空白格误判 `true`（应为 `false`） |
| `DCOUNT` | 1 (1/0) | 40 | `extra.rs:1761,4500 (+ mod.rs:13025)` | `=DCOUNT(Data!$O$1:$R$11,Data!$B$2,Data!$O$13:$P$14)` | `3.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×1 — 空白 field 参数 `Data!$B$2` 应返 `#VALUE!` |
| `DCOUNTA` | 1 (1/0) | 40 | `extra.rs:1761,4500 (+ mod.rs:13025)` | `=DCOUNTA(Data!$O$1:$R$11,Data!$B$2,Data!$O$13:$P$14)` | `3.0` | E:`#VALUE!` / W:`#VALUE!` | `type:number_vs_error:#VALUE!`×1 — 同 DCOUNT |
| `EXPON.DIST` | 1 (1/0) | 49 | `extra.rs:801` | `=EXPON.DIST(0.5,2,Data!$B$2)` | `0.6321205588285577` | E:`0.7357588823428847` / W:`#NAME?` | `number_diff`×1 — 同 `cum()` 空白格 |
| `EXPONDIST` | 1 (1/0) | 48 | `extra.rs:801` | `=EXPONDIST(0.5,2,Data!$B$2)` | `0.6321205588285577` | E:`0.7357588823428847` / W:`0.7357588823428847` | `number_diff`×1 — 同 `cum()` 空白格 |
| `IMTAN` | 1 (1/0) | 20 | `extra.rs:1388` | `=IMTAN("3+4i")` | `"-0.000187346204629452+0.9..."` | E:`"-0.000187346204629478+0.9..."` / W:`"-0.000187346204629478+0.9..."` | `string_diff`×1 — `IMTAN("3+4i")` 末位 14 位精度差（~2.6e-17 格式化差异） |
| `MODE.MULT` | 1 (1/0) | 14 | `extra.rs:2677` | `=MODE.MULT(Data!$B$2)` | `#N/A` | E:`#VALUE!` / W:`#VALUE!` | `error:#N/A_vs_#VALUE!`×1 — 同 MODE.SNGL |
| `MODE.SNGL` | 1 (1/0) | 13 | `extra.rs:2652` | `=MODE.SNGL(Data!$B$2)` | `#N/A` | E:`#VALUE!` / W:`#NAME?` | `error:#N/A_vs_#VALUE!`×1 — 单格空白引用应返 `#VALUE!` |
| `NORM.S.DIST` | 1 (1/0) | 22 | `extra.rs:757` | `=NORM.S.DIST(4,Data!$B$2)` | `0.9999683287581669` | E:`0.00013383022576488537` / W:`0.00013383022576488537` | `number_diff`×1 — 同 `cum()` 空白格 |
| `POISSON` | 1 (1/0) | 60 | `extra.rs:813` | `=POISSON(2,5,Data!$B$2)` | `0.12465201948308119` | E:`0.08422433748856833` / W:`0.08422433748856835` | `number_diff`×1 — 同 `cum()` 空白格 |
| `POISSON.DIST` | 1 (1/0) | 61 | `extra.rs:813` | `=POISSON.DIST(2,5,Data!$B$2)` | `0.12465201948308119` | E:`0.08422433748856833` / W:`#NAME?` | `number_diff`×1 — 同 `cum()` 空白格 |
| `RANK.AVG` | 1 (1/0) | 92 | `extra.rs:2408 (+ mod.rs:9754)` | `=RANK.AVG(4,Data!$B$3)` | `#VALUE!` | E:`#N/A` / W:`#N/A` | `error:#VALUE!_vs_#N/A`×1 |
| `T.DIST` | 1 (1/0) | 84 | `extra.rs:1044` | `=T.DIST(1.5,10,Data!$B$2)` | `0.9177463367772618` | E:`0.1274447942870917` / W:`#NAME?` | `number_diff`×1 — 同 `cum()` 空白格 |

---

### 3.4 Group D (`array-rs`) — 共 **18 项**（全部 Matrix、全部非 locale）

**文件归属**：`array.rs`, `array_prefix.rs`, `grouped.rs`。

| 函数 | 数量 (非locale/locale) | 冻结核心用例 | 实现位置 | 代表公式 | CELLAN | Excel / WPS | 差异签名与根因备注 |
|---|---:|---:|---|---|---|---|---|
| `DROP` | 3 (3/0) | 0 | `array.rs:503` | `=DROP(Data!$B$35,2)` | `#DIV/0!` | E:`#NAME?` / W:`#CALC!` | `error:#DIV/0!_vs_#CALC!`×1; `error:#N/A_vs_#CALC!`×1; `type:error:#VALUE!_vs_array`×1 — 单格错误数组 DROP(2) 超出行数先判空集返 `#CALC!`；rows=blank 应视为 0 返原数组 |
| `EXPAND` | 3 (3/0) | 0 | `array.rs:703` | `=EXPAND(Data!$B$35,3)` | `array(3x1)` | E:`#NAME?` / W:`#DIV/0!` | `type:array_vs_error:#DIV/0!`×1; `type:array_vs_error:#N/A`×1; `type:array_vs_error:#VALUE!`×1 — 单格错误值不应扩张成数组，直接传播标量错误 |
| `FILTER` | 2 (2/0) | 0 | `array.rs:94,498 (mod.rs:4445 路由)` | `=FILTER(Data!$B$35,Data!$D$2:$D$6>15)` | `#DIV/0!` | E:`#VALUE!` / W:`#VALUE!` | `error:#DIV/0!_vs_#VALUE!`×1; `error:#N/A_vs_#VALUE!`×1 — 1x1 标量错误与多行 include 维度不匹配先报 `#VALUE!` |
| `GETPIVOTDATA` | 2 (2/0) | 22 | `grouped.rs:5 (get_pivot_data)` | `=GETPIVOTDATA(Data!$B$35,Data!$O$1)` | `#DIV/0!` | E:`#REF!` / W:`#REF!` | `error:#DIV/0!_vs_#REF!`×1; `error:#N/A_vs_#REF!`×1 — 先校验 `nodes[1]` 是否位于透视表（返 `#REF!`）再传播 `nodes[0]` 错误 |
| `MMULT` | 2 (2/0) | 74 | `array.rs:724` | `=MMULT(Data!$B$35,Data!$K$14:$L$15)` | `#VALUE!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#VALUE!_vs_#DIV/0!`×1; `error:#VALUE!_vs_#N/A`×1 — 含错误单元格时优先传播原错误（`#DIV/0!`/`#N/A`）而非维度 `#VALUE!` |
| `SEQUENCE` | 2 (2/0) | 0 | `array.rs:152` | `=SEQUENCE(-1,2)` | `#CALC!` | E:`#VALUE!` / W:`#VALUE!` | `error:#CALC!_vs_#VALUE!`×2 — 负数 rows/cols 应返 `#VALUE!` 而非 `#CALC!` |
| `SORTBY` | 2 (2/0) | 0 | `array.rs:424 (mod.rs:4445 路由)` | `=SORTBY(Data!$B$35,Data!$E$2:$E$6)` | `#VALUE!` | E:`#DIV/0!` / W:`#DIV/0!` | `error:#VALUE!_vs_#DIV/0!`×1; `error:#VALUE!_vs_#N/A`×1 — 1x1 标量错误先传播原错误（`#DIV/0!`/`#N/A`）而非 `#VALUE!` |
| `GROUPBY` | 1 (1/0) | 0 | `grouped.rs:779 (grouped_formula)` | `=GROUPBY(Data!$B$35,Data!$Q$2:$Q$11,SUM)` | `#DIV/0!` | E:`#NAME?` / W:`#VALUE!` | `error:#DIV/0!_vs_#VALUE!`×1 — 单格错误 `row_fields` 与多行 `values` 维度不匹配先报 `#VALUE!` |
| `TAKE` | 1 (1/0) | 0 | `array.rs:503` | `=TAKE(Data!$D$14:$F$16,Data!$B$2)` | `#VALUE!` | E:`#NAME?` / W:`#CALC!` | `error:#VALUE!_vs_#CALC!`×1 — rows=blank (`Data!$B$2`) 视为 0 行应返 `#CALC!` 而非 `#VALUE!` |

---

## 4. 冻结基线（14,737 核心）防回归红线清单

以下高频或带 `expectation_profile` 覆盖的函数本次均在修复清单中，**任何改动完成后必须跑通 17,579 冻结基线门禁（`core_case_ids.txt` `14,737 / 14,737 PASS`、`FORMULA_CHANGED=0`、`NO_CACHE=0`）**：

| 风险级别 | 涉及函数 | 核心用例数 / Profile 覆盖 | 关键防回归约束 |
|---|---|---|---|
| **极高** | `VLOOKUP` / `HLOOKUP` / `MATCH` | 110 / 92 / 89 | `SEM-VLOOKUP-0098/0099`、`SEM-HLOOKUP-0089/0090`（键 `1` 命中、列号 `0`/`-1`）必须继续返回 `#VALUE!`；通配符匹配、整列裁剪与精确哈希缓存不得回归。 |
| **极高** | `XNPV` / `ODDFPRICE` / `ODDFYIELD` / `STEYX` / `NPV` | 35(14 prof) / 18(6 prof) / 18(6 prof) / 10(1 prof) / 36(1 prof) | `XNPV` 14 项零/负贴现率在 Excel 2021 profile 下返回 `#NUM!`；`ODDF*` 12 项与 `STEYX` 共线项均有冻结 profile 预期，不可破坏！ |
| **高** | `PRICE` / `YIELD` / `DURATION` / `MDURATION` / `COUP*` | 37×4 + 60×5 = 448 核心用例 | 修改 `coupon_days`（`basis=2,3`）与 `settlement=0` 时，必须确认 300 项 `COUP*` 与 148 项 `PRICE/YIELD/DURATION/MDURATION` 核心用例全绿，尤其是 `COUPDAYSNC` 与 `PRICE` 在 `basis=2,3` 下是否存在各自独立公式！ |
| **高** | `DATE` / `EDATE` / `EOMONTH` / `DAYS` / `WORKDAY.INTL` / `NETWORKDAYS.INTL` | 33 / 73 / 73 / 25 / 259 / 163 | `DATE(1900,1,0)` / 1900 闰年序列 `60` / 1904 日期体系（`date_system.rs`）不可回归；`WORKDAY.INTL`/`NETWORKDAYS.INTL` 有 422 项核心用例，只拦截 `FValue::Bool` 勿伤数字与日期文本！ |
| **高** | `PMT` / `PV` / `NPER` / `PPMT` / `RATE` | 109 / 109 / 109 / 60 / 109 | `RATE` 多根选根（如 `NUM-RATE-0024`）曾在 `aedce48` 专门校准，仅处理 `pmt=0` 退化无解路径。 |
| **高** | `PERCENTILE*` / `QUARTILE*` / `RANK*` / `LARGE` / `SMALL` / `TRIMMEAN` / `PERCENTRANK*` | 累计 >700 核心用例 | 保留单格引用 `Arg::Range` 后，直接字面量调用（如 `=NPV(0.05,"5")`）仍需保持原 `Arg::Val` 强转行为。 |
| **中** | `CHISQ.DIST` / `EXPON.DIST` / `EXPONDIST` / `POISSON*` / `T.DIST` / `NORM.S.DIST` / `HYPGEOM.DIST` | 累计 >375 核心用例 | 改 `cum()` 时务必区分“参数缺失 `None`（旧兼容函数才默认 true）”与“显式传入空白格 `Some(blank)`（应为 `false`）”，严禁破坏 `HYPGEOMDIST`/`NEGBINOMDIST` 旧函数单点概率回归！ |
| **中** | `MMULT` / `GETPIVOTDATA` / `SUBTOTAL` | 74 / 22 / 43 | `SUBTOTAL` 仅修正字面 `#REF!` 参数不被吞为 `#VALUE!`，保留隐藏行、嵌套 `SUBTOTAL` 忽略和 3D 引用报错。 |

---

## 5. 推荐并发执行编排（4 Worker 零冲突并行）

| 并发 Worker | 负责 Group | 独占修改文件 | 目标清零数 | 推荐验收命令（各自自测后统一合入再跑全套） |
|---|---|---|---:|---|
| **Worker 1 (`fix-core-eval`)** | **Group A** | `mod.rs`, `func_id.rs`, `eval_steps.rs`, `compiled.rs`, `lookup_cache.rs`, `value.rs`（可选 `model.rs`） | **46**（含 6 Corpus + 38 查找 + 解锁 75+ 单格引用） | `cargo test --offline -p sheetcore` + `formula_diff recalc-workbook` + `scan-corpus`（验证 6 真实工作簿 bug 清零） |
| **Worker 2 (`fix-functions`)** | **Group B** | `functions.rs`（及 `dist.rs`/`number_text.rs` 若需） | **75**（81 减 6 `paired_numbers`） | `cargo test --offline -p sheetcore` + `eval-batch` 复测 B 组 30 函数与 `DATE(1900,0,31)` |
| **Worker 3 (`fix-extra`)** | **Group C** | `extra.rs`（及 `extra/*.rs`） | **322**（316 + Group B 6 `paired_numbers`；其中 297 非 locale，25 locale 按策略处理） | `cargo test --offline -p sheetcore` + `eval-batch` 复测 C 组 98 函数与 `ISOWEEKNUM(1)` |
| **Worker 4 (`fix-array`)** | **Group D** | `array.rs`, `array_prefix.rs`, `grouped.rs` | **18** | `cargo test --offline -p sheetcore` + `eval-batch` 复测 D 组 9 函数 |

**集成后全链路门禁**：
1. `cargo test --offline -p sheetcore --test formula_diff_regression`（全绿）
2. `python scripts\formula_diff\run_suite.py --pipelines a,b,c,d,e --engine both`：
   - Pipeline (a)：`14,737 / 14,737` 冻结核心 0 回归、`FORMULA_CHANGED=0`、`NO_CACHE=0`；
   - Pipeline (b)：6 个真实工作簿确认 `CELLAN_BUG` 从 `6 → 0`；
   - Pipeline (c)：非 locale `CELLAN_BUG` 从 `423 → 接近 0`；
   - Pipeline (d)：Fuzzer `CELLAN_BUG` 从 `6 → 0`；
   - Pipeline (e)：Stateful 维持全 0 差异。
