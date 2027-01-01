# 打包与一键发版说明

## 一键签名发版（推荐）

在 Windows PowerShell 中，先用准备模式同步目标版本和签名公钥。将准备好的变更合入主干后，从该提交的干净发布目录运行打包命令。程序的“关于”窗口显示版本和 Git 提交号。

```powershell
.\scripts\publish.ps1 1.71 -PrepareOnly
```

只制作签名 EXE 时使用 `-NoServe`。此模式使用本机 Cargo 缓存，在 `dist/CELLAN/` 生成 EXE 和清单。若要在程序中预置更新地址，可同时传入 `-UpdateUrl`。地址只写入产物；打包过程不会探测网络、修改后台服务目录、注册开机项或更改防火墙。

```powershell
.\scripts\publish.ps1 1.71 "修复透视表刷新问题，优化大数据筛选" -NoServe
```

需要在局域网正式发布时运行：

```powershell
.\scripts\publish.ps1 1.71 "修复透视表刷新问题，优化大数据筛选"
```

1. **签名密钥**：仅在首次准备且仓库尚未固定公钥时创建 `%USERPROFILE%\.cellan-release\signing-key.blob`。私钥保存在仓库外，请妥善备份。发版时会校验其公钥与源码中的记录。
2. **自动读取当前内网 IP**：自动识别本机主网卡局域网 IPv4（如 `http://192.168.x.x:48768`）并编译进 `CELLAN.exe`。
3. **自包含签名包（`CLNUPD01`）**：将签名清单嵌入 `dist/CELLAN/CELLAN.exe` 尾部，同时输出 `dist/CELLAN/manifest.txt`。
4. **后台静默供种服务**：将新版同步至 `%LOCALAPPDATA%\CELLAN\publish-server`，并在后台静默拉起无窗口的内置静态发版服务（开机自启，即使关闭表格主窗口也能随时响应同事更新）。
5. **更新来源**。客户端保留公司 HTTP 发版服务、签名共享目录和同房间接力。新版增加独立局域网发现和 GitHub 公开版本检查。下载与安装都使用现有验签、摘要核对和保存后重启流程。

## 独立局域网接力

同一私有 IPv4 子网内，运行新协议签名包的同事可直接提供自己的安装包，不需要共享工作簿。程序每 20 秒向本地以太网和 Wi-Fi 网段发送一次版本通告。接收方先核对版本、目标与签名，再连回发送方复核清单和文件头。用户点击「立即更新」才开始下载完整安装包。客户端不上传工作簿、用户名或本机文件路径。通告包含已签名的版本说明，请勿在说明中写入敏感信息。

- 两端均须已安装支持该功能的版本。升级自 v2.19 及更早客户端时，先通过原有更新源或手动下载安装一次。以后独立接力无需协作协议代际兼容。
- 需要允许同网段 UDP 48769 通告和 TCP 48769 传输。程序不会自动修改接力防火墙规则。跨网段、无线终端隔离、防火墙、端口占用和不支持接收网卡名单的旧系统可能阻止接力。接力只在进程运行期间生效。公司 HTTP 发版服务仍使用单独的 48768 端口。
- 对同一签名包最多尝试四个来源。过期来源会清除，更新替换旧程序后停止提供旧包。临时来源不能抬高已确认的公司最低版本。下载失败且没有持久更新要求时才提供「稍后重试」。

## 公开版本和多平台附件

`publish.ps1` 每次都会更新发布工作树中的 `dist/CELLAN/`，同时根据程序是否内置更新地址，将发布附件分别放入以下目录。脚本只在本地准备附件，上传由发布人完成。

| 构建方式 | 附件目录 | 用途 |
| --- | --- | --- |
| `-NoServe` 且不传 `-UpdateUrl` | `dist/github/v<版本号>/` | 公开发布，程序不内置公司更新地址 |
| 自动选择内网地址，或显式传入 `-UpdateUrl`，包括与 `-NoServe` 合用 | `dist/github-intranet/v<版本号>/` | 内部分发，程序已内置更新地址 |

同一版本的两类附件可以并存。再次构建同一类会更新本平台的三个文件。目录中的历史文件和其他平台附件会保留，脚本会提示本次生成的文件名。公开上传时请从 `dist/github/v<版本号>/` 逐一选取下表所列的三个附件，避免批量上传整个目录。

