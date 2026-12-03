# CELLAN Benchmark v1.1

在 Windows x64 仓库根目录运行。需要 Python 3.11 或更高版本、Git、Windows MSVC Rust 工具链和已缓存的 Cargo 依赖。Python 只用标准库。脚本通过 Cargo 解析实际产物路径，支持自定义 `CARGO_TARGET_DIR`，不会改动正式客户端或运行发布脚本。

```powershell
# 日常检查，默认使用仓库基线
.\scripts\benchmark.ps1 -Mode Quick

# 独立桌面模式，会依次打开和关闭真实窗口
.\scripts\benchmark.ps1 -Mode Desktop

# 只测百万格窗口
.\scripts\benchmark.ps1 -Mode Desktop -Filter desktop_1m

# 查看场景清单，不编译
.\scripts\benchmark.ps1 -Mode Full -List

# 指定场景，按名称子串匹配
.\scripts\benchmark.ps1 -Mode Standard -Filter app_
.\scripts\benchmark.ps1 -Mode Standard -Filter finance_expenses

# 重新测量并与同一 worktree 内上一次同配置结果比较
.\scripts\benchmark.ps1 -Mode Standard -Compare Previous

# 在不同 worktree 之间比较，可直接给出先前生成的文件路径
.\scripts\benchmark.ps1 -Mode Quick -Compare 'F:\finance-native-sheets-ready\benchmark-results\上次运行目录\reference.json'

# 仅检查流程。跳过预热和比较，不用单次读数推断退化
.\scripts\benchmark.ps1 -Mode Quick -Warmups 0 -Repeats 1 -Compare None

# 验证运行器，不依赖 Cargo 或外部工作簿
python -X utf8 -m unittest discover -s benchmarks -v
```

如果本机禁止直接运行 ps1，可使用 `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\benchmark.ps1 -Mode Quick`。首次编译可能较慢，编译耗时不计入指标。

## 怎么选场景

| 模式 | 场景 | 覆盖范围 |
|---|---:|---|
| Quick | 6 | 万行财务报销、日期格式、百万格存储、十万混合公式、一万链式公式和一万独立公式 |
| Standard | 40 | 19 个核心专项、5 个应用专项、财务样本、十万行排序插行筛选、7 类样本各跑一万和十万两档 |
| Full | 47 | 在 Standard 上增加 7 类百万规模样本，内存和运行时间需求更高 |
| Desktop | 2 | 独立启动 10 万格、100 万格的真实 Windows 窗口，测量启动、文字输入、回车提交和滚动，共 30 项指标 |

标准样本包含数值格、链式公式、独立公式、远端稀疏格、跨表混合公式、动态数组和自定义行高。规模由探针定义，链式与独立样本的数字表示公式数，另有等量输入格。跨表混合样本固定 256 行源数据。每项单独启动进程，应用层 5 项共用一次 libtest 测试，匹配其中任意一项都会运行整组。无匹配项会报错。

财务场景使用确定性整数分生成 1 万条虚构明细，每五条中一条待审批。用 12 个 SUMIFS 计算部门已批准金额，修改首笔金额后合计应为 402,088,125 分。检查初次重算、改单格增量重算、XLSX 缓存、全部明细和重开后的强制重算。验证在计时段之外。其他探针各有不同断言，性能报告不能替代功能及兼容性测试。

## Desktop 桌面模式

需要可用的 Windows 交互桌面和 Glow 图形环境。Quick、Standard 和 Full 保持原有行为。只有显式选择 Desktop 才会启动真实窗口。脚本通过 `--no-default-features --features desktop-bench` 编译带测量钩子的客户端，常规构建和发布不启用这个特性。

每轮创建固定内容的 20 列数值 XLSX，分别为 5,000 行（`desktop_100k`）和 50,000 行（`desktop_1m`），每格按行递增，工作表为 Bench。样本在启动前生成，系统可能保留文件页缓存。每个场景都是新进程，未清除系统缓存。默认预热 1 轮和测量 3 轮，共依次启动 8 个窗口。运行时请保持桌面会话连接，不要最小化、移动或调整窗口。

| 指标 | 计时范围 |
|---|---|
| `first_swap_ms` | 从客户端 main 内的启动计时点到第一帧交换缓冲区后的下一次主窗口输入钩子 |
| `grid_ready_ms` | 从同一启动点到工作簿路径、表名、首尾值正确且打开任务和遮罩已解除 |
| `editable_ms` | 从同一启动点到首次文字事件被网格编辑器接受，并在后续帧入口读到预期缓冲区 |
| `text_*` | 向当前单元格投递一个文字事件，核对编辑器文字，共 24 次 |
| `commit_*` | 投递 Enter，核对编辑结束以及 A1 至 A24 各自写入正确文字，共 24 次 |
| `wheel_*` | 指针悬停网格后连续投递 120 个向下的滚轮事件，每次验证滚动目标和实际偏移都增加 |

事件在主窗口的 egui RawInput 入口注入，经过应用正常处理、绘制和 Glow 交换缓冲区，再于下一次主窗口输入钩子取终点。耗时包含下一帧调度等待，不覆盖物理键盘、Windows 消息投递、屏幕扫描或远程桌面传输。滚动前后在计时段外读取应用自身的帧缓冲区，网格中心区域至少 100 个像素改变才算成功。只记录变化数，像素不写入文件。

