<div align="center">
  <img src="assets/logo.svg" width="80" height="80" alt="CELLAN" />
  <h1>CELLAN</h1>
  <p><strong>和局域网里的同事实时编辑同一份 Excel 工作簿。</strong></p>
  <p>用 Rust 编写的 Windows 原生电子表格。一个 EXE，无需安装、注册账号或部署服务器。</p>
  <p>
    <a href="README.md">English</a> &nbsp;|&nbsp; <strong>简体中文</strong>
  </p>
  <p>
    <a href="https://github.com/ChroniCat/CELLAN/releases"><img src="https://img.shields.io/badge/version-v2.19-107C41?style=flat-square" alt="Version v2.19" /></a>
    <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat-square&logo=rust&logoColor=white" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square" alt="Windows x64" />
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-2563EB?style=flat-square" alt="MIT License" /></a>
  </p>
  <p>
    <a href="https://github.com/ChroniCat/CELLAN/releases/latest"><strong>下载 Windows 单文件版</strong></a>
    &nbsp;·&nbsp; <a href="#快速上手">快速上手</a>
    &nbsp;·&nbsp; <a href="#文件兼容性">文件兼容性</a>
    &nbsp;·&nbsp; <a href="#性能实测">性能实测</a>
    &nbsp;·&nbsp; <a href="#文档与反馈">文档与反馈</a>
  </p>
</div>

![Alice 和 Bob 在两个 CELLAN 窗口中编辑共享盘上的同一份工作簿，双方都能看到对方的选区和公式结果](assets/screenshots/lan-collab-demo.gif)

## 快速上手

