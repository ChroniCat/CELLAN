# CELLAN 公式差分测试基线与本机环境审计报告

- **审计时间**：2026-12-06（Asia/Shanghai）
- **代码库基线**：worktree `F:\finance-native-sheets-ready\.worktrees\formula-diff-testing`（分支 `codex/formula-diff-testing`，基线 `origin/main` = `76a73bebc5470fc9c5d2540f81a810ef7f3963aa`）
- **外部只读资产源**：`D:\CELLAN-acceptance\`（严格只读审计，未修改任何文件）
- **审计范围**：
  1. `D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\` 全量资产、工具接口、历史演进与遗留缺口；
  2. `D:\CELLAN-acceptance\` 根目录 6 个独立工作簿（4 个 `.xlsx` + 2 个 BIFF8 `.xls`）结构、缓存与公式画像；
  3. 本机 Excel / WPS COM 能力与坑点实测、Python 依赖生态及进程隔离约束；
  4. 当前 `origin/main`（`76a73beb`）中 `sheetcore` 500 个内置函数与现有公式测试（`qa06_*` 及集成测试）相对 17,579 基线的能力缺口分析。

---

## 1. `D:\CELLAN-acceptance` 基线资产清点

### 1.1 冻结基线包总览（`CELLAN_formula_baseline_Excel2021_20326_UTF8_r1`）

基线标识为 **`CELLAN_6c645ee_Excel2021_20326_zhCN_UTF8_baseline_r1`**（基于 CELLAN 提交 `6c645eefb899fbb110c92240a3465e8dc75cb509` 的 `candidate-1.2` 工作簿，于 2026-12-01 冻结），面向本机 **Microsoft Excel 2021 Build 20326（`16.0.20326.20318` / `HomeStudent2021Retail` / UI 2052 `zh-CN` / `GetACP=65001` / `Date1904=false`）**。

#### 核心顶层文件清单

| 文件名 | 大小 | 角色与关键信息 |
|---|---:|---|
| `04_CELLAN_formula_diagnostics_6c645ee.xlsx` | 2,146,438 B | 源测试工作簿原件（SHA-256 `d62211ad...1c315`）。112 张工作表、55,207 个公式格、**0 个预填缓存**（强制被测软件真实重算），18 个定义名称，24 张输入页共 10,539 输入格，默认压力开关 `00_说明!B9=0` |
| `Excel_reference.xlsx` | 2,443,089 B | 本机 Excel 2021 原生重算参考件（SHA-256 `1948a0fc...b1d8`）。55,207 个公式格 100% 缓存，含 `xl/metadata.xml` 与 `xl/richData/*` 富错误元数据，见证 `00_说明!B5/B6` 经 `462→465→462` 校验 |
| `Excel_reference.xlsx.environment.json` | 1,349 B | Excel 采集环境元数据（版本、Build、代码页 `65001`、`CalculationState=0`、`ForceFullCalculation=false`、采集耗时 ~15.5s） |
| `cases_manifest.json` | 19,015,379 B | 机器可读全集清单（SHA-256 `dfeec694...14ea`），共 **17,579 条案例**（17,487 标量 `cases` + 92 数组溢出块 `arrays`），外加 **33 条未执行的动态变更步骤 `mutations`** 与 503 条 `coverage` 注册记录 |
| `compare_recalculated.py` | 36,430 B | 独立无求值比较器（仅依赖 Python 3 标准库，SHA-256 `8d87e43d...4b1c`），直接解析 XLSX XML 缓存与富错误元数据，校验工作簿/案例/公式身份并输出 `summary.json` 与 `differences.csv` |
| `capture_excel_reference.ps1` | 11,976 B | PowerShell 5.1 Excel COM 参考采集脚本（已修 `forceFullCalc=1` 导致 `xlPending`、boxed `Value2` 赋值异常、未关闭前求哈希锁文件三大历史问题） |
| `core_case_ids.txt` | 251,691 B | 已冻结严格核心门禁集合：**14,737** 条 CASE_ID（`status == required && !resource_heavy`），覆盖 438 个公开函数的主用例 |
| `extended_observed_pass_ids.txt` | 13,178 B | 806 条 `version_sensitive` 中在本机 Excel 2021 观测通过的补充 ID（未自动升级入核心） |
| `baseline_case_scope.csv` | 1,767,043 B | 全部 17,579 案例的分桶分类（核心 / 补充观测 / 未校准版本 / 审查 / 环境 / 压力） |
| `function_coverage.csv` | 73,138 B | 503 条函数与构造项覆盖统计（覆盖全部 500 个已实现函数） |
| `baseline_acceptance.json` / `BASELINE_ACCEPTANCE_zh_CN.txt` / `README_zh_CN.txt` | 5.9 KB / 9.2 KB / 2.8 KB | 冻结范围、不可变身份哈希、证据层级、四格富错误闭合依据与未认证边界声明 |
| `input_fixtures.json` / `native_expectation_profile.json` / `SHA256SUMS.txt` | 1.2 MB / 116 KB / 15.7 KB | 输入页夹具快照、89 项本机兼容性 profile 覆盖（82 项保留独立数学参照、7 项仅本机语义）、全包 138 文件校验清单 |
| `CELLAN_saved.xlsx` | 2,684,046 B | 首轮 CELLAN 1.94（`da855e90`）GUI 重算另存样本（对应 `diff_cellan/`） |

#### 关键子目录与历史演进链路（已做到哪一步）

从 2026-12-01 至 2026-12-02，基线目录完整记录了 CELLAN 公式引擎的 6 轮迭代闭环：

| 阶段目录 | CELLAN 提交 / 对象 | 核心结果与关键发现 |
|---|---|---|
| `calibration_excel/` + `audit/` + `native_evidence_v1_1/` + `native_evidence_v1_2/` + `history/` | Excel 2021 Build 20326 校准 | 冻结 14,737 核心全 PASS（含 4 格 `VLOOKUP/HLOOKUP` 富错误 `errorType=2` 经限定范围观测规则闭合；`--strict-rich-errors` 可复现旧读取器 4 项 `RICH_VALUE_UNRESOLVED`）。全集：PASS 15,543、MATCH_REVIEW 711、VERSION_DIFF 1,060、DIFF_REVIEW 262、SKIP_HEAVY 3。 |
| `diff_cellan/` | `da855e90`（v1.94 首测） | 核心 14,274/14,737 PASS（96.86%），发现 **463 项核心差异**（380 FAIL + 83 PROFILE_DIFF）：债券日数 `basis=3`（85）、贝塞尔 `(x,n)` 参数反序（83）、奇异首末期债券 `ODDF*/ODDL*`（66）、离散分布 `HYPGEOMDIST/NEGBINOMDIST` 旧函数默认累积（59）、结构化表 XML 前缀 `x:tableColumn`（46+1）、进制补码/位宽（29）、复数（27）、`CONVERT` 单位（20）、`XNPV` 负利率（16）、折旧 `AMORLINC/AMORDEGRC`（10）、`RATE` 选根（4）等。 |
| `verified_aedce48/` | `aedce48d`（463 项全修） | 核心 **14,737/14,737 PASS（100%）** + 补充观测 **806/806 PASS**。全集：PASS 16,567、MATCH_REVIEW 907、DIFF_REVIEW 64、VERSION_DIFF 18、FORMULA_CHANGED 20（`GROUPBY`/`PIVOTBY` `_xleta.` 前缀）、SKIP_HEAVY 3。 |
| `wps_29690_20261201/` | WPS 12.1.0.29690 三方对拍 + 工程复审 | 1. WPS 跑 14,737 核心：12,770 PASS、1,941 FAIL、24 PROFILE_DIFF、2 FORMULA_CHANGED；其中 **1,879 项为 WPS 对 53 个函数返回 `#NAME?`**，另有 18 项因 WPS 将透视表字段“Net合计”改名“Net合计2”致 `GETPIVOTDATA` 报 `#REF!`。<br>2. 在 Excel 2021 不支持的 1,060 项 `VERSION_NOT_CALIBRATED` 中，**WPS 与 CELLAN 吻合 919 项**（覆盖 `BYROW/TAKE/FILTER/REDUCE/MAP/TEXTBEFORE/TEXTAFTER/LET/MAKEARRAY/CHOOSECOLS/CHOOSEROWS/SCAN/EXPAND/TEXTSPLIT/WRAP*/BYCOL/DROP/TOCOL/TOROW/LAMBDA/HSTACK/VSTACK/ISOMITTED/SORTBY/PERCENTOF`）。<br>3. 暴露 CELLAN 三大 **XLSX 往返互操作缺陷**：4 格裸写 `#CALC!` 致 Excel 打开报 1004；183/1,436 个单格数组锚点丢失数组属性（`CMP-LET-0015` 复算错为 2）；`LET/LAMBDA` 局部参数丢 `_xlpm.`（`CMP-LET-0021` `second` 被误认内建 `SECOND`）。 |
| `xlsx_roundtrip_fix_20261201/` | `2e9d77b` → `4b5697f` | 修复三大 XLSX 往返缺陷（富错误元数据、1,436/1,436 数组锚点保留、`_xlpm.` 作用域保留）。Excel 2021 与 WPS 29690 重新打开 `CELLAN_saved.xlsx` 全量重算，**相对直接打开原件 0 值变化**。 |
| `confirmed_calculation_fixes_20261201/` | `5af4657` → `91b24bb` → `d0e7f60` → `fc779c9` → `f057a9a` | 修复 34 项原生兼容问题 + 14 项现代函数 + 7 项 ETS（`BIT*`、`SERIESSUM`、`ADDRESS`、`DOLLAR/FIXED/VALUE`、`VALUETOTEXT/ARRAYTOTEXT/ENCODEURL`、`REGEX*` PCRE2、`LAMBDA/ISOMITTED`、`*B` 字节函数、`BINOM.INV/CRITBINOM`、`FORECAST.ETS*`）。`VERSION_DIFF` 从 18 降至 **4**；同时修复稀疏表移动与协同测试。 |
| `native_consensus_20261202/` | `aeefad70`（历史最新验收） | 消除 20 项 `GROUPBY/PIVOTBY` `FORMULA_CHANGED` → **`formula_identity_or_cache_issues = 0`**。全集 17,579：**16,599 PASS（核心 14,737/14,737）、912 MATCH_REVIEW、61 DIFF_REVIEW、4 VERSION_DIFF、3 SKIP_HEAVY**；CELLAN 二次重开另存 18,782 格 **0 差异**；开启压力开关 `B9=1` 后 3 项重压力用例全部算出正确值（`SEM-COUNTBLANK-0017=17179869183`、`SEM-SUMIF-0103=800`、`SEM-AVERAGEIF-0102=400`）。并完成 ETS 历史 6,928/6,928、不规则步长 51,785/51,837、全半角/搜索等专项验证。 |
| `generation_sources/` | 基线生成器与审计源码 | 包含 `numeric_generate.py`、`semantic_generate.py`、`composite_generate.py`、`root_cases.py`、`assemble.py`、`build.mjs`（Node 构建 XLSX）、`formula_codec.py`、`registry.json`（503 项）、`schema_audit/`（OOXML XSD）及 `frozen_comparator_regressions/`（195 项比较器回归）。 |

