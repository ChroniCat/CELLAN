<div align="center">
  <img src="assets/logo.svg" width="88" height="88" alt="CELLAN Logo" />
  <h1>CELLAN</h1>
  <p><strong>Concurrent Engine for Local-first, Lock-free Async Networks</strong></p>
  <p>Pure Rust native Excel-compatible spreadsheet for Windows · Zero-config real-time LAN collaboration · Built-in local AI assistant</p>
  <p>
    <strong>English</strong> &nbsp;|&nbsp; <a href="README.zh-CN.md">简体中文</a>
  </p>
  <p>
    <a href="https://github.com/ChroniCat/CELLAN/releases/latest"><img src="https://img.shields.io/badge/version-v2.19-107C41?style=flat-square" alt="Version v2.19" /></a>
    <img src="https://img.shields.io/badge/Rust-Edition%202024-DEA584?style=flat-square&logo=rust&logoColor=white" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square" alt="Windows x64" />
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-2563EB?style=flat-square" alt="MIT License" /></a>
  </p>
  <p>
    <a href="https://github.com/ChroniCat/CELLAN/releases/latest"><strong>⬇ Download Latest Windows Single-EXE (GitHub Releases)</strong></a>
  </p>
  <p>
    <sub><strong>~8.9 MiB RSS</strong> for 1M numeric cells &nbsp;·&nbsp; <strong>29 ms</strong> 100k-formula recalc &nbsp;·&nbsp; <strong>9.7 ms</strong> P95 LAN sync</sub>
  </p>
</div>

---

## Preview

<p align="center">
  <img src="assets/screenshots/lan-collab-demo.gif" alt="CELLAN Real-Time Zero-Config LAN Collaboration — Alice (Light) & Bob (Dark) editing the same shared .xlsx with no read-only lock" width="100%" />
</p>
<p align="center"><sub>Real-time lock-free LAN collaboration (10s): Alice (Light theme) and Bob (Dark theme) open the same shared-folder <code>.xlsx</code> with no central server and no read-only lock—peer cursors, <code>IF</code>/<code>SUM</code> formulas, conditional formatting, embedded charts, and <code>Ctrl+S</code> saves sync live</sub></p>

<br />

<p align="center">
  <img src="assets/screenshots/light-pivot.png" alt="CELLAN Light Theme — PivotTable, Slicer & Timeline" width="100%" />
</p>
<p align="center"><sub>Light theme: Chrome-style tabs, DirectWrite ClearType native text rendering, full PivotTable Analyze ribbon, in-cell data bars & negative highlights, interactive Slicer, and visual Timeline</sub></p>

<br />

<p align="center">
  <img src="assets/screenshots/dark-ai-charts.png" alt="CELLAN Dark Theme — Dark-Adaptive Charts & Built-in AI Assistant" width="100%" />
</p>
<p align="center"><sub>Dark theme: dark-adaptive embedded charts and built-in AI assistant with streaming reasoning, collapsible tool calls, TSV table copy, read-only sandbox mounts, 3 execution safety modes, and one-click undo</sub></p>

---

## Benchmarks

All numbers below are reproducible from this repository on the same Windows machine (Intel Core Ultra 9 285K, 24 logical cores, 128 GiB RAM, Windows 11 Pro for Workstations build 26300).

### Desktop GUI: 100,000-Row × 10-Column `.xlsx` (CELLAN vs. Microsoft Excel)

[The desktop benchmark](scripts/bench-office-compare.py) generates a 100,000-row workbook with 200,000 cached formulas. It reports warm medians separately for blank and file opens. CELLAN uses a fresh profile and waits for the first frame and, for files, the editable signal. Excel runs in a private process with the current profile. Its timer includes COM activation and opening through an active window with Ready and calculation complete. Probe preparation is reported separately. The signals differ, so these measurements cannot establish a relative speedup.

### Core Engine & Multi-Workbook LAN Sync

From the `v2.19` automated release admission scorecard ([`scripts/test-performance.ps1`](scripts/test-performance.ps1), `lto=off/codegen-32`, `glow` backend):

| Workload | Result | Suite Entry |
| --- | --- | --- |
| 1,000,000 numeric cells (`100k × 10`) in columnar sparse store | **8.3 MiB** payload / **+8.9 MiB** RSS (**32 ms** fill) | `cell_memory_1m_num` |
| 200,000 × 10 `.xlsx` (1.81M cells, 10k formulas) streaming I/O | **56 ms** load · **55 ms** fresh save | `xlsx_open_save_delta_200k_x10` |
| 100,000 mixed formulas full dependency recalc | **12 ms** dep-graph + **29 ms** recalc | `recalc_full_100k_mixed` |
| 2 peers × 3 shared 250k-row workbooks (750k rows, 60s live edit) | **1.9 ms** frame P95 · **9.7 ms** sync P95 · **103 MiB** peak RSS | `shared.*` |

<details>
<summary>Reproduce locally</summary>