CELLAN 支持 **Windows 10/11 x64**，CPU 需支持 **x86-64-v3**（含 AVX2）。从 [GitHub Releases](https://github.com/ChroniCat/CELLAN/releases/latest) 下载时，优先选 `CELLAN-windows-x86_64-v3.exe`。若该版本只提供 `CELLAN.exe`，下载它即可。核对文件后双击运行。

<details>
<summary>如何校验下载文件？为什么 Windows 可能显示提示？</summary>

在下载目录打开 PowerShell，按实际文件名选择一条命令，将结果与同一 Release 中对应文件名的 SHA-256 比对。

| PowerShell 命令 | 校验文件 |
| --- | --- |
| `Get-FileHash -Algorithm SHA256 .\CELLAN-windows-x86_64-v3.exe` | `SHA256SUMS-windows-x86_64-v3.txt` |
| `Get-FileHash -Algorithm SHA256 .\CELLAN.exe` | `SHA256SUMS.txt` |

CELLAN 的更新签名与 Windows 代码签名相互独立，因此 SmartScreen 仍可能提示。更新清单中的摘要只覆盖追加签名尾部前的程序正文。请使用上表中的完整文件摘要核对下载，来源不明或摘要不匹配时请勿运行。

</details>

### 试一次双人协作

在同一局域网的两台电脑上运行同一版本的 CELLAN。先保存一份空白 `.xlsx`，按文件所在位置选择加入方式。

| 文件在哪里 | 如何一起编辑 |
| --- | --- |
| 共享盘或 NAS | 两人都用 CELLAN 打开共享目录中的同一份文件，等待自动连接。 |
| 本机文件夹 | 文件持有人点 **共享 → 共享当前文件 → 复制邀请**，将邀请发给同事。同事复制收到的邀请，在首页点 **局域网协作 → 粘贴并加入**。只共享这份工作簿。 |

1. 在第一台电脑的 `A1` 输入 `120`，按 `Enter`。在第二台电脑的 `B1` 输入 `=A1*2`，按 `Enter`。
2. 两人都应看到 `240`。试着把 `A1` 改成 `150`，观察两边的结果一起变成 `300`。同一格一次只允许一人编辑。
3. 请主持人按 `Ctrl+S` 保存共享原件。**已同步** 表示改动已传到主持人端。看到 **已保存** 和保存时间，才能确认原件已写入。

<details>
<summary>谁在写入原件？自动保存和另存为有什么区别？</summary>

```mermaid
flowchart LR
    A["请求保存"] --> H["会话主机"]
    B["自动保存合并改动"] --> H
    H -->|写入| F["共享原件"]
    H -->|写入成功后通知| C["协作者"]
```

- **v2.19** 由主持人控制 **自动保存**。通过邀请加入时，`Ctrl+S` 可能只保存本地副本。要保存原件，请点 **共享 → 请求主持人保存**，等待出现 **已同步 · 主持人已保存**。
- **当前 main 分支** 支持任一成员按 `Ctrl+S` 保存共享原件，也可以为当前工作簿的所有成员切换 **自动保存**。加入者看到 **已同步 · 共享原件待保存** 时，原件仍待写入。**已同步 · 共享原件已保存** 表示写入成功。

在当前主线版本中，**保存副本** 会保留当前协作。**另存为** 成功后，你会切换到新文件，之后按 `Ctrl+S` 只保存新文件。

</details>

## 用 CELLAN 处理日常报表

假设几位同事正在填写部门费用表。你可以用 **数据验证** 限定部门选项，用 **条件格式** 标出超预算的项目，再用 **数据透视表** 按部门汇总金额，用切片器和日程表筛选类别和月份。

![浅色主题下的数据透视表、数据条、切片器和日程表](assets/screenshots/light-pivot.png)

| 我想做什么 | 可以这样做 |
| --- | --- |
| 整理混合字段 | A 列有「张三-研发」「李四-销售」，在 B 列填一个「研发」示例，按 `Ctrl+E` 智能填充，再核对结果。 |
| 计算和试算 | 使用动态数组公式、分类汇总或单变量求解。引擎会按公式依赖增量重算。 |
| 展示趋势 | 插入图表或迷你图，添加趋势线和参考线，导出 SVG、打印报表或生成 PDF。 |
| 追溯一笔修改 | 按工作簿开启 **编辑审计**，按成员、时间或工作表查找修改前后的值。审计默认关闭，哈希链可用于检测记录变动。 |
| 快速找命令 | 按 `Ctrl+Q`，输入「透视表」等关键词查找命令。 |

### 可选的 AI 助手

按 `Ctrl+Shift+A` 打开助手，在 **设置** 中选择模型服务，填写 **模型名称 / ID** 和服务要求的地址、密钥，然后点 **保存设置**。支持兼容 OpenAI 接口的本机、内网和云端服务，例如本机运行的 Ollama 或 vLLM。

**表格数据会发到哪里？** 助手会把工具读取到的表格内容发送给所选模型服务。处理敏感数据时，请使用组织批准的服务。普通编辑和局域网协作无需配置 AI。

![深色主题下的工作表、嵌入式图表和右侧 AI 助手](assets/screenshots/dark-ai-charts.png)

假设 A 到 D 列依次为部门、数量、单价和金额，金额列暂时留空，可以试试这些指令。

- “检查 C2:C100 有多少个空白单元格，先不要修改表格。”
- “在 D2:D100 逐行填入数量乘以单价的公式。”
- “用部门和金额创建一张按部门汇总的透视表。”

默认的 **手动** 模式会在写入前显示修改预览。核对范围和新旧值后再确认。可以按轮撤销助手记录的编辑，遇到重叠修改时从最近一轮开始撤销。助手还支持为 Python 沙箱只读挂载文件和目录。API 密钥通过当前 Windows 用户的 DPAPI 加密保存。

## 文件兼容性

Windows 单文件版无需安装 WebView2、.NET 或单独的 VC++ 运行库。常规编辑和协作无需安装 Office。与 Excel 或 WPS 用户交换文件时，请根据需要保留的内容选择格式。

| 格式 | 支持范围 | 保存时要注意什么 |
| --- | --- | --- |
| `.xlsx` | 读写 | 推荐用于新工作簿。支持公式、格式、图表、透视表和批注线程等。 |
| `.xlsm` | 读写、保留 VBA 工程 | 可只读查看宏源码。运行指定宏需要本机 Microsoft Excel，在工作簿副本上执行。 |
| `.xls` | BIFF8 读写 | 部分复杂对象写回需要本机 Office 或 WPS 辅助。无法安全覆盖时会拒绝写回，详见 [XLS 兼容性矩阵](docs/biff8-xls-capability-matrix.md)。 |
| `.csv` | 读取、导出当前工作表 | 适合交换表格数据。要保留多张工作表、格式和图表，请另存为工作簿。 |
| `.pdf` | 导出 | 按页面布局输出，适合分发和打印。 |

## 性能实测

以下两组测试使用同一台电脑，配置为 Intel Core Ultra 9 285K（24 个逻辑处理器）、128 GiB 内存和 Windows 11 专业工作站版（Build 26300）。结果对应 CELLAN [v2.19](https://github.com/ChroniCat/CELLAN/tree/v2.19)（`39a04dfd`）。

### 桌面启动与打开文件

本次使用[桌面测试脚本（`16a31b78`）](https://github.com/ChroniCat/CELLAN/blob/16a31b780fa10861f5986c28dced00539d5393ee/scripts/bench-office-compare.py)生成一份 6.14 MiB 的 `.xlsx`，含 10 万行 × 10 列数据，其中 20 万条公式带缓存值。下表为预热后 3 次测量的中位数。内存在文件就绪 3 秒后采样。

| 指标 | CELLAN v2.19 | Microsoft Excel 16.0 |
| --- | ---: | ---: |
| 空白启动 | 356.8 ms | 932.1 ms |
| 启动并打开文件 | 340.7 ms | 2,512.7 ms |
| 打开文件后的专用工作集 | 117.6 MiB | 136.0 MiB |
| 打开文件后的总工作集 | 177.5 MiB | 284.6 MiB |
| 打开文件后的专用提交量 | 230.4 MiB | 225.4 MiB |

**两端的计时终点不同，不能据此推算速度倍数。** CELLAN 使用全新配置，从进程启动计到首帧，打开文件还需收到可编辑信号。Excel（`16.0.20326.20498`）使用当前用户配置和独立进程，计入 COM 激活，直到窗口处于活动状态、应用就绪且计算完成。探针准备耗时单列。空白启动和带文件启动分别测试。

### 核心引擎与双端协作

以下数据取自 v2.19 [发版性能测试](scripts/test-performance.ps1)（`glow`、`lto=off`、`codegen-units=32`）。引擎读写耗时不含桌面程序启动和渲染。

| 测试负载 | 实测结果 |
| --- | --- |
| 填充 100 万个数值格（10 万行 × 10 列） | 填充 **32 ms**，数据占 **8.3 MiB**，进程常驻内存（RSS）增加 **8.9 MiB** |
| 10 万条混合公式 | 构建依赖图 **12 ms**，全量重算 **29 ms** |
| 20 万行 × 10 列 `.xlsx`（181 万个非空单元格，含 1 万条公式） | 加载 **56 ms**，首次完整保存 **55 ms** |
| 双端连续互编 60 秒，同时打开 3 份各 25 万行的工作簿 | 帧耗时 P95 **1.9 ms**，双端同步耗时 P95 **9.7 ms**，合计峰值 RSS **103 MiB** |

[协作测试](docs/shared-performance.md) 使用同一台电脑上的两个无窗口客户端，通过 TCP 回环通信，计时到双方输入和公式结果一致。每 30 秒统计一次 P95，表中取两个区间的较大值。RSS 取双端合计采样值的最大值。实际跨设备体验还会受到网络、显示设备和共享盘的影响。

<details>
<summary>复现性能测试</summary>

在 Windows 上从仓库根目录运行。将 `--cellan` 后的路径替换为实际的程序路径。[桌面脚本](scripts/bench-office-compare.py)会测试本机已安装的 Excel 和 LibreOffice Calc。完整性能测试需要下文的 Rust 构建环境和本地依赖缓存。

```powershell
python scripts/bench-office-compare.py --cellan dist/CELLAN/CELLAN.exe --runs 3 --json-out target/desktop.json
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-performance.ps1
```

</details>

## 常见问题

<details>
<summary>可以和正在使用 Excel 或 WPS 的同事实时协作吗？</summary>

实时协作需要大家都用兼容版本的 CELLAN。使用共享盘时，若 Excel 或 WPS 已先打开原件，请先让同事关闭文件再加入。CELLAN 协作期间，Excel 或 WPS 只能只读查看该共享盘文件。同步盘的锁定行为可能不同。

</details>

<details>
<summary>断网还能用吗？工作簿会上传到云端吗？</summary>

本地编辑不需要联网。多人协作需要设备之间能互相连接，无需访问互联网或将工作簿上传到云文档服务。AI 请求会使用你选择的服务。程序还会检查更新源，包括 GitHub 稳定版，无法访问时会跳过该来源。

</details>

<details>
<summary>异常退出后去哪里找回修改？</summary>

如果开启了自动恢复，可在 **文档恢复** 中查找草稿，包括未命名的工作簿。已保存的文件还可以从 **文件 → 信息 → 本地版本历史** 查看历史版本并导出副本。自动恢复草稿和写回原件的自动保存可以分别设置。

</details>

<details>
<summary>如何确认版本和接收局域网更新？</summary>

在 **关于** 中查看已安装版本和 Git 提交号。页首徽章显示源码版本，公开下载以 [发布页](https://github.com/ChroniCat/CELLAN/releases) 为准。

独立局域网更新接力要求双方版本均支持此功能，处于同一私有子网，且提供方正在运行带更新签名的版本。v2.19 及更早客户端需先通过原更新源或手动下载升级一次。GitHub 工作流单独生成的 `CELLAN.exe` 无法提供接力。详见[更新与分发说明](packaging/README.md)。

</details>

## 构建与测试

CELLAN 是 *Concurrent Engine for Local-first, Lock-free Async Networks* 的缩写。两个 Rust crate 分别实现表格引擎和桌面客户端。

- [`sheetcore`](crates/core) 负责列式稀疏存储、公式依赖图、OOXML 与 BIFF8 读写、透视表和协作协议。
- [`app`](crates/app) 负责 Windows 界面、局域网会话、AI 助手和签名更新。渲染支持 `wgpu`（DX12/Vulkan）和 `glow`（OpenGL），使用 DirectWrite 绘制文字，提供浅色、护眼、深色和高对比主题。

准备支持 Rust 2024 Edition 的工具链（`x86_64-pc-windows-msvc`）、MSVC 构建工具和含 `rc.exe` 的 Windows SDK。在仓库根目录运行以下 PowerShell 命令。若依赖已完整缓存，可追加 `--offline`。

```powershell
cargo build -p app --features wgpu,glow
cargo test -p sheetcore
cargo test -p app --no-default-features --features glow --bin app
```

<details>
<summary>维护者专用 · 签名发版</summary>

仅在已授权的签名环境中操作。仓库外的私钥 `%USERPROFILE%\.cellan-release\signing-key.blob` 须与内嵌公钥匹配。将 `<X.YY>` 替换为目标版本号。按[开发与发版规范](AGENTS.md) 分阶段执行。

```powershell
# 在任务分支准备版本，审阅、提交并推送变更
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> -PrepareOnly

# 在干净的候选提交上完成准入，等待同一提交的 Windows Gate 通过后快进 main
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\verify-main.ps1 -Publish
```

从已通过准入的 main 提交检出独立的发布工作树（分离 HEAD）。确认工作树干净后，按用途**只选一条**命令。公开包不嵌入内网地址，不启动更新服务。内网发版会部署本机更新服务。

```powershell
# 公开发布
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> "版本更新说明" -NoServe

# 内网发版
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> "版本更新说明"
```

</details>

## 文档与反馈

| 主题 | 相关文档 |
| --- | --- |
| 使用与部署 | [使用说明](packaging/使用说明.txt) · [打包与更新](packaging/README.md) |
| 开发与贡献 | [架构路线图](docs/architecture-roadmap.md) · [功能开发指南](docs/feature-development-guide.md) · [协作规范](AGENTS.md) |
| 测试与验收 | [性能与可靠性](docs/performance-governance.md) · [协作性能](docs/shared-performance.md) · [验收清单](docs/ACCEPTANCE_CHECKLIST.md) |

欢迎在 [GitHub Issues](https://github.com/ChroniCat/CELLAN/issues) 报告问题或提出功能建议。遇到兼容性问题时，请提供 CELLAN 版本、重现步骤、预期结果和实际结果。若需要附文件，请提供脱敏后的最小示例，勿上传真实业务数据或密钥。

## 许可

CELLAN 采用 [MIT 许可证](LICENSE)。内嵌字体子集遵循 SIL Open Font License 1.1。详见[第三方许可声明](packaging/THIRD_PARTY_NOTICES.txt)。