#### `aeefad70` 之后至当前 `HEAD`（`76a73beb`）的回归风险

`git log aeefad70..76a73beb` 显示中间合入了大量涉及重算、依赖图、IO、稀疏存储、溢出收敛与事务提交的重大改动（包括 M2–M6 架构收敛、`2d613a71` 稀疏重算/溢出收敛/deps 优化、`6041d359` OOXML/BIFF8 读写加速、`2e863866` 整列聚合/批量重算范围优化、`51dd7e0c` 前缀 OOXML/结构重算、`5c4a9285`/`dd16029c`/`4872d9b8` 溢出与 BIFF8 改动），而 **`aeefad70` 之后尚未在 17,579 基线上做过全量复验**。

#### 历史最新残余差异（`native_consensus_20261202` @ `aeefad70`）

1. **4 项 `VERSION_DIFF`**：全部为 `TEXTBEFORE("", "-", ±1/±2)`（`SEM-TEXTBEFORE-0045..0048`），清单预期 `""`，CELLAN 与 WPS 均返回 `#VALUE!`，Excel 2021 因不支持 `TEXTBEFORE` 返回 `#NAME?`。
2. **61 项 `DIFF_REVIEW`**：集中在 `BESSELK`（11）、`CHAR`（8）、`CODE`（8）、`FORECAST.ETS.SEASONALITY`（6）、`LENB`（5）、`TEXTAFTER`（4）、`ADDRESS`（3）、`DBCS`（2）、`ASC`（2）、`DOLLAR`（2）等。
3. **专项已知残余**：ETS 不规则步长 51,837 探针中剩余 52 项差异（17 数值差、34 预期错误、1 意外错误）；ETS 扩展域 `domains` 798 项与 `auto`/`freq` 自动周期检测差异。

