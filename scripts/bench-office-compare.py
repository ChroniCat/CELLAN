#!/usr/bin/env python3
"""
Reproducible Windows GUI Benchmark: CELLAN vs Microsoft Excel vs LibreOffice Calc.

Generates a deterministic 100,000-row x 10-column financial ledger .xlsx
(1,000,000 data cells, including 200,000 formulas with cached values) and
measures real desktop GUI open latency and settled memory (Private Working Set
and Private Commit Bytes) on the same machine. CELLAN and Calc use fresh profiles. Excel runs in a
private process with the current Windows user's Excel configuration.

Usage:
    python scripts/bench-office-compare.py
    python scripts/bench-office-compare.py --cellan dist/CELLAN/CELLAN.exe --runs 3
    python scripts/bench-office-compare.py --rows 100000 --json-out bench_result.json
"""

from __future__ import annotations

import argparse
import ctypes
import ctypes.wintypes as wt
import json
import os
import platform
import queue
import threading
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import zipfile
from pathlib import Path


# ---------------------------------------------------------------------------
# Deterministic 100k-row x 10-col OOXML (.xlsx) generator (stdlib only)
# ---------------------------------------------------------------------------

REGIONS = [
    "North America", "Europe", "APAC", "LATAM",
    "Nordics", "DACH", "UK & Ireland", "ANZ",
]
DEPARTMENTS = [
    "Enterprise Sales", "Cloud Platform", "Financial Ops", "Supply Chain",
    "Core Engineering", "Customer Success", "Marketing", "Procurement",
    "Risk & Audit", "Data Analytics", "Logistics", "Treasury",
]
CATEGORIES = [
    "Subscription", "Support", "Consulting", "Hardware",
    "Training", "License", "Hosting", "Maintenance",
]
STATUSES = ["Posted", "Approved", "Reconciled", "Pending"]


def generate_benchmark_xlsx(out_path: Path, rows: int = 100_000) -> dict:
    """Write a standards-compliant OOXML .xlsx with `rows` x 10 data cells."""
    t0 = time.perf_counter()

    # 10 columns total:
    # A: OrderID (int), B: OrderDate (Excel serial date), C: Region (sst),
    # D: Department (sst), E: Category (sst), F: Status (sst),
    # G: Quantity (int), H: UnitPrice (float), I: GrossAmount (=G*H), J: NetAmount (=I*0.92)
    # -> 200,000 formulas (2 per row) with cached values.
    headers = [
        "OrderID", "OrderDate", "Region", "Department", "Category",
        "Status", "Quantity", "UnitPrice", "GrossAmount", "NetAmount",
    ]
    sst_list: list[str] = []
    sst_idx: dict[str, int] = {}

    def intern(s: str) -> int:
        idx = sst_idx.get(s)
        if idx is None:
            idx = len(sst_list)
            sst_list.append(s)
            sst_idx[s] = idx
        return idx

    for h in headers:
        intern(h)
    reg_idx = [intern(x) for x in REGIONS]
    dept_idx = [intern(x) for x in DEPARTMENTS]
    cat_idx = [intern(x) for x in CATEGORIES]
    stat_idx = [intern(x) for x in STATUSES]

    def xml_escape(s: str) -> str:
        return (
            s.replace("&", "&amp;")
            .replace("<", "&lt;")
            .replace(">", "&gt;")
            .replace('"', "&quot;")
        )

    content_types = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
