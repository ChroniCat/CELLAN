<div align="center">
  <img src="assets/logo.svg" width="88" height="88" alt="CELLAN Logo" />
  <h1>CELLAN</h1>
  <p><strong>Concurrent Engine for Local-first, Lock-free Async Networks</strong></p>
  <p>纯 Rust 编写的 Windows 原生单文件电子表格 · 局域网零配置实时协同 · 内置 AI 表格助手</p>
  <p>
    <a href="README.md">English</a> &nbsp;|&nbsp; <strong>简体中文</strong>
  </p>
  <p>
    <a href="https://github.com/ChroniCat/CELLAN/releases/latest"><img src="https://img.shields.io/badge/version-v2.19-107C41?style=flat-square" alt="Version v2.19" /></a>
    <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat-square&logo=rust&logoColor=white" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square" alt="Windows x64" />
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-2563EB?style=flat-square" alt="MIT License" /></a>
  </p>
  <p>
    <a href="https://github.com/ChroniCat/CELLAN/releases/latest"><strong>⬇ 下载最新 Windows 单文件版（GitHub Releases）</strong></a>
  </p>
  <p>
    <sub>100 万数值格仅占 <strong>~8.9 MiB RSS</strong> &nbsp;·&nbsp; 10 万公式全量重算 <strong>29 ms</strong> &nbsp;·&nbsp; 局域网同步 P95 <strong>9.7 ms</strong></sub>
  </p>
</div>

---

## 界面预览 | Preview

<p align="center">
  <img src="assets/screenshots/lan-collab-demo.gif" alt="CELLAN 双窗口局域网零配置实时协同：左侧浅色主题 Alice 与右侧深色主题 Bob 同时打开同一共享目录 .xlsx，无只读锁实时同步" width="100%" />
</p>
<p align="center"><sub>10 秒实机演示 · 双窗口局域网无锁实时协同：左侧 Alice（浅色主题）与右侧 Bob（深色主题）同时打开共享目录中的同一份 <code>.xlsx</code>，无需中心服务器、无只读锁，协作者光标、<code>IF</code>/<code>SUM</code> 公式、条件格式、嵌入式图表与 <code>Ctrl+S</code> 保存实时同步</sub></p>

<br />

<p align="center">
  <img src="assets/screenshots/light-pivot.png" alt="CELLAN 浅色主题 · 数据透视表、切片器与日程表" width="100%" />
</p>
<p align="center"><sub>浅色主题：Chrome 风格标签页、DirectWrite ClearType 原生文字渲染、完整「透视表分析」功能区、数据条/负值高亮、交互式切片器与可视化日程表</sub></p>

<br />

<p align="center">
  <img src="assets/screenshots/dark-ai-charts.png" alt="CELLAN 深色主题 · 深色自适应图表与内置 AI 助手" width="100%" />
</p>
<p align="center"><sub>深色主题：深色自适应嵌入式图表与内置 AI 助手（支持流式思考链、工具调用折叠、表格 TSV 复制、沙箱附件挂载、三档执行模式与一键撤销）</sub></p>

---

## 性能实测 | Benchmarks

以下数据均在同一台 Windows 机器上通过本仓库脚本实测可复现（Intel Core Ultra 9 285K / 24 逻辑核 / 128 GiB RAM / Windows 11 专业工作站版 Build 26300）。

### 桌面端 GUI 对比：10 万行 × 10 列 `.xlsx`（CELLAN vs Microsoft Excel）

[桌面测量脚本](scripts/bench-office-compare.py) 生成 10 万行、含 20 万条带缓存公式的工作簿，分别汇总空白启动和打开文件的热缓存中位数。CELLAN 使用独立配置，以首帧为准，打开文件还需等到可编辑信号。Excel 沿用当前用户配置，在独立进程内计入 COM 激活和显示窗口、打开工作簿直至就绪且计算完成的时间，探针准备耗时单列。两端的就绪信号不同，无法由此推算相对速度倍数。