---

### 1.2 `compare_recalculated.py` 接口、口径与 `cases_manifest.json` 结构

#### CLI 接口与输出规范

```powershell
python D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\compare_recalculated.py `
  <CELLAN_saved.xlsx> `
  --manifest D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\cases_manifest.json `
  --reference D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx `
  --output <out_dir> [--include-passes] [--strict-rich-errors]
```

- **进程退出码**：只要文件可读取就返回 `0`，**绝不能以退出码判断通过**；自动化门禁必须解析 `<out_dir>/summary.json` 的 `required_counts` / `counts` / `reference_differences` / `reference_identity_or_cache_issues`，并按 `core_case_ids.txt` 过滤 `<out_dir>/differences.csv`（24 列，UTF-8 BOM）。
- **严格身份校验（任一失败直接覆写 `status`，不接受缓存值）**：
  - 工作簿级：`00_说明!B16 == manifest.commit`（`6c645eef...`）→ 否则 `BOOK_COMMIT_MISMATCH`；`00_说明!B34 == manifest.suite_id`（`1a7886c8...`）→ 否则 `BOOK_SUITE_MISMATCH`；压力开关读取 `00_说明!B9 == 1`。
  - 案例级：标量核对 `A{row} == id`，数组核对 `B{block_row}` 等于或以 `id + " ｜ "` 开头 → 否则 `CASE_ID_CHANGED`；目标格缺 `<f>` → `FORMULA_MISSING`；公式为空或共享锚点丢失 → `FORMULA_UNRESOLVED`；规范化公式（剥离 `_xlfn./_xlws./_xlpm.`、展开整行整列引用 `A:A`/`1:1`、规范数字字面量、保留引号与空格交集）与 `native_formula`（缺省 `formula`）不一致 → `FORMULA_CHANGED`。
- **缓存与值比对口径**：
  - 缺 `<v>`（或 `t != "str"` 且 `v.text is None`）→ `NO_CACHE`（**关键**：公式空串 `""` 必须保存为 `t="str"` 且带 `<v/>`，不能省略 `<v>`）。
  - 富错误：当 `t="e"` 且 `vm` 非零时，沿 `xl/metadata.xml` → `XLRICHVALUE` → `rdRichValue` / `rdRichValueStructure` 解析 MS-XLSX 错误码 `{4:#NAME?, 8:#SPILL!, 9:#CONNECT!, 10:#BLOCKED!, 11:#UNKNOWN!, 12:#FIELD!, 13:#CALC!, 14:#BUSY!, 17:#BUSY!, 19:#TIMEOUT!}`；失败报 `RICH_VALUE_UNRESOLVED`（4 格 `SEM-VLOOKUP-0098/0099`、`SEM-HLOOKUP-0089/0090` 默认启用限定观测规则，`--strict-rich-errors` 可关闭）。
  - 数值比较：`math.isfinite(actual)` 且 `abs(a - e) <= max(abs_tol, rel_tol * abs(e))`；类型必须严格一致；数组块除逐格核对 `rows × cols` 外，还会核对紧邻右侧 1 列与下方 1 行哨兵格必须为 `blank`（否则报 `EXTRA_COLUMN` / `EXTRA_ROW`）。