</Types>"""

    root_rels = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"""

    wb_xml = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Ledger" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>"""

    wb_rels = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"""

    # Style indices:
    # 0 = default, 1 = bold header, 2 = yyyy-mm-dd date (numFmtId 14), 3 = #,##0.00 currency/number (numFmtId 4)
    styles_xml = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="2">
    <font><sz val="11"/><name val="Calibri"/></font>
    <font><b/><sz val="11"/><name val="Calibri"/></font>
  </fonts>
  <fills count="2">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
  </fills>
  <borders count="1">
    <border><left/><right/><top/><bottom/><diagonal/></border>
  </borders>
  <cellStyleXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
  </cellStyleXfs>
  <cellXfs count="4">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="0" fontId="1" fillId="0" borderId="0" xfId="0" applyFont="1"/>
    <xf numFmtId="14" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>
    <xf numFmtId="4" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>
  </cellXfs>
</styleSheet>"""

    sst_items = "".join(f"<si><t>{xml_escape(s)}</t></si>" for s in sst_list)
    sst_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        f'<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
        f'count="{len(headers) + rows * 4}" uniqueCount="{len(sst_list)}">'
        f"{sst_items}</sst>"
    )

    out_path.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(out_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        zf.writestr("[Content_Types].xml", content_types)
        zf.writestr("_rels/.rels", root_rels)
        zf.writestr("xl/workbook.xml", wb_xml)
        zf.writestr("xl/_rels/workbook.xml.rels", wb_rels)
        zf.writestr("xl/styles.xml", styles_xml)
        zf.writestr("xl/sharedStrings.xml", sst_xml)

        # Stream worksheet XML in chunks to stay fast and low-memory
        with zf.open("xl/worksheets/sheet1.xml", "w") as sf:
            sf.write(
                (
                    '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
                    '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
                    f'<dimension ref="A1:J{rows + 1}"/>'
                    '<sheetViews><sheetView tabSelected="1" workbookViewId="0"/></sheetViews>'
                    '<cols>'
                    '<col min="1" max="1" width="12" customWidth="1"/>'
                    '<col min="2" max="2" width="13" customWidth="1"/>'
                    '<col min="3" max="6" width="18" customWidth="1"/>'
                    '<col min="7" max="10" width="15" customWidth="1"/>'
                    '</cols>'
                    "<sheetData>"
                ).encode("utf-8")
            )
            # Header row
            cols_letters = "ABCDEFGHIJ"
            hdr_cells = "".join(
                f'<c r="{cols_letters[i]}1" s="1" t="s"><v>{i}</v></c>'
                for i in range(10)
            )
            sf.write(f'<row r="1">{hdr_cells}</row>'.encode("utf-8"))

            n_reg = len(reg_idx)
            n_dept = len(dept_idx)
            n_cat = len(cat_idx)
            n_stat = len(stat_idx)
            base_date = 45658  # 2025-01-01 in Excel serial dates

            buf: list[str] = []
            for i in range(rows):
                r = i + 2
                oid = 100001 + i
                dt = base_date + (i % 365)
                ri = reg_idx[i % n_reg]
                di = dept_idx[(i * 7 + 3) % n_dept]
                ci = cat_idx[(i * 5 + 1) % n_cat]
                si = stat_idx[(i * 3) % n_stat]
                qty = (i % 250) + 1
                price = round(12.5 + ((i * 19) % 4800) * 0.25, 2)
                gross = round(qty * price, 2)
                net = round(gross * 0.92, 2)
                buf.append(
                    f'<row r="{r}">'
                    f'<c r="A{r}"><v>{oid}</v></c>'
                    f'<c r="B{r}" s="2"><v>{dt}</v></c>'
                    f'<c r="C{r}" t="s"><v>{ri}</v></c>'
                    f'<c r="D{r}" t="s"><v>{di}</v></c>'
                    f'<c r="E{r}" t="s"><v>{ci}</v></c>'
                    f'<c r="F{r}" t="s"><v>{si}</v></c>'
                    f'<c r="G{r}"><v>{qty}</v></c>'
                    f'<c r="H{r}" s="3"><v>{price:.2f}</v></c>'
                    f'<c r="I{r}" s="3"><f>G{r}*H{r}</f><v>{gross:.2f}</v></c>'
                    f'<c r="J{r}" s="3"><f>I{r}*0.92</f><v>{net:.2f}</v></c>'
                    "</row>"
                )
                if len(buf) >= 2000:
                    sf.write("".join(buf).encode("utf-8"))
                    buf.clear()
            if buf:
                sf.write("".join(buf).encode("utf-8"))
                buf.clear()
            sf.write(b"</sheetData></worksheet>")

    gen_ms = (time.perf_counter() - t0) * 1000.0
    file_mb = out_path.stat().st_size / (1024 * 1024)
    return {
        "path": str(out_path),
        "rows": rows,
        "cols": 10,
        "data_cells": rows * 10,
        "formulas": rows * 2,
        "file_mb": round(file_mb, 2),
        "generate_ms": round(gen_ms, 1),
    }


# ---------------------------------------------------------------------------
# Windows process memory helpers (Private Working Set + Private Commit Bytes)
# ---------------------------------------------------------------------------

class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
    _fields_ = [
        ("cb", wt.DWORD),
        ("PageFaultCount", wt.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
psapi = ctypes.WinDLL("psapi", use_last_error=True)

PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_VM_READ = 0x0010


def parse_positive_bytes_mb(raw_bytes: int | float | str | None) -> float | None:
    """Convert a positive byte counter to MiB (1 decimal), or None when unavailable."""
    if raw_bytes is None or isinstance(raw_bytes, bool):
        return None
    if isinstance(raw_bytes, str):
        s = raw_bytes.strip()
        if not s.isdigit():
            return None
        val = int(s)
    elif isinstance(raw_bytes, (int, float)):
        val = raw_bytes
    else:
        return None
    if val <= 0:
        return None
    return round(val / (1024 * 1024), 1)


def build_mem_sample(
    private_ws_bytes: int | float | str | None,
    total_ws_bytes: int | float | str | None,
    private_commit_bytes: int | float | str | None,
) -> dict[str, float | None]:
    """Build a memory sample without substituting total working set or 0 for missing counters."""
    return {
        "private_working_set_mb": parse_positive_bytes_mb(private_ws_bytes),
        "total_working_set_mb": parse_positive_bytes_mb(total_ws_bytes),
        "private_commit_mb": parse_positive_bytes_mb(private_commit_bytes),
    }


def _positive_mb_or_none(val: object) -> float | None:
    if val is None or isinstance(val, bool):
        return None
    if isinstance(val, (int, float)) and val > 0:
        return round(float(val), 1)
    return None


def normalize_mem_sample(raw_mem: dict | None) -> dict[str, float | None]:
    """Normalize a trial memory dict so unavailable counters remain None (never 0 or substituted)."""
    if not isinstance(raw_mem, dict):
        return {
            "private_working_set_mb": None,
            "total_working_set_mb": None,
            "private_commit_mb": None,
        }
    total_ws = raw_mem.get("total_working_set_mb")
    if total_ws is None and "working_set_mb" in raw_mem:
        total_ws = raw_mem.get("working_set_mb")
    return {
        "private_working_set_mb": _positive_mb_or_none(raw_mem.get("private_working_set_mb")),
        "total_working_set_mb": _positive_mb_or_none(total_ws),
        "private_commit_mb": _positive_mb_or_none(raw_mem.get("private_commit_mb")),
    }


def format_mb(val: float | None) -> str:
    return f"{val} MiB" if val is not None else "N/A"


def _query_win32_process_memory(pid: int) -> tuple[int | None, int | None]:
    ws_bytes: int | None = None
    priv_commit_bytes: int | None = None
    h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid)
    if h:
        try:
            pmc = PROCESS_MEMORY_COUNTERS_EX()
            pmc.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS_EX)
            if psapi.GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb):
                ws_bytes = int(pmc.WorkingSetSize)
                priv_commit_bytes = int(pmc.PrivateUsage)
        finally:
            kernel32.CloseHandle(h)
    return ws_bytes, priv_commit_bytes


