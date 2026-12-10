# CELLAN 防返潮验收清单（脚本自动验收 + 5 分钟人工 UI 冒烟）

本清单用于大改合入 `main` 前与发版前的固定端到端验收，防止组件散装化、格式退化或保存损毁回流。

> **隐私与目录规范**：真实业务 `.xlsx` 严禁提交进 Git 仓库。本机固定放置在只读样本目录 `D:\CELLAN-acceptance\`，所有编译缓存、演练副本与报告统一输出在 `D:\CELLAN-build\`，原文件永不被修改。

---

## 一、自动化门禁（必跑）

### 1. 代码级防返潮护栏（毫秒级）
```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$env:CARGO_TARGET_DIR = "D:\CELLAN-build\target-guard"
cargo test --offline -p app --no-default-features --features glow --bin app -- arch_guard_tests:: ui_kit::state_tests::
```
核对全部通过：
- `right_side_panels_must_use_ui_kit_side_panel_card`（禁止散写 `SidePanel::right`）
- `scroll_areas_must_set_auto_shrink`（全仓 `ScrollArea` 强制 `.auto_shrink(...)`）
- `ui_modules_must_not_call_bare_value_display`（UI 展示模块禁止裸调 `Value::display()`）
- `bare_text_edit_must_use_ui_kit`（输入框统一走 `ui_kit` 封装，零新增裸 `TextEdit`）
- `legacy_scattered_focus_and_sidebar_fields_must_not_reappear`（画布焦点统一走 `CanvasFocusSlot`，非 AI 侧边栏统一走 `NonAiSidebarSlot`，禁止回流 `tb_sel`/`chart_sel`/`pic_sel`/`sidebar_open` 等分散字段）
- `legacy_pivot_v1_v2_must_not_reappear`（旧 1/2 代透视代码禁止回流）

### 2. 发版数据完整性门禁（`publish.ps1` 会自动复跑）
```powershell
$env:CARGO_TARGET_DIR = "D:\CELLAN-build\target-guard"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-data-integrity.ps1
```

### 3. 四份典型 `.xlsx` 端到端脚本验收（打开 → 重算/透视/筛选 → 保存 → Excel/WPS 重开）
```powershell
python .\scripts\acceptance_e2e.py --acceptance-dir "D:\CELLAN-acceptance" --work-dir "D:\CELLAN-build\acceptance-run" --target-dir "D:\CELLAN-build\target-guard" --host auto
```
- `--host auto`（默认）优先使用本机 Microsoft Excel COM 复核；若环境策略/受保护视图阻断无界面 Excel 打开原文件，则自动降级至本机 WPS (`ket.Application`) 并在报告中如实标注。也支持显式 `--host excel` / `--host wps` / `--host both` / `--host none`。
- 如需额外演练“原地刷新透视表并重写透视 XML → 重开”，追加 `--refresh-pivots`：
```powershell
python .\scripts\acceptance_e2e.py --acceptance-dir "D:\CELLAN-acceptance" --work-dir "D:\CELLAN-build\acceptance-run-pivot-refresh" --target-dir "D:\CELLAN-build\target-guard" --refresh-pivots
```
验收报告自动输出至 `D:\CELLAN-build\acceptance-run\report.md`。

---

## 二、四份固定样本的“打开 → 交互操作 → 保存 → Excel 重开”验收矩阵

| # | 样本文件（`D:\CELLAN-acceptance\`） | 覆盖场景 | 自动验收要点 | 人工 UI 交互冒烟要点（5 分钟） |
| --- | --- | --- | --- | --- |
| 1 | `01_formula_engine.xlsx` | 29 表、~9.2 万公式、8192 层深链、3D 引用、特殊表名、外链 | 打开无 fatal；全量重算；`检查点` 10 项核对；修改 `控制参数!B14` +1 验证 `检查点!C10` 联动 +1 并还原；保存后 Excel 重开无报错 | ① 打开到 `检查点` 表确认全绿；② 手改 `控制参数!B14` 后按回车确认公式栏与 `深度依赖链` 响应顺畅、无卡死；③ 撤销后另存副本并在 Excel 重开核对 |
| 2 | `02_rendering_layout.xlsx` | 26 表、45 张图表、267 条条件格式、120 种数字/日期格式、批注、打印多页报表 | 打开无 fatal；`检查点` 数值项核对；保存后 Excel 重开核对 45 张图表/14 张表/批注/页面设置无丢失 | ① 切换 `管理驾驶舱`/`图表_柱线面积` 观察缩放（100%/125%）清晰度；② 打开 `数字格式字典`/`日期时间格式` 核对无原始序列号泄露；③ 打开 `打印多页报表` 的**打印预览**检查分页、表头与边距；④ 打开右侧**图表/批注侧边栏**拖动变窄再松手，确认不撑宽、不回弹 |
| 3 | `03_data_pivots.xlsx` | 25 表、4 张原生透视表、6.5 万行明细、筛选排序、级联下拉、隐藏/深藏表 | 打开无 fatal；`检查点` 36 项核对；4 张透视表实时计算通过；自动筛选日期列格式化正确；保存后 Excel 重开核对透视字段方向与表结构 | ① 打开 `地区透视`/`月份透视`，呼出右侧**透视表字段侧边栏**拖动宽度变窄并松手（不回弹）；② 在 `筛选排序` 点击表头筛选下拉，测试搜索、滚轮全宽滚动与取消/确定；③ 在 `级联下拉` 切换大区验证下拉跟随；④ 另存并在 Excel 重开确认透视表可正常刷新 |
| 4 | `<real-production-workbook>.xlsx` | 真实生产大表（万行级明细）、透视页筛选（日期/分类维度）、大表自动筛选 | 打开无 fatal；透视表 `日期` 筛选标签全为格式化日期（如 `2021/8/1`，**0 条 44409 类序列号**）；明细表日期筛选列格式化通过；保存后 Excel 重开无修复弹窗 | ① 打开透视汇总页，点 `日期` 下拉确认显示真实日期而非 44409；② 鼠标停在下拉列表**右侧空白处**滚动滚轮，确认平滑滚到底部且右侧滚动条清晰；③ 点分类字段下拉测试搜索与勾选，再切到明细表测试表头自动筛选；④ 另存副本在 Excel 打开确认透视表、图表与公式完好 |

---

## 三、复合交互场景回归矩阵

大改交互层、画布对象、选区引擎或 WPS 高频入口后，须同时通过对应的自动化契约测试（`interaction_contract_` 与 `wps_regression_tests`）及下表人工抽检：

| # | 复合交互场景 | 操作路径 | 必验验收要点 |
| --- | --- | --- | --- |
| 1 | **合并标题 + 冻结 + 整列复制** | 首行跨列合并标题（如 `A1:F1`）并冻结第 1 行，分类列含纵向合并，跨合并格拖选/Shift+方向键扩展选区，随后选中整列执行复制/粘贴 | 选区边界按合并块完整闭合；滚动后冻结窗格内选区高亮不被底色遮挡；含跨列标题与列内合并的整列复制粘贴结果完整无报错 |
| 2 | **万行表定位空值 + `Ctrl+Enter` 批填** | 在 10,000+ 行交替有值/空值的明细表中按 `Ctrl+G` → 定位空值（生成约 5,000 个离散选区），滚动查看、打开右键菜单，输入内容后按 `Ctrl+Enter` 批量填充 | 多帧渲染、滚动与右键预检流畅无卡死；`Ctrl+Enter` 一次性填满全部定位空值且单步撤销可整体回退；原有非空单元格与样式不受破坏 |
| 3 | **透视表 ↔ 图表 ↔ 形状交替切换** | 依次在「普通格 → 编辑中（含 2px 手抖点透视表）→ 透视表 → 图表 → 形状 → 空白格 → 回到透视表 → 点 `×` 关闭右侧栏 → 离开重进 → 切文档」间流转 | 任意时刻画布焦点、上下文 Ribbon 页签与非 AI 右侧栏槽位唯一且零滞后生效；被其他对象顶掉不触发永久隐藏，仅手动点 `×` 单次抑制并在离开重进或切文档后恢复 |
| 4 | **窄列常规数字 + 双击自适应** | 在 100% 与 125% 缩放下向窄列写入长小数/大数（常规格式），随后在列头分隔线左侧与右侧 ±4px 处双击（含非连续多列选中） | 窄列常规数字按可用宽度精确舍入收起，不露浮点尾数噪声也不滥用 `###`；分隔线左右对称双击自适应准确贴合内容宽度，多列同步生效 |
| 5 | **状态栏单击复制与中文万/亿分隔** | 选中含大额财务数据的多选区/离散选区，查看底部状态栏求和/均值/计数汇总，左键单击状态栏统计项并粘贴到输入框或单元格 | 状态栏数字按中文习惯清晰展示万/亿分隔与精确统计值；左键单击即刻复制纯净数值到剪贴板并给出明确反馈，粘贴后可直接参与公式计算 |