```powershell
# 1. Real desktop GUI comparison (CELLAN vs. Excel / LibreOffice Calc)
python scripts/bench-office-compare.py --cellan dist/CELLAN/CELLAN.exe --runs 3

# 2. Core engine + 60s two-peer 3×250k-row shared workbook admission scorecard
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-performance.ps1
```

</details>

---

## Overview

**CELLAN** (*Concurrent Engine for Local-first, Lock-free Async Networks*) is a native Windows desktop spreadsheet written in pure Rust. It is built as a fast, offline-first Excel alternative for corporate intranets, finance teams, SMB/NAS shared folders, and air-gapped local networks: **no central server, no Docker, no cloud account, and no Microsoft Office or runtime dependencies**—just a single portable `CELLAN.exe` delivering high-compatibility spreadsheet editing, real-time peer-to-peer LAN collaboration, and a private local/intranet AI assistant.

### Why CELLAN? (Typical Use Cases)

- **Multi-user `.xlsx` editing on SMB / NAS shared drives without read-only locks**: Instead of Microsoft Excel locking a shared workbook as read-only when a second colleague opens it, CELLAN automatically discovers peer sessions on shared folders—or lets you share any local workbook over LAN with a one-click invite link.
- **Zero-infrastructure alternative to cloud sheets & self-hosted suites**: Collaborate in real time on offline or air-gapped networks without uploading sensitive spreadsheets to cloud services and without deploying Docker, Nextcloud, or ONLYOFFICE servers.
- **Single-EXE portable desktop deployment**: Statically linked CRT (`+crt-static`) with embedded SIL OFL font subsets—double-click `CELLAN.exe` with no WebView2, .NET, Office, or VC++ Redistributable required.
- **Tamper-evident auditability & private local AI**: Built-in hash-chained edit history for financial/compliance traceability, paired with an OpenAI-compatible AI assistant that talks directly to your local or intranet LLMs (vLLM, Ollama, DeepSeek, etc.).

---

## Download & Requirements