- **状态分类**：`PASS`、`FAIL`、`PROFILE_DIFF`（与指定 Excel profile 不符，另附 `canonical_value_match`）、`VERSION_DIFF`、`MATCH_REVIEW`、`DIFF_REVIEW`、`SKIP_HEAVY`、`NO_CACHE`、`RICH_VALUE_UNRESOLVED` 及身份错误。

#### `cases_manifest.json` 结构摘要

顶层键：`schema_version(1)`, `commit`, `suite_id`, `suite_version("candidate-1.2")`, `calibration_profile`, `stats`, `cases(17487)`, `arrays(92)`, `mutations(33)`, `coverage(503)`。

- **标量案例（17,487）状态分布**：`required: 14,738`（含 1 项 `resource_heavy`）、`version_sensitive: 1,777`、`review: 597`、`environment_sensitive: 375`。核心字段：`id, group, function, functions, formula, native_formula, expected{type,value}, canonical_expected?, abs_tol, rel_tol, oracle, status, dynamic, sheet, actual_cell, row, require_array_context?, resource_heavy?`。
- **数组溢出案例（92）状态分布**：`version_sensitive: 89`、`review: 3`（覆盖 30 个函数/构造，含 `block_row, rows, cols, expected{type:"array", value:[[...]]}`）。
- **动态变更步骤（33 条 `mutations`）**：位于工作表 `03_重算步骤`，覆盖锚点展开失效（`SEM-MUT-ANCHOR`）、`INDEX/MATCH` 刷新（`SEM-MUT-LOOKUP`）、`LET`/`MAP`/闭包捕获、`SEQUENCE`/`OFFSET`/`FILTER` 动态尺寸与形状变更等（`CMP-MUT-001..031`），包含 `steps[{cell, from, to}]`、`checkFormula`、`before`、`after`、`restore`，**历史上从未自动化逐项执行**。

---

### 1.3 `D:\CELLAN-acceptance\` 根目录 6 个独立工作簿清点

6 个独立工作簿合计 **99 张工作表、2,916,507 个单元格、317,849 个公式单元格**（仅 `03_data_pivots.xlsx` 有 1 格无缓存）。具体画像如下：

| 工作簿 | 格式 / 大小 | 表数 | 总单元格 | 公式格数 | 已缓存 / 无缓存 | 公式类型分布 | 缓存类型分布 | 错误缓存明细 | 易失公式 | 独立函数数 | 名称 / 表 / 透视 / 外链 |
|---|---|---:|---:|---:|---:|---|---|---|---:|---:|---|
| `01_formula_engine.xlsx` | XLSX / 1.80 MB | 29 | 157,841 | 92,758 | 92,758 / 0 | normal 78,270; shared 14,335; array 153 | n 83,200; str 9,536; b 17; e 5 | `#DIV/0!`/`#N/A`/`#NUM!`/`#VALUE!`/`#NULL!` 各 1 | 4 | 270 | 22 / 1 / 0 / 2 (`02`,`03`) |
| `02_rendering_layout.xlsx` | XLSX / 2.70 MB | 26 | 187,217 | 42,977 | 42,977 / 0 | normal 28,642; shared 14,335 | n 38,792; str 4,170; e 15 | `#N/A`: 15 | 0 | 21 | 14 / 14 / 0 / 2 (`01`,`03`) |
| `03_data_pivots.xlsx` | XLSX / 11.79 MB | 25 | 1,701,407 | 46,037 | 46,036 / **1** | normal 31,702; shared 14,335 | n 29,725; str 16,237; b 74 | 0 | 0 | 35 | 26 / 5 / 4 / 2 (`01`,`02`) |
| `绩效大表-5月(1).xlsx` | XLSX / 2.61 MB | 5 | 443,877 | 15,465 | 15,465 / 0 | shared 13,105; normal 2,360 | str 13,212; e 2,253 | `#REF!`: 2,253 | 0 | 3 | 2 / 0 / 1 / 0 |
| `汇总附表.xls` | BIFF8 / 1.94 MB | 4 | 5,529 | 5,205 | 5,205 / 0 | normal 5,183; shared/arr 22 | e 5,131; n 49; str 25 | `#REF!`: 5,080; `#N/A`: 51 | 0 | 3 | 1 / 0 / 0 / 3 |
| `货柜跟踪表.xls` | BIFF8 / 27.36 MB | 10 | 420,636 | 115,407 | 115,407 / 0 | normal 83,283; shared/arr 32,124 | n 56,563; e 32,556; str 26,268; `""` 20 | `#REF!`: 16,559; `#N/A`: 15,994; `#DIV/0!`: 3 | 4 | 14 | 12 / 0 / 0 / 8 |
| **合计** | — | **99** | **2,916,507** | **317,849** | **317,848 / 1** | — | — | **40,000** | **8** | — | — |

#### 关键特征与 `scan-corpus` / COM 复核注意事项