---

### 第 3 项的对象切换与保存检查

| 操作 | 预期结果 |
| --- | --- |
| 在两个工作簿的首张表分别打开第一个图表，数据源选不同区域，再切回原工作簿 | 「数据」页显示各自的源范围。输入不存在的工作表名并点「应用」会提示错误，图表和撤销记录不变。仅调整图表层级时保留当前输入 |
| 相邻两张表各有一个图表，在第一张表打开设计器，取消删除后再确认删除，并撤销、重做 | 取消保留原焦点。确认后焦点回到网格，旧设计器关闭，下一张表的同序号图表不会被选中。移动同一张表时保留对象焦点 |
| 单选箭头线，随后与矩形混选，在「绘图工具」打开填充、轮廓、旋转和文字菜单 | 单选箭头线时不允许填充、文字、旋转或去除轮廓，仍可翻转和调整箭头。混选填充只改矩形，设置箭头只改线条，撤销可恢复 |
| 打开带自定义变形参数的大括号或十字箭头，只改阴影后保存副本，再复制到新工作簿保存并重开 | 两份文件均保留原预设形状及变形参数。换成其它形状后不会沿用旧参数 |

---

## 四、通用 UI 护栏人工抽检（发版前 1 分钟）

- **侧边栏一致性**：依次开关 AI 助手、透视表字段、图表属性、批注、版本历史侧边栏，拖动左边缘调窄并松手，确认无自动撑宽、无松手回弹；
- **修改记录/审计统计**：如本次涉及审计面板，确认顶部用户筛选显示人数与记录数文案无歧义；
- **单文件发版校验**：通过 `scripts/publish.ps1` 打包后，启动签名产物核对“关于”版本号与 `版本.txt` 提交号一致。