def _query_cim_private_working_set(pid: int) -> int | None:
    try:
        ps_cmd = (
            f"(Get-CimInstance Win32_PerfRawData_PerfProc_Process "
            f"-Filter \"IDProcess = {pid}\" -ErrorAction SilentlyContinue).WorkingSetPrivate"
        )
        out = subprocess.check_output(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", ps_cmd],
            text=True,
            timeout=10,
        ).strip()
        if out.isdigit():
            val = int(out)
            return val if val > 0 else None
    except Exception:
        pass
    return None


def get_win32_mem_mb(
    pid: int,
    *,
    query_process_mem=None,
    query_private_ws=None,
) -> dict[str, float | None]:
    """Return Private Working Set, Total Working Set, and Private Commit Bytes in MiB.

    When the Private Working Set counter is unavailable, `private_working_set_mb` is None
    rather than falling back to Total Working Set or 0.
    """
    mem_fn = query_process_mem or _query_win32_process_memory
    priv_fn = query_private_ws or _query_cim_private_working_set
    ws_bytes, priv_commit_bytes = mem_fn(pid)
    priv_ws_bytes = priv_fn(pid)
    return build_mem_sample(priv_ws_bytes, ws_bytes, priv_commit_bytes)


def free_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def get_machine_info() -> dict:
    cpu = ""
    ram_gib = 0.0
    os_ver = platform.platform()
    try:
        ps = (
            "$c=(Get-CimInstance Win32_Processor | Select-Object -First 1); "
            "$m=(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory; "
            "$o=(Get-CimInstance Win32_OperatingSystem); "
            "[pscustomobject]@{cpu=$c.Name.Trim();cores=$c.NumberOfLogicalProcessors;"
            "ram_gib=[math]::Round($m/1GB,1);os=\"$($o.Caption.Trim()) ($($o.Version))\"} | ConvertTo-Json -Compress"
        )
        raw = subprocess.check_output(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", ps],
            text=True,
            timeout=10,
        ).strip()
        info = json.loads(raw)
        return info
    except Exception:
        return {"cpu": cpu or platform.processor(), "cores": os.cpu_count(), "ram_gib": ram_gib, "os": os_ver}


# ---------------------------------------------------------------------------
# App Runners
# ---------------------------------------------------------------------------

def setup_cellan_profile(profile_root: Path) -> dict[str, str]:
    local_app = profile_root / "localappdata"
    temp_dir = profile_root / "temp"
    cellan_dir = local_app / "CELLAN"
    cellan_dir.mkdir(parents=True, exist_ok=True)
    temp_dir.mkdir(parents=True, exist_ok=True)
    # Pre-seed clean English UI preferences, no onboarding dialog, fixed window size
    (cellan_dir / "ui.ini").write_text(
        "lang=2\n"
        "theme=0\n"
        "name_onboarded=1\n"
        "user_name=BenchUser\n"
        "ui_scale_pct=100\n"
        "win_x=80\n"
        "win_y=60\n"
        "win_w=1280\n"
        "win_h=800\n"
        "win_maximized=0\n"
        "autorecover=0\n"
        "backup_enabled=0\n",
        encoding="utf-8",
    )
    env = os.environ.copy()
    env["LOCALAPPDATA"] = str(local_app)
    env["TEMP"] = str(temp_dir)
    env["TMP"] = str(temp_dir)
    env["SC_LOAD_PROF"] = "1"
    env["SC_INSTANCE_PORT"] = str(free_tcp_port())
    return env


