<div align="center">
  <img src="assets/logo.svg" width="80" height="80" alt="CELLAN" />
  <h1>CELLAN</h1>
  <p><strong>Edit the same Excel workbook together in real time on your LAN.</strong></p>
  <p>A native Windows spreadsheet written in Rust. One EXE, no installation, no account, no server to set up.</p>
  <p>
    <strong>English</strong> &nbsp;|&nbsp; <a href="README.zh-CN.md">简体中文</a>
  </p>
  <p>
    <a href="https://github.com/ChroniCat/CELLAN/releases"><img src="https://img.shields.io/badge/version-v2.19-107C41?style=flat-square" alt="Version v2.19" /></a>
    <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat-square&logo=rust&logoColor=white" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square" alt="Windows x64" />
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-2563EB?style=flat-square" alt="MIT License" /></a>
  </p>
  <p>
    <a href="https://github.com/ChroniCat/CELLAN/releases/latest"><strong>Download for Windows</strong></a>
    &nbsp;·&nbsp; <a href="#quick-start">Quick start</a>
    &nbsp;·&nbsp; <a href="#file-compatibility">File compatibility</a>
    &nbsp;·&nbsp; <a href="#benchmarks">Benchmarks</a>
    &nbsp;·&nbsp; <a href="#documentation-and-feedback">Docs</a>
  </p>
</div>

![Alice and Bob edit one workbook from a shared folder in two CELLAN windows, with live selections and formula results](assets/screenshots/lan-collab-demo.gif)

## Quick start