On [**GitHub Releases**](https://github.com/ChroniCat/CELLAN/releases/latest), choose **`CELLAN-windows-x86_64-v3.exe`** for supported Windows 10/11 x64 PCs when available. This signed build can relay updates to other compatible PCs on your LAN. Older releases use `CELLAN.exe`. Run the file directly.

- **System Requirements**: Windows 10 / 11 x64 (CPU with AVX2 support, ~2013 or newer). No Office, WebView2, .NET, or VC++ runtime needed.
- **Verify your download.** For the signed Windows build, run `Get-FileHash -Algorithm SHA256 .\CELLAN-windows-x86_64-v3.exe` in PowerShell. Compare the result with the matching filename in **`SHA256SUMS-windows-x86_64-v3.txt`** on the same Release. The update manifest covers the executable before the signature trailer is added. The workflow's `SHA256SUMS.txt` covers its separate `CELLAN.exe` build.
- **First launch.** Windows SmartScreen may prompt because CELLAN's update signature is separate from Windows code signing. If you trust the source and the full-file checksum matches, choose **More info → Run anyway**.

---

## Key Highlights

### 1. Local-First Zero-Config LAN Collaboration & Tamper-Evident Audit
- **One-Click LAN Share & Shared-Folder Auto-Discovery**: Share any open local workbook over LAN with a copyable invite link (teammates paste it on the Home page to join), or automatically discover collaborative sessions for workbooks opened from SMB/NAS shared directories. Real-time sync covers peer selection cursors, cell edits, cell-level edit leases, threaded comments, and structural changes.
- **Decentralized Tamper-Evident Audit Log**: Optional hash-chained edit audit logging (off by default, enabled per workbook) records who did what, when, on which range, and the before/after values inside the workbook. The unified audit panel filters by member, time, sheet, and action, and expands each step to the cells it touched.
- **Signed updates** use an internal server, independent local network relays and platform-specific GitHub releases. Peers can share a signed build without opening a workbook or joining a room. If GitHub is unavailable, background checks skip it quietly. See [packaging](packaging/README.md).
- **Crash Recovery & Local Version History**: Automatic background recovery drafts for both untitled and saved workbooks, plus local version history under **File → Info** with copy export.

### 2. High-Compatibility Native Spreadsheet Engine (`sheetcore`)
- **Two-Way Format Fidelity**: Native streaming read/write for `.xlsx`, `.xlsm`, `.xls` (BIFF8), and `.csv`, preserving unknown OOXML extension parts, VBA macro binaries, encrypted workbooks (Agile / Standard Encryption), threaded comments, images, and textboxes.
- **Calculation & Data Analysis**:
  - Multi-core dependency-graph incremental and background async formula recalculation, dynamic array spills, and compact columnar sparse storage;
  - Full **PivotTables** (multi-dimensional rows/columns/values, calculated fields & items, interactive Slicers, visual Timelines, linked PivotCharts, and OOXML round-trip);
  - **Chart Studio** (22 chart types, trendlines & reference lines, dark-theme adaptation, SVG export) and Sparklines;
  - Conditional Formatting (color scales, data bars, icon sets), Data Validation, structured Tables, Subtotals, and Goal Seek;
  - Unified vector page layout, native Windows GDI printing, and PDF export.

### 3. Native GPU Desktop Rendering & Modern UX (`app`)
- **Zero External Dependencies**: Statically linked CRT (`+crt-static`) with embedded SIL OFL font subsets in a single `CELLAN.exe`.
- **GPU Acceleration & ClearType Text Sharpness**: Adaptive `wgpu` (DX12 / Vulkan) and OpenGL 3.3 (`glow`) dual backends with hardware dual-source-blended DirectWrite ClearType subpixel rendering, crisp 150%+ high-DPI scaling, and pixel-aligned vector icons.
- **Four WCAG Themes & Global UI Scale**: Built-in Light, EyeCare, Dark, and HighContrast themes with automatic Windows system-theme following and 90%–150% global UI scaling, plus Chrome-style document tabs, million-row virtual scrolling, fuzzy Command Palette (`Ctrl+Q`), and Windows UI Automation (UIA) accessibility support.

### 4. Built-in AI Spreadsheet Assistant (OpenAI-Compatible Micro-Harness)
- **Connect Any Local or Intranet LLM**: OpenAI-compatible streaming SSE client supporting both native Tool Calling and plain-text `<tool_call>` gateways, with API keys encrypted via Windows DPAPI.
- **Long-Horizon Reasoning**: No hard turn cap, protected by a 3-tier circuit breaker (parse failures, repeated tool errors, exact & ping-pong loop recovery) plus proactive context micro-compaction and overflow self-healing.
- **Transactional Safety & Isolated Python Sandbox**: Every write routes through workbook transactions with single-step undo, three execution safety modes (**Confirm / Auto / Turbo**), bulk-overwrite confirmation, sheet-protection checks, read-only file/folder mounts, and an isolated Python sandbox—never treating cell text as control instructions.

---

## Workspace Layout

| Directory | Description |
| --- | --- |
| `crates/core` (`sheetcore`) | Core spreadsheet engine: columnar sparse storage, dependency-graph formula evaluator, streaming OOXML/BIFF8 I/O, encryption, PivotTables, charts, tamper-evident audit chain, and LAN sync protocol |
| `crates/app` (`app`) | Native Windows desktop client: GPU UI & theme system, ribbon, Chart Studio, PivotTable/Print views, LAN collaboration, signed self-updater, and built-in AI assistant |
| `vendor/` | Self-hosted `epaint` / `egui-wgpu` / `egui_glow` patches (DirectWrite ClearType 3×1 subpixel & hardware dual-source blending pipeline) |
| `assets/` | Vector brand logo (`logo.svg`), multi-size app icon (`app.ico`), live screenshots, and SIL OFL embedded font subsets |
| `scripts/` | One-click signed release packager (`publish.ps1`), Windows admission gate (`verify-main.ps1`), reproducible GUI comparison (`bench-office-compare.py`), and performance / regression scripts |
| `packaging/` | Static distribution build guide, user manual, and third-party open-source license notices |

---

## Build & Test

Requires the Rust toolchain (Edition 2024) and Windows MSVC Build Tools (including Windows SDK `rc.exe` for embedding icons and version resources). Append `--offline` if you already have a complete local dependency cache.

```powershell
# Development build (wgpu DX12/Vulkan + OpenGL dual backend)
cargo build -p app --features wgpu,glow

# Core engine unit & format round-trip tests
cargo test -p sheetcore

# Desktop unit & regression test suite (TestEnv isolates TEMP / LOCALAPPDATA)
cargo test -p app --no-default-features --features glow --bin app
```

Formal signed releases require an authorized signing machine holding the out-of-repo private key (`%USERPROFILE%\.cellan-release\signing-key.blob` matching the embedded public key). Replace `<X.YY>` with the target release version (matching `crates/app/Cargo.toml`, e.g., `2.19`):

```powershell
# 1. On a branch, sync version, embedded public key, and Cargo.lock, then review & commit
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> -PrepareOnly

# 2. Run full Windows admission on that clean commit and merge/fast-forward into main
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\verify-main.ps1 -Publish

# 3. From a clean detached release worktree at the admitted main commit, build the signed release:
#    Public single-EXE static signed package (no LAN IP embedded, no update daemon)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> "Release notes" -NoServe

#    Or intranet single-EXE static signed release (+crt-static, ECDSA signature & local update daemon)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 <X.YY> "Release notes"
```

See [packaging/README.md](packaging/README.md) for packaging details and [AGENTS.md](AGENTS.md) for development and release guidelines.

---

## License & Notices

Released under the [MIT License](LICENSE).

Embedded font subsets are licensed under the SIL Open Font License 1.1. Full third-party dependency licenses are listed in [packaging/THIRD_PARTY_NOTICES.txt](packaging/THIRD_PARTY_NOTICES.txt).