READY_TIMEOUT = 60.0


def read_boot_events(stream, events):
    # Keep draining even after readiness so a full pipe cannot affect sampling.
    seen = set()
    try:
        for line in stream:
            for prefix in ("[boot] first_frame ", "[open] editable "):
                if prefix not in seen and line.startswith(prefix):
                    events.put((time.perf_counter(), line))
                    seen.add(prefix)
    finally:
        events.put((time.perf_counter(), None))


def run_cellan_trial(
    exe: Path,
    xlsx_path: Path | None,
    profile_root: Path,
    settle_secs: float = 3.0,
) -> dict:
    env = setup_cellan_profile(profile_root)
    cmd = [str(exe)]
    if xlsx_path is not None:
        cmd.append(str(xlsx_path))

    t_spawn = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )

    first_frame_ms = None
    editable_ms = None
    wall_first_frame_ms = None
    wall_editable_ms = None
    deadline = t_spawn + READY_TIMEOUT
    events = queue.Queue()
    assert proc.stderr is not None
    reader = threading.Thread(target=read_boot_events, args=(proc.stderr, events), daemon=True)
    try:
        reader.start()
        while True:
            try:
                stamp, line = events.get(timeout=max(0.0, deadline - time.perf_counter()))
            except queue.Empty:
                raise TimeoutError("CELLAN readiness deadline exceeded") from None
            if stamp > deadline:
                raise TimeoutError("CELLAN sent a late readiness signal")
            if line is None:
                raise RuntimeError("CELLAN stream closed before all readiness signals")
            now_ms = (stamp - t_spawn) * 1000.0
            s = line.strip()
            if s.startswith("[boot] first_frame "):
                try:
                    first_frame_ms = float(s.split()[2].rstrip("s")) * 1000.0
                except Exception:
                    pass
                wall_first_frame_ms = now_ms
                if xlsx_path is None or wall_editable_ms is not None:
                    break
            elif s.startswith("[open] editable "):
                try:
                    editable_ms = float(s.split()[2].rstrip("s")) * 1000.0
                except Exception:
                    pass
                wall_editable_ms = now_ms
                if wall_first_frame_ms is not None:
                    break

        time.sleep(settle_secs)
        mem = get_win32_mem_mb(proc.pid)
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        if reader.ident is not None:
            reader.join(timeout=1)
        if not reader.is_alive():
            proc.stderr.close()

    ready_wall_ms = None
    if xlsx_path is not None and wall_editable_ms is not None:
        ready_wall_ms = max(wall_editable_ms, wall_first_frame_ms or 0.0)

    return {
        "first_frame_ms": round(wall_first_frame_ms or first_frame_ms or -1.0, 1),
        "internal_first_frame_ms": round(first_frame_ms or -1.0, 1),
        "open_editable_ms": round(ready_wall_ms or editable_ms or -1.0, 1) if xlsx_path else None,
        "internal_open_editable_ms": round(editable_ms or -1.0, 1) if xlsx_path else None,
        "mem": mem,
    }


def find_excel() -> Path | None:
    candidates = [
        Path(r"C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE"),
        Path(r"C:\Program Files (x86)\Microsoft Office\root\Office16\EXCEL.EXE"),
        Path(r"C:\Program Files\Microsoft Office\Office16\EXCEL.EXE"),
    ]
    for c in candidates:
        if c.exists():
            return c
    return None


def find_libreoffice() -> Path | None:
    candidates = [
        Path(r"C:\Program Files\LibreOffice\program\soffice.exe"),
        Path(r"C:\Program Files (x86)\LibreOffice\program\soffice.exe"),
    ]
    for c in candidates:
        if c.exists():
            return c
    return None