1. **三表互链套件（`01` / `02` / `03`）**：三本工作簿互为外部链接目标（`共享接口` 与 `外部链接测试` 页含大量 `'[1]共享接口'!$B$5`、`'[2]共享接口'!` 跨簿公式），且 `calcPr` 均含 **`forceFullCalc="1"`**。
   - 对 `scan-corpus`：离线打开单簿时外部链接依赖外部缓存，建议对含 `[n]` 外部引用的公式单独打标，区分“外部链接不可达”与“纯内部公式差异”。
   - 对 COM 复核：若 Excel 2021 Build 20326 直接打开含 `forceFullCalc="1"` 的工作簿，会触发 `CalculationState` 永久停留 `xlPending (2)`；打开后必须设 `$book.ForceFullCalculation = $false`。
   - `03_data_pivots.xlsx` 唯一 1 格无缓存公式为 `文本键边界!B29`（`=""`，`t="str"` 但 XML 中缺少 `<v>` 元素）。
   - `01_formula_engine.xlsx` 覆盖 270 个函数（含 153 个数组公式、深度依赖链 16,384 格、混合锚定 24,576 格、跨表依赖 8,000 格、现代/数组/数据库/Unicode/精度专题页，Top 函数为 `MOD/IF/ROUND/ABS/ISNUMBER/INDEX/MATCH/IFERROR/SUMPRODUCT/SUM/NA/SQRT/AND/VLOOKUP/XLOOKUP`）。
2. **真实业务大表（`绩效大表-5月(1).xlsx`、`汇总附表.xls`、`货柜跟踪表.xls`）**：
   - `绩效大表-5月(1).xlsx`：以共享公式为主（13,105/15,465），主要为字符串拼接（`=B2&E2`）及 `VLOOKUP`(6,822) / `LEFT`(5,074) / `LEN`(4,487)，含 2,253 个原有 `#REF!` 缓存和 1 个数据透视表。
   - `汇总附表.xls`：BIFF8 格式，含 3 个外部链接、5,080 个 `#REF!` 与 51 个 `#N/A` 缓存，高频函数 `IF`(5,047) / `VLOOKUP`(106) / `SUM`(9)。
   - `货柜跟踪表.xls`：27.4 MB BIFF8 大表，115,407 公式格（32,124 共享/数组），含 8 个外部链接、16,559 `#REF!` + 15,994 `#N/A` 缓存及 4 个易失 `TODAY()`，高频函数 `VLOOKUP`(70,255) / `IF`(39,342) / `LEN`(4,902) / `FIND`(2,451) / `MID`(2,451) / `SUM`/`LOOKUP`/`YEAR`/`MONTH`/`CONCATENATE`/`SUBTOTAL`。

---

## 2. 本机测试环境探查（Excel / WPS COM & Python）

> 探测已严格验证进程隔离：探测前后 `EXCEL.EXE` 为 **0**，本机既有用户 WPS 进程（`et.exe` PID `45744`、`wps.exe` PID `9292/31572/64824`）未被触碰，无任何新增残留进程。

### 2.1 Python 与依赖生态

- **解释器**：`Python 3.13.5`（`C:\Program Files\Python313\python.exe`）
- **已装关键包**：`openpyxl`、`win32com`（pywin32）、`comtypes`、`numpy`、`scipy`、`pandas`、`lxml`、`pytest` 均**可用**。
- **未装包**：`xlrd` 未安装（`.xls` 读取由 Rust `sheetcore` 承担，或用纯 Python OLE2/BIFF8 解析）。
- **Shell 与区域**：Windows 64-bit NT 10.00，Windows PowerShell `5.1.26100.9711`，`GetACP = 65001`，`GetOEMCP = 65001`，本机区域货币符号为 `$`（`DOLLAR(0,2) == "$0.00"`，Excel 与 WPS 一致）。

### 2.2 Microsoft Excel vs WPS Spreadsheets COM 实测对比

分别通过 Python `win32com.client.DispatchEx` 与 Windows PowerShell 5.1 `New-Object -ComObject` 完成只读实测：