CELLAN runs on **Windows 10/11 x64** with an **x86-64-v3** CPU (including AVX2). On [GitHub Releases](https://github.com/ChroniCat/CELLAN/releases/latest), choose `CELLAN-windows-x86_64-v3.exe` when available. If the release offers only `CELLAN.exe`, use that file. Verify the download, then double-click to run.

<details>
<summary>How do I verify the download, and why might Windows show a warning?</summary>

Open PowerShell in the download folder. Run the command for your file and compare the result with the entry for that filename in the matching checksum file from the same release.

| PowerShell command | Checksum file |
| --- | --- |
| `Get-FileHash -Algorithm SHA256 .\CELLAN-windows-x86_64-v3.exe` | `SHA256SUMS-windows-x86_64-v3.txt` |
| `Get-FileHash -Algorithm SHA256 .\CELLAN.exe` | `SHA256SUMS.txt` |

SmartScreen may still prompt because CELLAN signs updates separately from Windows code signing. The update manifest covers the program before the signature trailer is added. Use the full-file checksums above for downloads. If the source is unclear or the digest differs, do not run the file.

</details>

### Try a two-person edit

Use the same CELLAN version on two PCs on the same LAN. Save a blank `.xlsx` and choose how to connect.

| Where is the file? | How to join |
| --- | --- |
| Shared drive or NAS | Both people open the same file in the shared folder with CELLAN. Wait for the session to connect automatically. |
| One person's PC | The owner selects **Share → Share This Workbook → Copy Invite** and sends the invitation. The other person copies it and chooses **LAN Collab → Paste & Join** on the home page. Only that workbook is shared. |

1. On the first PC, enter `120` in `A1` and press `Enter`. On the second, enter `=A1*2` in `B1` and press `Enter`.
2. Both people should see `240`. Change `A1` to `150` and watch both results update to `300`. Only one person can edit a given cell at a time.
3. Have the session host press `Ctrl+S` to save the original. **Synced** means the edits reached the host. Look for a **saved** confirmation with a timestamp to verify the write.

<details>
<summary>Who writes the file? What do AutoSave and Save As do?</summary>

```mermaid
flowchart LR
    A["Save request"] --> H["Session host"]
    B["AutoSave groups edits"] --> H
    H -->|Writes| F["Shared original"]
    H -->|Confirms success| C["Collaborators"]
```

- **v2.19** puts the host in charge of **AutoSave**. If you joined by invitation, `Ctrl+S` can save a local copy. Use **Share → Request Host Save** for the original and watch for **Synced · Host saved**.
- **On the current main branch**, anyone in the session can press `Ctrl+S` to save the shared original or change **AutoSave** for everyone in that workbook. **Synced · Original unsaved** means the write is pending. **Synced · Original saved** confirms it.

On the current main branch, **Save a Copy** keeps you in the session. After **Save As** succeeds, your tab switches to the new file and `Ctrl+S` saves only that file.

</details>

## Working with a shared report

Suppose your team is filling in an expense report. Use **data validation** to limit department names, **conditional formatting** to flag expenses over budget, and a **PivotTable** to total spending by department. Filter the report by category and month with a slicer and timeline.

![A light-theme PivotTable with data bars, a slicer and a timeline](assets/screenshots/light-pivot.png)

| Task | Try this |
| --- | --- |
| Split text into columns | For “Alex-Engineering” and “Sam-Sales” in column A, type “Engineering” as an example in column B, press `Ctrl+E` for Flash Fill, then check the results. |
| Calculate and explore | Use dynamic array formulas, subtotals and Goal Seek. The engine tracks dependencies for incremental recalculation. |
| Show a trend | Insert charts or sparklines, add trendlines and reference lines, export SVG, print a report or create a PDF. |
| Trace a change | Enable edit auditing per workbook to look up before and after values by member, time or sheet. Auditing is off by default and uses a hash chain to help detect changes to the log. |
| Find a command | Press `Ctrl+Q` and search for a keyword such as “PivotTable”. |

### Optional AI assistant

Press `Ctrl+Shift+A`, open **Settings**, choose a provider and enter the **Model Name / ID**. Supply the endpoint and key if required, then select **Save Settings**. The assistant supports OpenAI-compatible services on your PC, intranet or in the cloud, including local Ollama and vLLM servers.

**Where does your data go?** The assistant sends the spreadsheet content its tools read to the selected model service. Use an approved service for sensitive work. You can edit and collaborate without setting up AI.

![A dark-theme workbook with embedded charts and the AI assistant on the right](assets/screenshots/dark-ai-charts.png)

Try these prompts with a sheet whose columns are Department (A), Quantity (B), Unit Price (C) and Amount (D). Leave the amounts blank to start.

- “Count the blank cells in C2:C100. Leave the sheet unchanged.”
- “Fill D2:D100 with formulas that multiply each row's quantity by its unit price.”
- “Create a PivotTable that sums Amount by Department.”

The default **Manual** mode previews edits before you approve them. Check the target range and the old and new values. You can undo recorded AI edits by turn, working backwards when changes overlap. You can also mount files and folders read-only in the Python sandbox. Windows DPAPI protects saved API keys under your Windows account.

## File compatibility

The portable Windows build runs without WebView2, .NET or a separate Visual C++ runtime. Everyday editing and collaboration work without Office. When exchanging files with Excel or WPS users, choose a format that keeps what you need.

| Format | Support | What to know before saving |
| --- | --- | --- |
| `.xlsx` | Read and write | Recommended for new workbooks. Supports formulas, formatting, charts, PivotTables and threaded comments. |
| `.xlsm` | Read, write and retain VBA projects | Inspect macro source in read-only mode. Running a selected macro requires local Microsoft Excel and uses a copy of the workbook. |
| `.xls` | BIFF8 read and write | Some complex objects require local Office or WPS to save. CELLAN blocks unsafe overwrites. See the [XLS compatibility matrix](docs/biff8-xls-capability-matrix.md). |
| `.csv` | Read and export the active sheet | Use for tabular data. Save as a workbook to keep multiple sheets, formatting and charts. |
| `.pdf` | Export | Share or print the report using its page layout. |

## Benchmarks

Both sets of measurements used CELLAN [v2.19](https://github.com/ChroniCat/CELLAN/tree/v2.19) (`39a04dfd`) on the same PC with an Intel Core Ultra 9 285K (24 logical processors), 128 GiB of RAM and Windows 11 Pro for Workstations (build 26300).

### Desktop startup and file opening

The [desktop benchmark at `16a31b78`](https://github.com/ChroniCat/CELLAN/blob/16a31b780fa10861f5986c28dced00539d5393ee/scripts/bench-office-compare.py) generated a 6.14 MiB `.xlsx` with 100,000 rows × 10 columns of data, including 200,000 formulas with cached values. These are medians from three warm runs. Memory was sampled three seconds after the file was ready.

| Metric | CELLAN v2.19 | Microsoft Excel 16.0 |
| --- | ---: | ---: |
| Blank startup | 356.8 ms | 932.1 ms |
| Launch and open file | 340.7 ms | 2,512.7 ms |
| Private working set with file open | 117.6 MiB | 136.0 MiB |
| Total working set with file open | 177.5 MiB | 284.6 MiB |
| Private commit with file open | 230.4 MiB | 225.4 MiB |

**The readiness signals differ, so these times cannot establish a speedup ratio.** CELLAN uses a fresh profile. Timing starts at process launch and ends at the first frame, with an additional editable signal required for files. Excel (`16.0.20326.20498`) uses a private process with the current profile. Timing includes COM activation and ends with an active window, the application ready and calculation complete. Probe preparation is measured separately. Blank and file launches are independent trials.

### Core engine and two-peer collaboration

The v2.19 [release benchmarks](scripts/test-performance.ps1) used `glow`, `lto=off` and `codegen-units=32`. Engine I/O timings exclude desktop startup and rendering.

| Workload | Result |
| --- | --- |
| Fill 1 million numeric cells (100,000 rows × 10 columns) | **32 ms** fill, **8.3 MiB** payload, **8.9 MiB** increase in resident memory (RSS) |
| 100,000 mixed formulas | **12 ms** to build the dependency graph, **29 ms** for full recalculation |
| 200,000 rows × 10 columns in `.xlsx` (1.81 million populated cells, including 10,000 formulas) | **56 ms** load, **55 ms** first full save |
| Two peers editing for 60 seconds with three 250,000-row workbooks open | **1.9 ms** P95 frame time, **9.7 ms** P95 time to sync, **103 MiB** combined peak RSS |

The [collaboration benchmark](docs/shared-performance.md) connects two headless clients on one PC over TCP loopback. Sync timing ends when both inputs and formula results agree. Each P95 is the higher of the two 30-second intervals' 95th percentiles. RSS is the highest combined sample. Network, display and shared-drive latency can affect the experience across PCs.

<details>
<summary>Run the benchmarks</summary>

Run from the repository root on Windows. Point `--cellan` at your executable. The [desktop script](scripts/bench-office-compare.py) tests Excel and LibreOffice Calc when installed. The full performance suite requires the Rust build environment below and cached dependencies.

```powershell
python scripts/bench-office-compare.py --cellan dist/CELLAN/CELLAN.exe --runs 3 --json-out target/desktop.json
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-performance.ps1
```

</details>

## FAQ

<details>
<summary>Can people using Excel or WPS join a live session?</summary>

Everyone editing together needs a compatible CELLAN version. If someone opened the shared-drive file in Excel or WPS first, ask them to close it before joining. During a CELLAN session, Excel and WPS can only view that shared-drive file in read-only mode. Locking can differ on synced folders.

</details>

<details>
<summary>Can I work offline? Does my workbook go to the cloud?</summary>

You can edit locally offline. Collaboration requires a connection between peers and works without internet access or uploading the workbook to a cloud document service. AI requests go to the service you select. CELLAN also checks update sources, including stable GitHub releases, and skips unreachable sources.

</details>

<details>
<summary>How can I recover changes after a crash?</summary>

If AutoRecover was enabled, check **AutoRecover** for drafts, including untitled workbooks. For saved files, open **File → Info → Version History** to review earlier versions and export a copy. You can configure recovery drafts separately from AutoSave, which writes to the original.

</details>

<details>
<summary>How do I check my version and get updates from a LAN peer?</summary>

Open **About** for the installed version and Git commit. The badge above tracks the source version. See [Releases](https://github.com/ChroniCat/CELLAN/releases) for public downloads.

Independent LAN update relays require compatible clients on the same private subnet. The sender must be running a build signed for CELLAN updates. Clients on v2.19 or earlier need one upgrade through an existing source or manual download first. The separate `CELLAN.exe` from the GitHub workflow cannot relay updates. See [packaging and updates](packaging/README.md).

</details>

## Build and test

CELLAN stands for *Concurrent Engine for Local-first, Lock-free Async Networks*. The workspace has two Rust crates.

- [`sheetcore`](crates/core) handles sparse columnar storage, formula dependencies, OOXML and BIFF8 I/O, PivotTables and the collaboration protocol.
- [`app`](crates/app) handles the Windows UI, LAN sessions, AI assistant and signed updates. It supports `wgpu` (DX12/Vulkan) and `glow` (OpenGL) with DirectWrite text rendering and light, eye care, dark and high contrast themes.

Use a Rust toolchain supporting Edition 2024 (`x86_64-pc-windows-msvc`), MSVC Build Tools and the Windows SDK with `rc.exe`. Run these PowerShell commands from the repository root. Append `--offline` if you have a complete dependency cache.

```powershell
cargo build -p app --features wgpu,glow
cargo test -p sheetcore
cargo test -p app --no-default-features --features glow --bin app
```

<details>
<summary>Maintainers only · Signed releases</summary>

Use an authorized signing machine. The private key at `%USERPROFILE%\.cellan-release\signing-key.blob` must stay outside the repository and match the embedded public key. Replace `<X.YY>` with the target version. Follow the [release procedure](AGENTS.md) in stages.

```powershell
# Prepare on a task branch, then review, commit and push the changes
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> -PrepareOnly

# Verify the clean candidate and wait for its Windows Gate before fast-forwarding main
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\verify-main.ps1 -Publish
```

Create a separate, clean, detached release worktree at that admitted main commit. Run **only one** of the commands below. The public build omits the LAN address and leaves the update service untouched. The intranet release deploys the local update service.

```powershell
# Public release
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> "Release notes" -NoServe

# Intranet release
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> "Release notes"
```

</details>

## Documentation and feedback

The following guides are in Chinese.

| Topic | Guides |
| --- | --- |
| Use and deployment | [User guide](packaging/使用说明.txt) · [Packaging and updates](packaging/README.md) |
| Development and contributions | [Architecture roadmap](docs/architecture-roadmap.md) · [Feature development](docs/feature-development-guide.md) · [Project workflow](AGENTS.md) |
| Testing | [Performance and reliability](docs/performance-governance.md) · [Collaboration benchmarks](docs/shared-performance.md) · [Acceptance checklist](docs/ACCEPTANCE_CHECKLIST.md) |

Use [GitHub Issues](https://github.com/ChroniCat/CELLAN/issues) for bugs and feature requests. For compatibility reports, include your CELLAN version, steps to reproduce, expected behavior and actual results. If a file is necessary, share a minimal anonymized example. Keep business data and keys out of reports.

## License

CELLAN is available under the [MIT License](LICENSE). Embedded font subsets use the SIL Open Font License 1.1. See [third-party notices](packaging/THIRD_PARTY_NOTICES.txt).