def run_excel_trial(xlsx_path: Path | None, settle_secs: float = 3.0) -> dict:
    """Measure Microsoft Excel GUI launch+open, open-only, and settled memory via COM."""
    ps_script = r"""
param([string]$FilePath, [double]$SettleSecs, [string]$SessionScript)
$ErrorActionPreference = 'Stop'
$setup = [Diagnostics.Stopwatch]::StartNew()
. $SessionScript
$swTotal = [Diagnostics.Stopwatch]::new()
$session = New-CellanOfficeSession 'Excel.Application' -WithJob -LaunchTimer $swTotal
$setup.Stop()
$setupMs = $setup.Elapsed.TotalMilliseconds - $swTotal.Elapsed.TotalMilliseconds
$wb = $null
try {
    $excel = $session.App
    $excelPid = $session.Process.Id
    $swTotal.Start()
    $excel.Visible = $true
    $excel.DisplayAlerts = $false
    $excel.ScreenUpdating = $true
    $launchMs = $swTotal.Elapsed.TotalMilliseconds

    $swOpen = [System.Diagnostics.Stopwatch]::StartNew()
    if ([string]::IsNullOrEmpty($FilePath)) {
        $wb = $excel.Workbooks.Add()
    } else {
        $wb = $excel.Workbooks.Open($FilePath, 0, $true, [Type]::Missing, 'placeholder', 'placeholder', $true)
    }
    while (!($excel.Ready -and $excel.ActiveWindow -and $excel.CalculationState -eq 0)) {
        if ($swTotal.Elapsed.TotalSeconds -ge 60) { throw 'Excel readiness deadline exceeded.' }
        Start-Sleep -Milliseconds 15
    }
    if ($swTotal.Elapsed.TotalSeconds -ge 60) { throw 'Late Excel readiness signal.' }
    $swTotal.Stop()
    $openMs = $swOpen.Elapsed.TotalMilliseconds
    $totalMs = $swTotal.Elapsed.TotalMilliseconds

    Start-Sleep -Milliseconds ([int]($SettleSecs * 1000))

    $proc = $session.Process
    $proc.Refresh()
    if ($proc.HasExited) { throw 'Private Excel exited during sampling.' }
    $wsMb = if ($proc -and $proc.WorkingSet64 -gt 0) { [math]::Round($proc.WorkingSet64 / 1MB, 1) } else { $null }
    $privCommitMb = if ($proc -and $proc.PrivateMemorySize64 -gt 0) { [math]::Round($proc.PrivateMemorySize64 / 1MB, 1) } else { $null }
    $rawPrivWs = (Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter "IDProcess = $excelPid" -ErrorAction SilentlyContinue).WorkingSetPrivate
    $privWsMb = if ($null -ne $rawPrivWs -and [int64]$rawPrivWs -gt 0) { [math]::Round([int64]$rawPrivWs / 1MB, 1) } else { $null }

    if ($proc.HasExited) { throw 'Private Excel exited during sampling.' }
    $ver = $excel.Version
} finally {
    try {
        if ($null -ne $wb) {
            $wb.Close($false)
            [void][Runtime.InteropServices.Marshal]::ReleaseComObject($wb)
        }
    } finally {
        Close-CellanOfficeSession $session -AllowVisible
    }
}

[pscustomobject]@{
    version = $ver
    preparation_ms = [math]::Round($setupMs, 1)
    launch_ms = [math]::Round($launchMs, 1)
    open_only_ms = [math]::Round($openMs, 1)
    launch_and_open_ms = [math]::Round($totalMs, 1)
    mem = @{
        private_working_set_mb = $privWsMb
        total_working_set_mb = $wsMb
        private_commit_mb = $privCommitMb
    }
} | ConvertTo-Json -Compress
"""
    with tempfile.NamedTemporaryFile("w", suffix=".ps1", delete=False, encoding="utf-8") as tf:
        tf.write(ps_script)
        ps_file = Path(tf.name)
    try:
        raw = subprocess.check_output(
            [
                "powershell.exe",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                str(ps_file),
                "-SessionScript",
                str(Path(__file__).resolve().with_name("office-session.ps1")),
                *(["-FilePath", str(xlsx_path)] if xlsx_path is not None else []),
                "-SettleSecs",
                str(settle_secs),
            ],
            text=True,
            timeout=120,
        ).strip()
        # Take last JSON line
        for line in reversed(raw.splitlines()):
            line = line.strip()
            if line.startswith("{") and line.endswith("}"):
                parsed = json.loads(line)
                parsed["mem"] = normalize_mem_sample(parsed.get("mem"))
                return parsed
        raise RuntimeError(f"Unexpected Excel output: {raw}")
    finally:
        ps_file.unlink(missing_ok=True)