| 维度 | Microsoft Excel (`Excel.Application`) | WPS 表格 (`KET.Application`) |
|---|---|---|
| 可执行文件与版本 | `C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE`<br>`16.0.20326.20318`（Build 20326, `HomeStudent2021Retail`, x64） | `C:\Users\Administrator\AppData\Local\Kingsoft\WPS Office\12.1.0.29690\office6\et.exe`<br>`12.1.0.29690`（x86） |
| COM 自报属性 | `Name="Microsoft Excel"`, `Version="16.0"`, `Build=20326`, `LanguageID_UI=2052`, `Date1904=false` | `Name="Microsoft Excel"`, `Version="12.0"`, `Build=29690`, `LanguageID_UI=2052`, `Date1904=false` |
| 私有实例隔离 | `DispatchEx` 与 PS `New-Object` 均拉起独立 `EXCEL.EXE`（`Workbooks.Count=0`） | `DispatchEx` 与 PS `New-Object` 均拉起**独立私有 `et.exe`**（`Workbooks.Count=0`，不复用既有 PID 45744） |
| `Range.Formula2` | **支持**（单格与 2D `object[,]` 批写均成功） | **支持**（单格与 2D `object[,]` 批写均成功） |
| `HasSpill` / `SpillingToRange` | **支持**（`SEQUENCE(2,3)` → `$E$1:$G$2`，`FILTER` → `$E$5:$F$5`） | **支持**（`SEQUENCE(2,3)` → `$E$1:$G$2`，`FILTER` → `$E$5:$F$5`） |
| `CalculateFullRebuild()` | **支持** | **支持** |
| 2,000 公式批量吞吐实测 | 批写 `12.1 ms` + 重算 `1.1 ms` + 批读 `1.6 ms` = **14.8 ms**（~135k/s） | 批写 `37.7 ms` + 重算 `18.2 ms` + 批读 `2.5 ms` = **58.4 ms**（~34k/s） |
| `#SPILL!` 读值实测 | `Value2 = -2146826243` (`0x800A07FD`, CVErr `2045`)；**`Text = "#溢出!"`（中文！）** | `Value2 = -2146826243` (`0x800A07FD`, CVErr `2045`)；`Text = "#SPILL!"` |
| `#CALC!` 读值实测 | `Value2 = -2146826238` (`0x800A0802`, CVErr `2050`)；`Text = "#CALC!"` | `Value2 = -2146826238` (`0x800A0802`, CVErr `2050`)；`Text = "#CALC!"` |
| 365 新函数支持（实测） | 支持 `LET/XLOOKUP/FILTER/SEQUENCE/SORT/UNIQUE`；**不支持** `TAKE/DROP/TEXTBEFORE/TEXTAFTER/TEXTSPLIT/LAMBDA/MAP/SCAN/REDUCE/BYROW/BYCOL/MAKEARRAY/HSTACK/VSTACK/TOCOL/TOROW/WRAP*/EXPAND/CHOOSE*/GROUPBY/PIVOTBY/PERCENTOF/REGEX*`（`#NAME?`） | **支持** `LET/XLOOKUP/FILTER/SEQUENCE/SORT/UNIQUE/TAKE/DROP/TEXTBEFORE/TEXTAFTER/TEXTSPLIT/LAMBDA/MAP/SCAN/REDUCE/BYROW/BYCOL/MAKEARRAY/HSTACK/VSTACK/TOCOL/TOROW/WRAP*/EXPAND/CHOOSE*/GROUPBY/PIVOTBY/PERCENTOF`；**不支持** `REGEX*` 与 **53 个经典/2010-2016 函数**（`#NAME?`） |

#### COM 自动化关键避坑清单（实测确认）

1. **错误码解码必须以 `Value2` 的 `Int32` CVErr 为准，并用 `Text` 兜底本地化映射**：
   实测两大引擎标准与现代错误码在 `Range.Value2` 中均返回精确 32 位有符号整数（`0x800A0000 | code`）：
   - `-2146826288`（`2000`）→ `#NULL!`
   - `-2146826281`（`2007`）→ `#DIV/0!`
   - `-2146826273`（`2015`）→ `#VALUE!`
   - `-2146826265`（`2023`）→ `#REF!`
   - `-2146826259`（`2029`）→ `#NAME?`
   - `-2146826252`（`2036`）→ `#NUM!`
   - `-2146826246`（`2042`）→ `#N/A`
   - **`-2146826243`（`2045`）→ `#SPILL!`**（注意 Excel 中文版 `Range.Text` 为 **`#溢出!`**，不可只按英文 `Text` 判断！）
   - **`-2146826238`（`2050`）→ `#CALC!`**
   - 另留扩展：`2043` `#GETTING_DATA`、`2046` `#CONNECT!`、`2047` `#BLOCKED!`、`2048` `#UNKNOWN!`、`2049` `#FIELD!`。
   - 同时实测 `=DATE(1900,2,29)` 在 Excel 默认列宽下 `Range.Text == "#######"`，而 `Range.Value2 == 60.0`——再次证明数值/日期必须且只能读 `Value2`。
2. **PowerShell 5.1 2D `Value2` 下界为 `1`（1-based）**：`Bounds=(1..R, 1..C)`，必须用 `GetLowerBound`/`GetUpperBound` 遍历，不可假设 `0`-based。
3. **进程清理与 RCW 泄漏防护**：
   - 启动前记录 `EXCEL`/`et` PID 集合，启动后用 `GetWindowThreadProcessId($app.Hwnd)` 校验 `owned = (pid not in before) && ($app.Workbooks.Count == 0)`；绝不按进程名 `Stop-Process -Name et`（保护用户既有 `et.exe` PID `45744`）。
   - PowerShell 中在循环内访问 `$ws.Cells.Item(r, c)` 会创建未释放 RCW，实测会导致 `EXCEL.EXE` 在 `$app.Quit()` 后仍滞留直至 `[GC]::Collect()`/脚本退出。应**整块读写 2D `Range.Value2`**，避免逐格 COM 访问，并对显式创建的中间 COM 对象逐一 `FinalReleaseComObject`。