### 核心引擎与多表局域网协同基准

来自 `v2.19` 发版准入自动化成绩单（[`scripts/test-performance.ps1`](scripts/test-performance.ps1)，`lto=off/codegen-32`，`glow` 后端）：

| 负载场景 | 实测结果 | 基准项 |
| --- | --- | --- |
| 100 万数值格（`100k × 10`）列式稀疏存储 | **8.3 MiB** payload / **+8.9 MiB** RSS（填充 **32 ms**） | `cell_memory_1m_num` |
| 20 万行 × 10 列 `.xlsx`（181 万格含 1 万公式）流式读写 | 加载 **56 ms** · 全量保存 **55 ms** | `xlsx_open_save_delta_200k_x10` |
| 10 万条混合公式全量依赖重算 | 建图 **12 ms** + 重算 **29 ms** | `recalc_full_100k_mixed` |
| 双端 × 3 份 25 万行共享表（总 75 万行，60 秒连续互编） | 帧 P95 **1.9 ms** · 双向同步 P95 **9.7 ms** · 峰值 RSS **103 MiB** | `shared.*` |

<details>
<summary>本机复现命令</summary>

```powershell
# 1. 同机桌面端 GUI 对比（CELLAN vs Excel / LibreOffice Calc）
python scripts/bench-office-compare.py --cellan dist/CELLAN/CELLAN.exe --runs 3

# 2. 核心引擎 + 60 秒双端 3×25 万行共享表准入成绩单
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-performance.ps1
```

</details>

---

## 简介 | Overview

**CELLAN**（*Concurrent Engine for Local-first, Lock-free Async Networks*）是一款纯 Rust 编写的 Windows 原生单文件电子表格桌面应用。它面向企业内网、财务核算、部门共享盘（SMB/NAS）与离线局域网场景设计：**无需部署中心服务器、无需 Docker、无需云端账号、不依赖 Office 或运行库**，单个 `CELLAN.exe` 双击即可运行高性能电子表格、局域网实时协作与本地/内网 AI 表格助手。

### 为什么选择 CELLAN？（典型适用场景）

- **解决 SMB / NAS 共享盘多人打开 Excel 被锁定只读的痛点**：同一共享目录下的 `.xlsx` 工作簿可自动发现协作会话，也可一键为任意本地表格发起局域网共享并复制邀请链接，彻底告别“文件已被他人锁定，仅以只读方式打开”与手动合并版本。
- **离线 / 涉密内网的零部署协同替代方案**：无需将数据上传云端文档，也不用维护 Docker、Nextcloud 或 ONLYOFFICE 服务端，直接在局域网点对点实时同步。
- **单文件便携免安装**：静态链接 CRT（`+crt-static`）并内嵌字体子集，无需 WebView2、.NET、Office 或 VC++ 运行库，拷贝单个 `CELLAN.exe` 即可运行。
- **可审计 + 私有化 AI 分析**：内建哈希链式防篡改编辑审计记录，同时内置 OpenAI 兼容 AI 助手，直接对接本地或企业内网大模型（vLLM、Ollama、DeepSeek 等）与隔离 Python 沙箱。

---

## 下载与使用 | Download