def run_libreoffice_trial(soffice: Path, xlsx_path: Path, profile_root: Path, settle_secs: float = 3.0) -> dict:
    """Measure LibreOffice Calc GUI launch+open and settled memory with isolated profile."""
    profile_root.mkdir(parents=True, exist_ok=True)
    lo_profile = Path(tempfile.mkdtemp(prefix="lo_profile_", dir=profile_root))
    uri = lo_profile.resolve().as_uri()

    # Never sample or close a process based only on a workbook title.
    ps_script = r"""
param([string]$Soffice, [string]$ProfileUri, [string]$FilePath, [double]$SettleSecs)
$ErrorActionPreference = 'Stop'
function Select-OwnedLibreOfficeWindow {
    param($Candidates, $Before, $Launcher, $ProfileUri, $FileName, $StartedAtUtc)
    if (!$ProfileUri -or !$FileName -or !$Launcher.Id -or !$Launcher.StartTime -or
        $Launcher.StartTime.ToUniversalTime() -lt $StartedAtUtc.AddSeconds(-1)) { return }
    $profile = '(?:^|\s)"?-env:UserInstallation=' + [regex]::Escape($ProfileUri) + '"?(?:\s|$)'
    $found = $null
    foreach ($row in $Candidates) {
        if ($row.Id -le 0 -or $row.Id -in $Before.Id -or $row.HasExited -or
            $row.Name -ne 'soffice.bin' -or $row.ParentProcessId -ne $Launcher.Id -or
            !$row.StartTime -or $row.StartTime -lt $Launcher.StartTime -or
            $row.CommandLine -cnotmatch $profile -or
            ([IO.Path]::GetDirectoryName($row.Path) -ne [IO.Path]::GetDirectoryName($Launcher.Path)) -or
            $row.MainWindowTitle -notmatch ('^' + [regex]::Escape($FileName) + '(?: - |$)')) { continue }
        if ($null -ne $found) { return }
        $found = $row
    }
    return $found
}

function Find-CalcWindow {
    $rows = foreach ($bin in Get-Process -Name soffice.bin -ErrorAction SilentlyContinue) {
        if (!$bin.MainWindowHandle -or $bin.Id -in $before.Id) { continue }
        try {
            # Pin the identity before looking up the parent's PID or command line.
            if ($bin.Handle -eq [IntPtr]::Zero) { continue }
            $record = Get-CimInstance Win32_Process -Filter "ProcessId = $($bin.Id)"
            if (!$record -or $bin.HasExited) { continue }
            [pscustomobject]@{
                Id=$bin.Id; Process=$bin; HasExited=$bin.HasExited; StartTime=$bin.StartTime
                Name=$record.Name; Path=$bin.Path; MainWindowTitle=$bin.MainWindowTitle
                ParentProcessId=$record.ParentProcessId; CommandLine=$record.CommandLine
            }
        } catch { continue }
    }
    Select-OwnedLibreOfficeWindow $rows $before $launcher $ProfileUri $fname $started
}

$fname = [IO.Path]::GetFileName($FilePath)
$before = @(Get-Process -ErrorAction Stop | Select-Object Id)
$started = [DateTime]::UtcNow
$sw = [System.Diagnostics.Stopwatch]::StartNew()
$p = Start-Process -FilePath $Soffice -ArgumentList @('--calc','--norestore','--nologo',
    "-env:UserInstallation=$ProfileUri",('"' + $FilePath + '"')) -WindowStyle Hidden -PassThru
$launcher = [pscustomobject]@{ Id=$p.Id; Path=$Soffice; StartTime=$p.StartTime }
$deadline = $started.AddSeconds(90)
$owned = $null
while ([DateTime]::UtcNow -lt $deadline) {
    $owned = Find-CalcWindow
    if ($owned) { break }
    Start-Sleep -Milliseconds 30
}
if (!$owned) { throw 'Cannot uniquely identify a new Calc window for this trial.' }
$openMs = $sw.Elapsed.TotalMilliseconds
$proc = $owned.Process
$targetPid = $proc.Id
try {
    Start-Sleep -Milliseconds ([int]($SettleSecs * 1000))
    $current = Find-CalcWindow
    $proc.Refresh()
    if ($proc.HasExited -or $current.Id -ne $targetPid -or $current.StartTime -ne $owned.StartTime) {
        throw 'Calc process changed during sampling.'
    }
    $wsMb = if ($proc.WorkingSet64 -gt 0) { [math]::Round($proc.WorkingSet64 / 1MB, 1) } else { $null }
    $privCommitMb = if ($proc.PrivateMemorySize64 -gt 0) { [math]::Round($proc.PrivateMemorySize64 / 1MB, 1) } else { $null }
    $rawPrivWs = (Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter "IDProcess = $targetPid" -ErrorAction SilentlyContinue).WorkingSetPrivate
    $privWsMb = if ($null -ne $rawPrivWs -and [int64]$rawPrivWs -gt 0) { [math]::Round([int64]$rawPrivWs / 1MB, 1) } else { $null }
    if ($proc.HasExited) { throw 'Calc exited during sampling.' }
} finally {
    $last = Find-CalcWindow
    if (!$proc.HasExited -and $last.Id -eq $targetPid -and $last.StartTime -eq $owned.StartTime) {
        if (!$proc.CloseMainWindow() -or !$proc.WaitForExit(5000)) { throw 'Calc did not exit cleanly.' }
    } else { throw 'Calc ownership changed before close.' }
}
[pscustomobject]@{
    launch_and_open_ms = [math]::Round($openMs, 1)
    mem = @{
        private_working_set_mb = $privWsMb
        total_working_set_mb = $wsMb
        private_commit_mb = $privCommitMb
    }
} | ConvertTo-Json -Compress
"""
    with tempfile.NamedTemporaryFile("w", suffix=".ps1", delete=False, encoding="utf-8") as tf:
        tf.write(ps_script)
        ps_file = Path(tf.name)
    try:
        raw = subprocess.check_output(
            [
                "powershell.exe",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                str(ps_file),
                "-Soffice",
                str(soffice),
                "-ProfileUri",
                uri,
                "-FilePath",
                str(xlsx_path),
                "-SettleSecs",
                str(settle_secs),
            ],
            text=True,
            timeout=120,
        ).strip()
        for line in reversed(raw.splitlines()):
            line = line.strip()
            if line.startswith("{") and line.endswith("}"):
                parsed = json.loads(line)
                parsed["mem"] = normalize_mem_sample(parsed.get("mem"))
                return parsed
        raise RuntimeError(f"Unexpected LibreOffice output: {raw}")
    finally:
        ps_file.unlink(missing_ok=True)