4. **WPS 53 个核心 `#NAME?` 函数清单**（用于 3-Way 区分 `VERSION_UNSUPPORTED`）：
   - 概率/统计（28）：`BETA.DIST`, `BETA.INV`, `CHISQ.DIST.RT`, `CHISQ.INV.RT`, `CHISQ.TEST`, `CONFIDENCE.NORM`, `CONFIDENCE.T`, `EXPON.DIST`, `F.DIST`, `F.DIST.RT`, `F.INV`, `F.INV.RT`, `F.TEST`, `FORECAST.LINEAR`, `GAMMA`, `GAMMA.DIST`, `GAMMA.INV`, `GAUSS`, `HYPGEOM.DIST`, `LOGNORM.DIST`, `LOGNORM.INV`, `MODE.SNGL`, `NEGBINOM.DIST`, `PHI`, `POISSON.DIST`, `QUARTILE.EXC`, `QUARTILE.INC`, `SKEW.P`, `T.DIST`, `T.DIST.2T`, `T.DIST.RT`, `T.INV`, `T.INV.2T`, `WEIBULL.DIST`, `Z.TEST`（共 35 项，另加 4 项 `FORECAST.ETS*`）。
   - 财务债券（10）：`EFFECT`, `INTRATE`, `NOMINAL`, `PRICEDISC`, `RECEIVED`, `TBILLEQ`, `TBILLPRICE`, `TBILLYIELD`, `YIELDDISC`, `YIELDMAT`。
   - 数学/工程（8）：`CEILING.PRECISE`, `COMBINA`, `ERF.PRECISE`, `ERFC.PRECISE`, `FLOOR.MATH`, `FLOOR.PRECISE`, `ISO.CEILING`, `PERMUTATIONA`。
   - 备注：上述 53 项中几乎全部在 Excel 2021 支持；而 Excel 2021 缺失的 27+ 项 365 新函数中，除 `REGEXTEST`/`REGEXEXTRACT`/`REGEXREPLACE` 外其余均受 WPS 29690 支持——**双引擎互补可覆盖约 497/500 个函数**（仅 3 个 `REGEX*` 函数双方均报 `#NAME?`）。

---

## 3. `origin/main`（`76a73beb`）函数清单、现有测试与缺口分析

### 3.1 `sheetcore` 函数实现盘点

对 `.worktrees\formula-diff-testing\crates\core\src\formula\` 静态审计结果：

- **声明已实现函数总数**：`functions.rs::IMPLEMENTED` 共 **500 个**，与 `fncat.rs::DOCS`（500 条签名与中文说明）**100% 一致**（差集为空）。
- **调度架构**：
  - `func_id.rs` 热路径枚举 `FuncId`：**210 个**（含特殊形式 `IF/LET/LAMBDA/MAP/REDUCE/SCAN/BYROW/BYCOL/MAKEARRAY/INDIRECT/OFFSET/INDEX/VLOOKUP/XLOOKUP/...` 与高频数学/聚合/文本函数）；
  - `extra.rs` 扩展名分发：**289 个**分支（含独立子模块 `extra/bessel.rs`、`extra/binomial_inverse.rs`、`extra/ets_model.rs`、`extra/ets_step.rs`、`extra/regex.rs`、`ansi/zh_sg_width.rs`）；
  - `fncat.rs` 分类表 `TABLE` 394 条 + 前缀规则 `RULES` 80 条。
- **按类别分布（500 函数）**：
  统计 148、数学与三角函数 87、财务 54、文本 51、查找与引用 47、工程 45、日期与时间 26、信息 19、数据库 12、逻辑 11。

### 3.2 现有公式测试与 `qa06_*` 盘点

- `crates/core` 全部 `#[test]`：**2,242 个**（`src/` 855 个，其中 `src/formula/` 125 个；`tests/` 集成测试 1,387 个）。
- 公式相关集成测试文件：**49 个**（348 个 `#[test]`），代表性文件：`formula_batch4.rs`(18)、`audit_extra_dist.rs`(17)、`array_shape.rs`(14)、`date_system.rs`(14)、`formula_parity.rs`(14)、`audit_arrays_grouped.rs`(13)、`formula_strings.rs`(13)、`docx_mod_arrays.rs`(12)、`formula_extra.rs`(12)、`audit_core_funcs.rs`(11)、`array_functions.rs`(10)、`xls_formula_cache.rs`(10)、`formula_state_machine.rs`(9) 等。
- **现有 Excel/WPS 对拍测试（`qa06_*`）规模极小且手工分散**：
  - `crates/core/tests/qa06_matrix.rs`（2 测试）+ `fixtures/qa06/matrix.tsv`：**仅 124 条**标量公式（`err:16`, `blank:17`, `date:17`, `fin:16`, `lookup:27`, `text:31`），由 `scripts/qa06_fixture.py` / `qa06_extend_*.py` + `qa06_excel_probe.ps1`（逐格 COM 写入，无 2D 批写、无 `#溢出!` CVErr 解码、无 PID 隔离保护）+ `qa06_merge.py` 手工拼接。
  - `crates/core/tests/qa06_array.rs`（3 测试）+ `fixtures/qa06a/blocks.tsv`：**仅 12 个**数组溢出块（含溢出冲突与清除测试，且仅对拍 Excel，未对拍 WPS）。
  - `scripts/qa06_subtotal_probe.ps1`：仅 7 条隐藏行 `SUBTOTAL`/`AGGREGATE` 探针。

### 3.3 相对 17,579 基线与工业级差分测试的 8 大缺口清单