| 当前 Windows 10/11 x64 版本的附件 | 内容 |
| --- | --- |
| `CELLAN-windows-x86_64-v3.exe` | 带有完整签名尾部的单文件程序 |
| `CELLAN-windows-x86_64-v3.manifest.txt` | 与程序尾部一致的签名清单 |
| `SHA256SUMS-windows-x86_64-v3.txt` | 对最终 EXE 和清单的完整文件分别计算的 SHA-256 摘要 |

发布前核对签名包来自对应 `vX.YY` 或 `vX.YY.Z` 标签的提交。向该标签的 GitHub 稳定版上传 EXE 和平台摘要文件，确认 EXE 可下载后再上传签名清单。清理发布工作树前，请将需要保留的附件另行归档。

核验下载文件时，在下载目录用 PowerShell 运行 `Get-FileHash -Algorithm SHA256 .\CELLAN-windows-x86_64-v3.exe`，与平台摘要文件中对应文件名的值比对。签名清单的 `sha256` 字段只覆盖追加签名尾部前的程序正文。GitHub 工作流单独生成的 `SHA256SUMS.txt` 对应其裸包 `CELLAN.exe`，该包无法作为接力源。

客户端按[稳定版附件地址](https://docs.github.com/en/repositories/releasing-projects-on-github/linking-to-releases)获取指定清单，再按已签名版本定位固定标签下的 EXE，只允许项目发布地址及该仓库的 HTTPS 资产跳转。公网启动检查后通常间隔 30 分钟，手动检查可以提前触发。网络不通、文件缺失、标签不一致、无签名或平台不匹配时，后台静默跳过。仅有清单时不会发起强制更新。

若多个平台共用一个稳定版，请把各自的签名清单和程序放在同一标签下。客户端只看标记为最新的稳定版。若单独发 Linux 或 Windows 7 版本，请勿把缺少当前 Windows 附件的版本设为全仓最新，否则当前 Windows 客户端会跳过此次检查。

当前构建目标是 `windows-x86_64-v3`。目标标识位于签名保护的说明开头，界面只显示说明正文。清单内的 `exe=CELLAN.exe` 保持不变。若后续增加 Windows 7、Linux 或 ARM64，请为每种可独立安装的构建定义单独的目标标识、最低系统和指令集要求、附件名及安装器。同一目标在所有来源保持相同标识。旧 Windows 客户端不懂目标标识，不要向旧 HTTP 地址、共享目录或旧协作消息发布异平台包。

---

## 手动构建单文件版（仅本地调试打包）

分发的单文件版 exe 采用静态 CRT + `wgpu/glow` 双渲染后端构建，无需安装 VC++ 运行库：

```powershell
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release --offline -p app --features wgpu,glow
```

- release 版通过 `#![cfg_attr(..., windows_subsystem = "windows")]` 使用 GUI 子系统，双击不弹控制台；若图形初始化或主线程发生异常，会弹出中文提示并记录到 `%LOCALAPPDATA%\CELLAN\crash.log`。
- `assets/app.ico` 已通过 `build.rs` 内嵌进 `CELLAN.exe` 资源表，分发包中不再附带单独的 `.ico` 文件以免非技术用户误点。
- `使用说明.txt`、`THIRD_PARTY_NOTICES.txt` 随 exe 一起分发（字体 OFL、Rust 依赖许可）。
- 目标机器要求：Windows 10/11 x64（正式发行版通过 `scripts/publish.ps1` 构建，需 CPU 支持 `x86-64-v3` / AVX2；虚拟机或云桌面需透传对应指令集）。渲染后端选择策略（当同时编译 `wgpu` 与 `glow` 时）：
  - 显式配置优先级最高：命令行 `--renderer=wgpu|glow|auto` 优先于环境变量 `SC_BACKEND` / `SC_RENDERER`（指定 `wgpu` 或 `glow` 时严格使用对应后端；指定 `WGPU_BACKEND` 时优先 `wgpu` 而不走缓存）。
  - 默认 `auto` 模式下，若 `ui.ini` 已为当前环境指纹（主机与会话类型）缓存了上次成功启动的后端，则优先尝试该缓存后端，另一个后端作为回退。
  - 无缓存偏好时：**本地 Windows 桌面**优先尝试 `wgpu`（DirectX 12 / Vulkan），启动失败后自动回退到 OpenGL 3.3（`glow`）；**远程桌面（RDP）**优先尝试 OpenGL 3.3（`glow`），启动失败后再回退到 `wgpu`。