def median_or_none(vals: list[float | None]) -> float | None:
    clean = [v for v in vals if v is not None and v >= 0]
    return round(statistics.median(clean), 1) if clean else None


def summarize_samples(vals: list[float | None]) -> tuple[float | None, int, int]:
    """Return (median, valid_count, total_count), excluding None and negative entries."""
    clean = [v for v in vals if v is not None and v >= 0]
    med = round(statistics.median(clean), 1) if clean else None
    return med, len(clean), len(vals)


def summarize_mem_trials(trials: list[dict]) -> dict[str, object]:
    """Summarize private working set, total working set, and private commit across trials.

    Missing (`None`) counters are excluded from medians rather than replaced by fallback values,
    and valid/total sample counts are reported alongside each metric.
    """
    mems = [normalize_mem_sample(t.get("mem")) for t in trials]
    pws_med, pws_valid, pws_total = summarize_samples([m["private_working_set_mb"] for m in mems])
    tws_med, tws_valid, tws_total = summarize_samples([m["total_working_set_mb"] for m in mems])
    pc_med, pc_valid, pc_total = summarize_samples([m["private_commit_mb"] for m in mems])
    return {
        "private_working_set_mb_median": pws_med,
        "private_working_set_mb_samples": f"{pws_valid}/{pws_total}",
        "private_working_set_mb_valid_count": pws_valid,
        "private_working_set_mb_total_count": pws_total,
        "total_working_set_mb_median": tws_med,
        "total_working_set_mb_samples": f"{tws_valid}/{tws_total}",
        "private_commit_mb_median": pc_med,
        "private_commit_mb_samples": f"{pc_valid}/{pc_total}",
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="CELLAN vs Excel / LibreOffice 100k-row GUI benchmark")
    ap.add_argument("--cellan", type=Path, default=Path("dist/CELLAN/CELLAN.exe"), help="Path to CELLAN.exe")
    ap.add_argument("--rows", type=int, default=100_000, help="Data rows in generated .xlsx (default: 100000)")
    ap.add_argument("--runs", type=int, default=3, help="Measured warm trials per app (default: 3)")
    ap.add_argument("--settle", type=float, default=3.0, help="Seconds to wait before sampling memory (default: 3.0)")
    ap.add_argument("--json-out", type=Path, default=None, help="Optional JSON report path")
    args = ap.parse_args()

    cellan_exe = args.cellan.resolve()
    if not cellan_exe.exists():
        print(f"ERROR: CELLAN.exe not found at {cellan_exe}", file=sys.stderr)
        return 1

    work_dir = Path(tempfile.mkdtemp(prefix="cellan-bench-"))
    try:
        machine = get_machine_info()
        xlsx_path = work_dir / f"bench_{args.rows}x10.xlsx"
        print(f"[1/4] Generating {args.rows:,} rows x 10 cols .xlsx ({args.rows * 10:,} data cells, {args.rows * 2:,} formulas)...")
        wb_info = generate_benchmark_xlsx(xlsx_path, rows=args.rows)
        print(f"      Generated {wb_info['file_mb']} MiB in {wb_info['generate_ms']} ms -> {xlsx_path}")

        results: dict = {
            "machine": machine,
            "workbook": wb_info,
            "runs": args.runs,
            "settle_secs": args.settle,
            "cellan_blank": None,
            "cellan_100k": None,
            "excel_100k": None,
            "excel_blank": None,
            "method": {
                "cellan": "Fresh profile. Spawn to first frame and (for files) editable.",
                "excel": "Private process, current profile. COM activation plus UI to Ready, active window and calculation done. Probe setup excluded.",
                "calc": "Fresh profile. Window detected by matching title.",
                "comparison": "Different readiness signals. Do not infer an interactive speed ratio.",
            },
            "libreoffice_100k": None,
        }

        # Warmup CELLAN once to warm OS page cache & validate GPU backend
        print("[2/4] Measuring CELLAN GUI (1 warmup + measured runs)...")
        _ = run_cellan_trial(cellan_exe, xlsx_path, work_dir / "cellan_warmup", settle_secs=1.0)

        blank_runs = []
        for i in range(args.runs):
            r = run_cellan_trial(cellan_exe, None, work_dir / f"cellan_blank_{i}", settle_secs=2.0)
            blank_runs.append(r)
            print(
                f"      CELLAN blank #{i+1}: first_frame={r['first_frame_ms']} ms, "
                f"priv_ws={format_mb(r['mem']['private_working_set_mb'])}, "
                f"total_ws={format_mb(r['mem']['total_working_set_mb'])}"
            )

        results["cellan_blank"] = {
            "first_frame_ms_median": median_or_none([r["first_frame_ms"] for r in blank_runs]),
            **summarize_mem_trials(blank_runs),
            "trials": blank_runs,
        }

        open_runs = []
        for i in range(args.runs):
            r = run_cellan_trial(cellan_exe, xlsx_path, work_dir / f"cellan_open_{i}", settle_secs=args.settle)
            open_runs.append(r)
            print(
                f"      CELLAN {args.rows:,}r #{i+1}: launch+open={r['open_editable_ms']} ms "
                f"(first_frame={r['first_frame_ms']} ms), priv_ws={format_mb(r['mem']['private_working_set_mb'])}, "
                f"total_ws={format_mb(r['mem']['total_working_set_mb'])}, commit={format_mb(r['mem']['private_commit_mb'])}"
            )

        results["cellan_100k"] = {
            "launch_and_open_ms_median": median_or_none([r["open_editable_ms"] for r in open_runs]),
            "first_frame_ms_median": median_or_none([r["first_frame_ms"] for r in open_runs]),
            **summarize_mem_trials(open_runs),
            "trials": open_runs,
        }

        # Microsoft Excel
        excel_exe = find_excel()
        if excel_exe:
            print(f"[3/4] Measuring Microsoft Excel ({excel_exe})...")
            _ = run_excel_trial(xlsx_path, settle_secs=1.0)  # warmup
            blanks = [run_excel_trial(None, settle_secs=2.0) for _ in range(args.runs)]
            results["excel_blank"] = {
                "ready_ms_median": median_or_none([r["launch_and_open_ms"] for r in blanks]),
                **summarize_mem_trials(blanks),
                "runs": blanks,
            }
            excel_runs = []
            for i in range(args.runs):
                r = run_excel_trial(xlsx_path, settle_secs=args.settle)
                excel_runs.append(r)
                print(
                    f"      Excel {args.rows:,}r #{i+1}: launch+open={r['launch_and_open_ms']} ms "
                    f"(open_only={r['open_only_ms']} ms), priv_ws={format_mb(r['mem']['private_working_set_mb'])}, "
                    f"total_ws={format_mb(r['mem']['total_working_set_mb'])}, commit={format_mb(r['mem']['private_commit_mb'])}"
                )
            results["excel_100k"] = {
                "version": excel_runs[0].get("version"),
                "launch_and_open_ms_median": median_or_none([r["launch_and_open_ms"] for r in excel_runs]),
                "open_only_ms_median": median_or_none([r["open_only_ms"] for r in excel_runs]),
                **summarize_mem_trials(excel_runs),
                "trials": excel_runs,
            }
        else:
            print("[3/4] Microsoft Excel not installed; skipping.")

        # LibreOffice Calc
        lo_exe = find_libreoffice()
        if lo_exe:
            print(f"[4/4] Measuring LibreOffice Calc ({lo_exe})...")
            _ = run_libreoffice_trial(lo_exe, xlsx_path, work_dir / "lo_warmup", settle_secs=1.0)
            lo_runs = []
            for i in range(args.runs):
                r = run_libreoffice_trial(lo_exe, xlsx_path, work_dir / f"lo_{i}", settle_secs=args.settle)
                lo_runs.append(r)
                print(
                    f"      LibreOffice {args.rows:,}r #{i+1}: launch+open={r['launch_and_open_ms']} ms, "
                    f"priv_ws={format_mb(r['mem']['private_working_set_mb'])}, "
                    f"total_ws={format_mb(r['mem']['total_working_set_mb'])}"
                )
            results["libreoffice_100k"] = {
                "launch_and_open_ms_median": median_or_none([r["launch_and_open_ms"] for r in lo_runs]),
                **summarize_mem_trials(lo_runs),
                "trials": lo_runs,
            }
        else:
            print("[4/4] LibreOffice Calc not installed; skipping.")

        print("\n=== SUMMARY (Median of", args.runs, "warm runs) ===")
        print(json.dumps({
            "machine": results["machine"],
            "workbook": results["workbook"],
            "cellan_blank": {k: v for k, v in results["cellan_blank"].items() if k != "trials"},
            "cellan_100k": {k: v for k, v in results["cellan_100k"].items() if k != "trials"},
            "excel_100k": ({k: v for k, v in results["excel_100k"].items() if k != "trials"} if results["excel_100k"] else None),
            "libreoffice_100k": ({k: v for k, v in results["libreoffice_100k"].items() if k != "trials"} if results["libreoffice_100k"] else None),
        }, indent=2, ensure_ascii=False))

        if args.json_out:
            args.json_out.parent.mkdir(parents=True, exist_ok=True)
            args.json_out.write_text(json.dumps(results, indent=2, ensure_ascii=False), encoding="utf-8")
            print(f"\nWrote full JSON report to {args.json_out}")
        return 0
    finally:
        shutil.rmtree(work_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