| # | 缺口类别 | 量化现状 | 目标框架补齐方式 |
|---|---|---|---|
| 1 | **62 个已实现函数未进入 14,737 冻结核心** | 500 个函数中仅 438 个在 `core_case_ids.txt`；其余 **62 个**全落在 `version_sensitive`/`review`/`environment_sensitive`：365 数组与高阶函数（`TAKE/DROP/FILTER/SORT/SORTBY/UNIQUE/SEQUENCE/HSTACK/VSTACK/TOCOL/TOROW/WRAP*/EXPAND/CHOOSE*/TRANSPOSE/MUNIT/XLOOKUP/XMATCH/LAMBDA/ISOMITTED/MAP/REDUCE/SCAN/BYROW/BYCOL/MAKEARRAY/GROUPBY/PIVOTBY/PERCENTOF`）、现代文本与正则（`TEXTBEFORE/TEXTAFTER/TEXTSPLIT/ARRAYTOTEXT/VALUETOTEXT/REGEX*`）、ETS 预测（4）、区域/宽度/易失/图片（`ASC/DBCS/JIS/WIDECHAR/DOLLAR/FIXED/TEXT/DATEVALUE/ENCODEURL/DATESTRING/NUMBERSTRING/RMB/CELL/INFO/TODAY/NOW/RANDARRAY/IMAGE/DISPIMG`）。 | 通过 **Excel 2021 + WPS 29690 双引擎 3-Way 矩阵**，让 WPS 补齐 Excel 2021 缺失的 27+ 个 365/LAMBDA/动态数组函数真值，缩小盲区至仅 3 个 `REGEX*` 函数。 |
| 2 | **大量函数参数域与毒药值覆盖过薄** | 17,579 基线中 2 个函数 <5 例（`CHISQ.TEST` 4、`CHITEST` 4），56 个函数仅 5–9 例（如 `INFO` 6、`FORECAST.ETS.*` 6、`RANDARRAY` 7、`AREAS/HYPERLINK/SHEET/SHEETS/PERCENTOF` 8），229 个函数在 10–24 例；且多数函数未系统化注入全套毒药值（空单元格 vs `""`、`-0.0`、数字文本 `"5"`、布尔隐式强转、全套 9+ 错误码短路/传播、混合类型区域、1900-02-29 序列号 60、通配符 `~*`/`~?`、Unicode/代理对）。 | `gen_matrix.py` 自动遍历 `fncat.rs` 全部 500 函数，按类别系统构造 **10,000+** 边界与毒药值用例。 |
| 3 | **跨函数嵌套组合与 AST 交互盲区** | 17,579 基线偏重单函数手工模板，缺乏跨类型嵌套组合（如 `LET` + `LAMBDA` + `FILTER`/`SORT`/`XLOOKUP` + 算术数组广播 + 隐式交集 `@` + 错误短路 + 嵌套条件聚合）。 | `gen_fuzz.py` 提供固定 `--seed` 可复现语法树 Fuzzer，批量生成 **2,000+** 多层嵌套公式并执行 3-Way 对拍。 |
| 4 | **无自动化 3-Way 双引擎高速 Oracle** | `qa06_excel_probe.ps1` 逐格写 COM 极慢且未解 `#溢出!` / 无 WPS 私有实例保护；历史上 WPS 29690 全表重算与三方对比脚本散落在 D 盘不同子目录，无法随代码提交一键重跑。 | `oracle_com.ps1` 采用 2D `Formula2` 整块读写 + CVErr 精确解码 + 溢出隔离槽 + `Hwnd->PID` 安全清理，万级用例秒级～分钟级完成双引擎采集。 |
| 5 | **真实业务工作簿缺乏离线缓存差分与真机复核闭环** | `D:\CELLAN-acceptance` 6 个独立工作簿共 **317,849 公式格**（含 120,612 个 BIFF8 `.xls` 公式），尚未接入自动化缓存-vs-重算扫描及差异项 COM 复核。 | `formula_diff scan-corpus` 离线扫描全量缓存差异（自动标注易失与外部链接公式）+ 差异样本抽送 Excel/WPS 复核。 |
| 6 | **动态编辑与增量重算一致性未接入对拍** | `cases_manifest.json` 内置的 **33 条 `mutations`** 从未逐项自动化执行；且 `aeefad70..76a73beb` 间大量修改了稀疏重算、溢出收敛与结构编辑，亟需验证“修改/插删行列/排序/复制粘贴/隐藏行”后 **增量重算 == 冷全量重算 == Excel/WPS 实算**。 | `gen_stateful.py` + `stateful_oracle.ps1` + `formula_diff stateful-diff` 逐步快照对拍。 |
| 7 | **缺乏根因自动聚类与最小化复现（Shrinking）** | 历史上定位 463 项差异或 Fuzzer 失败需人工翻阅数万行 CSV，且无法一键沉淀为最小 Rust 回归测试。 | `diff_engine.py` 按「主函数 + 差异类别 + 签名」自动聚桶并按财务高频排序；`shrink.py` 对 `CELLAN_BUG` 自动简化 AST 并导出回归夹具供 `formula_diff_regression.rs` 固化。 |
| 8 | **`aeefad70 → 76a73beb` 17,579 基线复验断档** | 最新历史验收停留在 `aeefad70`（2026-12-02），此后合入数十个重算/IO/事务提交，需要用 `formula_diff recalc-workbook` 重新端到端过一遍 `compare_recalculated.py`。 | `run_suite.py` 流水线 (a) 一键重算 `04_CELLAN_formula_diagnostics_6c645ee.xlsx` 并调用冻结比较器对拍 `Excel_reference.xlsx` 与 `WPS_saved.xlsx`。 |