每种交互按最近秩法记录 P50、P95、P99 和最大值，24 次样本的 P99 与最大值相同。报告给出各轮分位数的中位数，单列各轮首次输入及所有轮次中耗时最长的输入和回车提交，另按时间顺序画出每轮滚动延迟。JSON 保留全部原始读数和超过 50、100、500 ms 的事件数。

桌面模式使用单独的 [桌面基线](baselines/desktop.json)。比较时除了常规环境信息，还核对 Windows 主显示适配器、分辨率、系统报告的刷新率与 DPI、实测窗口尺寸与缩放、系统滚轮行数及平滑滚动设置。系统报告的刷新率不能代表真实帧率。参考环境使用远程显示适配器，跨环境比较只展示数据。在其他机器建立本机基线可先执行 `-Mode Desktop -Compare None`，之后使用 `-Compare Previous` 或指定该轮 JSON 文件。

测试进程使用独立临时目录和用户配置目录，不参与单实例转发，关闭自动共享和更新检查。不会发送系统全局按键或改动真实工作簿。一次测试仅在临时工作簿中编辑，完成后不保存。窗口关闭、样本不完整、写入或画面验证失败时会报错，无法在 90 秒内退出的测试子进程由运行器终止。

## 怎样读报告

每次运行在本 worktree 的 `benchmark-results/<UTC时间>-<提交>-<模式>/` 中生成以下文件。该目录已由 Git 忽略，删除 worktree 前应另行保留有用报告。

- `report.html` 是本地可打开的中文报告，支持按评级筛选、搜索和展开逐轮读数。
- `result.json` 包含 Git 提交、工作区是否有改动、机器与工具链、阈值、各轮原始结果和中位数。此文件仅在整轮成功后生成。
- `reference.json` 是本轮精简基线，保留测量环境、来源和中位数。
- 编译、探针、结果校验或报告生成失败时写 `failure.json` 并返回非零退出码。参数与指定的基线文件在创建本轮目录前检查。Desktop 自动历史查找需要先得到真实窗口配置。无窗口探针限时 10 分钟，单次 Cargo 构建限时 30 分钟。

默认预热 1 轮、正式采样 3 轮。预热也执行校验，数据不进入中位数。每次使用独立临时目录，并清除继承的 SC_* 探针开关。应用层继续使用 TestEnv。采用仓库的 `bench` 优化配置与离线锁定依赖，应用测试只构建 Glow。与正式签名版的构建参数有差异。

- 仅对场景清单中声明的耗时和内存评分，数值越小越好。内存单位为 MiB，保存峰值按工作集采样，可能漏掉短暂尖峰。计数、体积、回执等保留在原始结果里。
- Standard 和 Full 的应用层由无窗口 egui 测试驱动。逐轮按最近秩法计算 100 帧界面构建、30 帧改单格并构建界面的 P95，报告展示各轮 P95 的中位数。初始化、CPU 帧构建和图表绘制不能代表真实启动到可编辑、输入到 GPU 呈现的延迟。协作测本地状态复制与消息封装，AI 测修改范围刷新。没有外部模型请求、实际网络往返、Excel/WPS 自动化或真实业务文件。
- 先看警告。同一指标跨机器配置、编译器、构建环境摘要或采样参数不一致时不评级。少于 3 轮仅供检查流程。环境匹配仍需人工控制电源模式、后台负载和磁盘条件。
- 中位数差异同时超过 5% 和绝对噪声下限（1 ms 或 2 MiB）才标记改善或退化。退化超过 10% 为警告，超过 20% 为严重。零基线只判断绝对噪声，超出后标为不可比。若本次或基线的最大值与最小值之差同时超过中位数的 25% 和两倍绝对噪声下限，则标为需复测，暂不评级。阈值见 [thresholds.toml](thresholds.toml)。性能退化只提示，复测确认后再决定如何处理，当前不拦截发布。

## 基线与追溯

`-Compare Reference` 按模式读取 [无窗口仓库基线](baselines/reference.json) 或 [桌面仓库基线](baselines/desktop.json)。可用 `None` 只采集，或指定既有 `result.json` / `reference.json`。有新场景时仅对已有的同名指标比较。数据或指标语义变更时，须改用新的场景 ID 或提升 schema，避免混用不同口径。

`Previous` 查找相同场景集合、环境和采样配置的最近一次成功记录。`PreviousRelease` 在匹配的干净工作区记录中选低于当前 Cargo 包版本的最高版本，同版取最新。它只根据版本号和工作区状态推断，不能证明曾正式发布。需要精确对标时请指定已核对提交的 JSON。两种自动查找仅检查当前 worktree 的本地历史，会跳过损坏记录，找不到时明确失败。

更新仓库基线时，先在固定机器和干净提交上运行 `-Mode Full -Compare None`，检查正确性和异常波动，再将该轮精简文件复制到 `benchmarks/baselines/reference.json`，单独审阅提交。桌面模式使用 `-Mode Desktop -Compare None`，对应文件为 `benchmarks/baselines/desktop.json`。日常运行不会改写这些文件。不要提交工作簿、完整运行目录或生产数据。