前往 [**GitHub Releases**](https://github.com/ChroniCat/CELLAN/releases/latest)，支持 x86-64-v3 的 Windows 10/11 电脑优先下载 **`CELLAN-windows-x86_64-v3.exe`**。运行这份签名包即可向同一局域网的兼容客户端提供更新。旧版附件名为 `CELLAN.exe`。单文件免安装，双击即可运行。

- **系统要求**：Windows 10 / 11 x64（需支持 AVX2 指令集的 CPU，约 2013 年及以后主流处理器），无需安装 Office、WebView2、.NET 或 VC++ 运行库。
- **核对下载文件**。在下载目录用 PowerShell 运行 `Get-FileHash -Algorithm SHA256 .\CELLAN-windows-x86_64-v3.exe`，将结果与同一 Release 的 **`SHA256SUMS-windows-x86_64-v3.txt`** 中对应文件名的摘要比对。更新清单中的摘要只覆盖附加签名尾部前的程序正文。工作流生成的 `SHA256SUMS.txt` 对应另一个 `CELLAN.exe` 构建。
- **首次运行**。CELLAN 的更新签名与 Windows 代码签名是两套机制，首次启动时 SmartScreen 仍可能提示「Windows 已保护你的电脑」。请先确认来源可信且完整文件摘要一致，再点击「更多信息」→「仍要运行」。

---

## 核心特性 | Key Highlights

### 1. Local-First 零配置局域网协同与防篡改审计
- **单文件一键共享 & 共享盘自动发现**：本地打开的任意表格均可一键发起局域网共享并复制邀请链接，同事在首页粘贴即可加入；也支持在共享目录内自动发现同文件协作会话，实时同步选区光标、单元格编辑、编辑租约锁、批注线程与结构变更。
- **去中心化防篡改审计日志**：操作审计（默认关闭，按需开启，哈希链签名防篡改），逐步记录每次操作的人、时间、范围与前后值，支持在统一审计面板按成员、时间、工作表和操作类型筛选，并可展开查看涉及的单元格。
- **签名更新** 支持公司发版服务、同网段独立接力和 GitHub 稳定版。运行签名新版的同事能提供更新，无需共享工作簿。程序会静默跳过无法访问的 GitHub，安装前校验目标平台、签名和文件摘要。详见[更新说明](packaging/README.md)。
- **文件恢复与本地历史**：新建表和已命名文档均支持后台恢复草稿。崩溃后可从侧栏接续编辑，已保存文件可从“文件 → 信息”打开本地版本历史并导出副本。

### 2. 高兼容度原生电子表格核心（`sheetcore`）
- **双向格式保真**：原生流式读写 `.xlsx` / `.xlsm` / `.xls` / `.csv`，保留未知 OOXML 扩展部件、VBA 宏工程二进制、加密工作簿（Agile / Standard Encryption）、批注线程、图片与文本框。
- **高性能计算与数据分析**：
  - 多核依赖图驱动的增量/后台异步公式重算、动态数组溢出与列式紧凑存储；
  - 完整 **数据透视表**（多维行列值汇总、计算字段/项、切片器、可视化日程表、联动数据透视图与 OOXML 往返）；
  - **Chart Studio 图表引擎**（22 种专业图表类型、趋势线/分析辅助线、深色自适应、SVG 导出）与迷你图（Sparklines）；
  - 条件格式（色阶 / 数据条 / 图标集）、数据验证、结构化表格（Table）、分类汇总、单变量求解；
  - 统一矢量排版打印与 PDF 导出引擎（Windows GDI 原生打印通道）。

### 3. 原生桌面渲染与现代交互体验（`app`）
- **单文件免安装**：静态链接 CRT（`+crt-static`）并内嵌 SIL OFL 字体子集，不依赖 WebView2、.NET 或 VC++ 运行库。
- **GPU 硬件加速与 ClearType 文字锐度**：自适应 `wgpu`（DX12 / Vulkan）与 OpenGL 3.3（`glow`）双后端，支持硬件双源混合（Dual-Source Blending）DirectWrite ClearType 亚像素渲染、150%+ 高分屏无彩边中性灰度对齐及像素对齐矢量图标。
- **四套完整主题与全局缩放**：内置浅色（Light）、护眼（EyeCare）、深色（Dark）、高对比（HighContrast）四套符合 WCAG 对比度标准的主题，支持跟随 Windows 系统主题与 90%–150% 全局界面缩放，提供 Chrome 风格文档标签、百万行虚拟滚动、命令面板（`Ctrl+Q`）模糊检索与 Windows UI Automation（UIA）无障碍树。

### 4. 内置 AI 表格助手（OpenAI 兼容微内核 Harness）
- **对接任意内网 / 本地推理服务**：预设 OpenAI 兼容流式 SSE 协议（原生 Tool Calling 与纯文本 `<tool_call>` 网关自动兼容），API Key 经 Windows DPAPI 加密存储。
- **无固定轮数上限的长程推理**：移除固定轮数硬截断，内置三层智能熔断（连续解析失败 / 连续工具报错 / 精准与乒乓死循环两阶段纠偏）以及主动微压缩 + HTTP 超窗自动折叠自愈。
- **安全可控与沙箱扩展**：所有写操作统一接入工作簿事务与单步撤销栈，提供手动 / 自动 / 极速三档执行模式、大范围覆写确认、工作表保护校验、只读文件/目录挂载与 Python 隔离沙箱，绝不把单元格文本当作控制指令。

---

## 仓库结构 | Workspace Layout

| 目录 | 说明 |
| --- | --- |
| `crates/core` (`sheetcore`) | 表格核心引擎：列式稀疏存储、依赖图公式计算、原生流式 OOXML/BIFF8 读写、加解密、透视表、图表数据、审计链与协同协议 |
| `crates/app` (`app`) | Windows 原生桌面客户端：GPU 界面与主题系统、功能区、图表/透视表/打印视图、局域网协作、签名自更新与内置 AI 助手 |
| `vendor/` | 自托管的 `epaint` / `egui-wgpu` / `egui_glow` 补丁（DirectWrite ClearType 3×1 亚像素与硬件双源混合管线） |
| `assets/` | 矢量品牌标志（`logo.svg`）、多尺寸图标（`app.ico`）、实机截图与 SIL OFL 内嵌字体子集 |
| `scripts/` | 一键签名发版脚本（`publish.ps1`）、门禁校验脚本（`verify-main.ps1`）、同机 GUI 对比脚本（`bench-office-compare.py`）与性能/回归脚本 |
| `packaging/` | 发行版构建指南、用户使用说明与第三方开源组件许可声明 |

---

## 构建与测试 | Build & Test

需要 Rust 工具链（Edition 2024）及 Windows MSVC 构建工具（含 Windows SDK `rc.exe` 用于嵌入图标与版本资源）。已有完整本地依赖缓存时可追加 `--offline`。

```powershell
# 开发构建（wgpu DX12/Vulkan + OpenGL 双后端）
cargo build -p app --features wgpu,glow

# 核心引擎单元测试与往返集成测试
cargo test -p sheetcore

# 桌面端单元测试与回归套件（TestEnv 隔离 TEMP / LOCALAPPDATA，不污染本机配置）
cargo test -p app --no-default-features --features glow --bin app
```

正式签名发版需在已授权的签名环境执行（仓库外私钥 `%USERPROFILE%\.cellan-release\signing-key.blob` 须与源码内嵌公钥匹配）。下方 `<X.YY>` 请替换为与 `crates/app/Cargo.toml` 一致的目标版本号（例如当前版本 `2.19`）：

```powershell
# 1. 在任务或集成分支同步版本号、签名公钥与 Cargo.lock，审阅并提交
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> -PrepareOnly

# 2. 在该干净提交上运行完整 Windows 准入门禁，通过后合入/快进至 main
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\verify-main.ps1 -Publish

# 3. 从已过准入的 main 提交检出干净发布 worktree，执行正式签名打包：
#    公开发布单文件静态签名包（不嵌入本机内网 IP，不启动后台服务）
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> "版本更新说明" -NoServe

#    或正式内网单文件静态签名发版（+crt-static、ECDSA 签名与本机内网热更新服务）
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> "版本更新说明"
```

更多打包细节见 [packaging/README.md](packaging/README.md)，开发与发版协作规范见 [AGENTS.md](AGENTS.md)。

---

## 许可证与第三方声明 | License & Notices

本项目基于 [MIT License](LICENSE) 开源。

内嵌字体子集遵循 SIL Open Font License 1.1；第三方开源依赖许可全文见 [packaging/THIRD_PARTY_NOTICES.txt](packaging/THIRD_PARTY_NOTICES.txt)。
