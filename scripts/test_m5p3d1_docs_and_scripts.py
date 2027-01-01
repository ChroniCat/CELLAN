#!/usr/bin/env python3
"""Unit tests verifying all M5 P3D-1 script, asset, notice, and documentation fixes.

Covers:
  - #1598 (R10-countercheck-env-alert-label): performance-report.ps1 & test-performance.ps1
  - #1607 (R10-countercheck-office-mem-fallback): bench-office-compare.py
  - #1610 (R10-countercheck-recheck-doc): docs/performance-governance.md
  - #7    (R01-root-publish-example): README.md & README.zh-CN.md
  - #944  (R07-root-checkpoint-guide) & #962 (R07-root-repeat-guide): docs/feature-development-guide.md
  - #1187 (R08-root-icon-tally): build_modern_icons.py & assets/icons/modern/LICENSE-LUCIDE.txt
  - #1209 (R08-root-stroke-repro): verify_stroke_order.py & assets/stroke_order.README.md
  - #1649 (R11-countercheck-cpu-manual): packaging/使用说明.txt
  - #1650 (R11-countercheck-notice-lock): verify_third_party_notices.py & packaging/THIRD_PARTY_NOTICES.txt
  - #1651 (R11-countercheck-packaging-gpu-doc): packaging/README.md
  - #1666 (R11-root-save-manual): packaging/使用说明.txt
"""

from __future__ import annotations

import importlib.util
import json
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestM5P3D1Fixes(unittest.TestCase):
    # ------------------------------------------------------------------
    # #1598: Per-reference environment alerts in performance-report.ps1
    # ------------------------------------------------------------------
    def test_1598_env_alert_per_reference_powershell(self):
        ps_code = r"""
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. "$env:CELLAN_TEST_ROOT\scripts\performance-report.ps1"

$envA = [pscustomobject]@{ id=('a' * 64); cpu='CPU-A'; processors=16; ram_gib=64; os='Win11-A'; rustc='rustc 1.88'; build='b1' }
$envB = [pscustomobject]@{ id=('b' * 64); cpu='CPU-B'; processors=8;  ram_gib=32; os='Win11-B'; rustc='rustc 1.88'; build='b1' }
$commit = 'c' * 40
$fixedMatch   = [pscustomobject]@{ commit=('1' * 40); environment=$envA; metrics=[pscustomobject]@{ 'example.ms'=100 } }
$fixedDiffer  = [pscustomobject]@{ commit=('1' * 40); environment=$envB; metrics=[pscustomobject]@{ 'example.ms'=100 } }
$stableMatch  = [pscustomobject]@{ commit=('2' * 40); environment=$envA; metrics=[pscustomobject]@{ 'example.ms'=100 } }
$stableDiffer = [pscustomobject]@{ commit=('2' * 40); environment=$envB; metrics=[pscustomobject]@{ 'example.ms'=100 } }

function New-SlowSample([double]$ms) {
    [pscustomobject]@{
        index=1
        metrics=[pscustomobject]@{ 'example.ms'=$ms }
        shared=[pscustomobject]@{ join_peak_ms=2; pairs=10; frames=20; gt50=0; frame_peak_ms=4; frame_p95_ms=2; converge_p95_ms=3; rss_peak_mb=80 }
    }
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ('cellan-1598-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($tmp)
try {
    # (a) Only stable env differs: fixed still triggers RECHECK / WARN, NO fixed re-anchor prompt, NO '全部不可比'
    $alertStableOnly = Get-CellanEnvironmentAlert $envA $fixedMatch $stableDiffer
    if ($null -eq $alertStableOnly) { throw 'Case A: expected alert when stable differs' }
    if ((@($alertStableOnly.mismatched) -join ',') -cne 'stable') { throw "Case A: wrong mismatched: $($alertStableOnly.mismatched)" }
    if ((@($alertStableOnly.comparable) -join ',') -cne 'fixed') { throw "Case A: wrong comparable: $($alertStableOnly.comparable)" }
    if ($alertStableOnly.all_incomparable) { throw 'Case A: all_incomparable must be false' }
    if ($alertStableOnly.needs_fixed_reanchor) { throw 'Case A: needs_fixed_reanchor must be false' }
    if ($alertStableOnly.action -match 'Re-anchor|performance-fixed\.json') { throw "Case A: action must not advise re-anchoring fixed baseline: $($alertStableOnly.action)" }

    $repA1 = New-CellanPerformanceReport $commit $false $envA @((New-SlowSample 125)) $fixedMatch $stableDiffer
    if (!$repA1.needs_confirmation -or $repA1.comparisons.fixed.rows[0].state -cne 'RECHECK') {
        throw 'Case A: fixed must still trigger RECHECK on single slow sample'
    }
    if ($repA1.comparisons.stable.rows[0].state -cne 'ENVIRONMENT') {
        throw 'Case A: stable row must be ENVIRONMENT'
    }
    $repA3 = New-CellanPerformanceReport $commit $false $envA @((New-SlowSample 125),(New-SlowSample 125),(New-SlowSample 125)) $fixedMatch $stableDiffer
    if ($repA3.comparisons.fixed.rows[0].state -cne 'WARN') {
        throw 'Case A: fixed must report WARN after 3 slow samples'
    }
    $repA3 | Add-Member -NotePropertyName environment_alert -NotePropertyValue $alertStableOnly
    $dirA = Join-Path $tmp 'case-a'
    [void][IO.Directory]::CreateDirectory($dirA)
    Write-CellanPerformanceReport $repA3 $dirA
    $mdA = Get-Content -LiteralPath (Join-Path $dirA 'report.md') -Raw -Encoding UTF8
    if ($mdA -match '全部为“环境不可比”|全部不可比') { throw "Case A: report.md must not say all incomparable: $mdA" }
    if ($mdA -match '重锚固定基准|performance-fixed\.json') { throw "Case A: report.md must not advise re-anchoring fixed baseline" }
    if ($mdA -notmatch '仅稳定版参考与当前环境不一致' -or $mdA -notmatch '固定基准与当前环境一致') {
        throw 'Case A: report.md must note only stable differs and fixed still compares'
    }

    # (b) Only fixed env differs: stable still compares, fixed re-anchor prompt IS shown, NO '全部不可比'
    $alertFixedOnly = Get-CellanEnvironmentAlert $envA $fixedDiffer $stableMatch
    if ($null -eq $alertFixedOnly) { throw 'Case B: expected alert when fixed differs' }
    if ((@($alertFixedOnly.mismatched) -join ',') -cne 'fixed') { throw 'Case B: wrong mismatched' }
    if ((@($alertFixedOnly.comparable) -join ',') -cne 'stable') { throw 'Case B: wrong comparable' }
    if ($alertFixedOnly.all_incomparable) { throw 'Case B: all_incomparable must be false' }
    if (!$alertFixedOnly.needs_fixed_reanchor) { throw 'Case B: needs_fixed_reanchor must be true' }
    if ($alertFixedOnly.action -notmatch 'Re-anchor docs/performance-fixed\.json') {
        throw 'Case B: action must advise re-anchoring fixed baseline'
    }
    $repB1 = New-CellanPerformanceReport $commit $false $envA @((New-SlowSample 125)) $fixedDiffer $stableMatch
    if (!$repB1.needs_confirmation -or $repB1.comparisons.stable.rows[0].state -cne 'RECHECK') {
        throw 'Case B: stable must still trigger RECHECK'
    }
    if ($repB1.comparisons.fixed.rows[0].state -cne 'ENVIRONMENT') {
        throw 'Case B: fixed row must be ENVIRONMENT'
    }
    $repB1 | Add-Member -NotePropertyName environment_alert -NotePropertyValue $alertFixedOnly
    $dirB = Join-Path $tmp 'case-b'
    [void][IO.Directory]::CreateDirectory($dirB)
    Write-CellanPerformanceReport $repB1 $dirB
    $mdB = Get-Content -LiteralPath (Join-Path $dirB 'report.md') -Raw -Encoding UTF8
    if ($mdB -match '全部为“环境不可比”|全部不可比') { throw 'Case B: report.md must not say all incomparable' }
    if ($mdB -notmatch '重锚固定基准' -or $mdB -notmatch '稳定版参考与当前环境一致') {
        throw 'Case B: report.md must advise fixed re-anchor while noting stable still matches'
    }

    # (c) Both match: no alert, no alert section in report.md
    $alertBothMatch = Get-CellanEnvironmentAlert $envA $fixedMatch $stableMatch
    if ($null -ne $alertBothMatch) { throw 'Case C: expected null alert when both match' }
    $repC = New-CellanPerformanceReport $commit $false $envA @((New-SlowSample 100)) $fixedMatch $stableMatch
    $dirC = Join-Path $tmp 'case-c'
    [void][IO.Directory]::CreateDirectory($dirC)
    Write-CellanPerformanceReport $repC $dirC
    $mdC = Get-Content -LiteralPath (Join-Path $dirC 'report.md') -Raw -Encoding UTF8
    if ($mdC -match '## 环境变更提醒') { throw 'Case C: report.md must not contain environment alert section' }

    # (d) Syntax check on test-performance.ps1 and performance-report.ps1
    foreach ($scriptName in 'performance-report.ps1','test-performance.ps1') {
        $errs = $null
        [void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path "$env:CELLAN_TEST_ROOT\scripts" $scriptName), [ref]$null, [ref]$errs)
        if ($errs.Count -ne 0) { throw "Syntax error in $scriptName" }
    }
    Write-Output 'PS_1598_OK'
} finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
"""
        env = dict(**{"CELLAN_TEST_ROOT": str(ROOT)}, **__import__("os").environ)
        res = subprocess.run(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", ps_code],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(res.returncode, 0, f"PowerShell failed:\nSTDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}")
        self.assertIn("PS_1598_OK", res.stdout)

        tp = (SCRIPTS / "test-performance.ps1").read_text(encoding="utf-8")
        self.assertNotIn("Performance environment differs from the references; relative comparisons are informational only.", tp)

    # ------------------------------------------------------------------
    # #1607: bench-office-compare.py private working set fallback removal
    # ------------------------------------------------------------------
    def test_1607_office_mem_no_fallback_and_median(self):
        mod = load_module("bench_office_compare", SCRIPTS / "bench-office-compare.py")
        mib = 1024 * 1024

        # Synthetic CELLAN counter test: private WS unavailable -> None, NOT 200 MiB or 0
        mem_missing = mod.get_win32_mem_mb(
            1234,
            query_process_mem=lambda _pid: (200 * mib, 180 * mib),
            query_private_ws=lambda _pid: None,
        )
        self.assertIsNone(mem_missing["private_working_set_mb"])
        self.assertEqual(mem_missing["total_working_set_mb"], 200.0)
        self.assertEqual(mem_missing["private_commit_mb"], 180.0)

        # Synthetic counter returning 0 bytes -> None (never 0.0)
        mem_zero = mod.get_win32_mem_mb(
            1234,
            query_process_mem=lambda _pid: (200 * mib, 0),
            query_private_ws=lambda _pid: 0,
        )
        self.assertIsNone(mem_zero["private_working_set_mb"])
        self.assertEqual(mem_zero["total_working_set_mb"], 200.0)
        self.assertIsNone(mem_zero["private_commit_mb"])

        # Synthetic 1 valid (100 MiB) + 2 unavailable private WS (total WS 200 MiB):
        # median MUST stay 100.0 (not polluted to 200.0!), valid sample count MUST be 1/3
        mem_valid = mod.get_win32_mem_mb(
            1234,
            query_process_mem=lambda _pid: (200 * mib, 150 * mib),
            query_private_ws=lambda _pid: 100 * mib,
        )
        summary = mod.summarize_mem_trials([
            {"mem": mem_valid},
            {"mem": mem_missing},
            {"mem": mem_zero},
        ])
        self.assertEqual(summary["private_working_set_mb_median"], 100.0)
        self.assertEqual(summary["private_working_set_mb_samples"], "1/3")
        self.assertEqual(summary["private_working_set_mb_valid_count"], 1)
        self.assertEqual(summary["private_working_set_mb_total_count"], 3)
        self.assertEqual(summary["total_working_set_mb_median"], 200.0)
        self.assertEqual(summary["total_working_set_mb_samples"], "3/3")

        # All 3 unavailable -> median is None and samples is 0/3
        summary_none = mod.summarize_mem_trials([
            {"mem": mem_missing},
            {"mem": mem_missing},
            {"mem": mem_zero},
        ])
        self.assertIsNone(summary_none["private_working_set_mb_median"])
        self.assertEqual(summary_none["private_working_set_mb_samples"], "0/3")
        self.assertEqual(summary_none["total_working_set_mb_median"], 200.0)

        # Verify all 3 app branches (CELLAN, Excel, LibreOffice) removed fallback to $wsMb / 0
        src = (SCRIPTS / "bench-office-compare.py").read_text(encoding="utf-8")
        self.assertNotIn("else { $wsMb }", src)
        self.assertNotIn("else { 0 }", src)
        self.assertNotIn("else round(ws_mb, 1)", src)
        self.assertGreaterEqual(src.count("total_working_set_mb"), 5)

    # ------------------------------------------------------------------
    # #1610: docs/performance-governance.md recheck vs NO-GO distinction
    # ------------------------------------------------------------------
    def test_1610_performance_governance_recheck_doc(self):
        text = (ROOT / "docs" / "performance-governance.md").read_text(encoding="utf-8")
        self.assertNotIn("仅在基准、候选环境及清单同时匹配时自动追加两次复测", text)
        self.assertIn("即使校准清单为空也会自动追加两次复测", text)
        self.assertIn("仅当被比较基准、候选环境及校准清单同时匹配，且该指标连续三轮均超限时，才会触发硬阻断 `NO-GO`", text)

    # ------------------------------------------------------------------
    # #7: README.md and README.zh-CN.md publish workflow & placeholder
    # ------------------------------------------------------------------
    def test_7_readme_publish_examples(self):
        app_toml = (ROOT / "crates" / "app" / "Cargo.toml").read_text(encoding="utf-8")
        m_ver = re.search(r'^version\s*=\s*"(\d+\.\d+)\.\d+"', app_toml, re.M)
        self.assertIsNotNone(m_ver)
        short_ver = m_ver.group(1)

        for fname in ("README.md", "README.zh-CN.md"):
            text = (ROOT / fname).read_text(encoding="utf-8")
            self.assertNotIn("publish.ps1 2.1 ", text, f"Stale 2.1 example still in {fname}")
            self.assertIn("publish.ps1 <X.YY> -PrepareOnly", text, f"Missing -PrepareOnly in {fname}")
            self.assertIn("verify-main.ps1 -Publish", text, f"Missing verify-main admission in {fname}")
            self.assertIn("signing-key.blob", text, f"Missing signing key prerequisite in {fname}")
            self.assertIn(short_ver, text, f"Current version {short_ver} should be referenced in {fname}")

    # ------------------------------------------------------------------
    # #944 & #962: docs/feature-development-guide.md no stale checkpoint/repeat
    # ------------------------------------------------------------------
    def test_944_and_962_feature_guide_invariants(self):
        text = (ROOT / "docs" / "feature-development-guide.md").read_text(encoding="utf-8")
        self.assertNotIn("核对并恢复", text)
        self.assertNotIn("ai_checkpoints", text)
        self.assertNotIn("连续计划只累计已完成切片，恢复时读取已确认进度", text)
        self.assertNotRegex(text, r'"repeat"\s*:')
        self.assertIn('"slice":', text)
        self.assertIn("当前正式版本不支持重启后续跑分片", text)
        self.assertIn("单次分片调用（`slice`）只累计已完成切片，当前正式版本不支持跨重启恢复分片进度", text)

    # ------------------------------------------------------------------
    # #1187: Modern icon tally & offline LICENSE-LUCIDE refresh
    # ------------------------------------------------------------------
    def test_1187_icon_tally_and_offline_license_sync(self):
        res = subprocess.run(
            [sys.executable, str(SCRIPTS / "build_modern_icons.py"), "--check"],
            capture_output=True,
            text=True,
            timeout=20,
        )
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)

        lic = (ROOT / "assets" / "icons" / "modern" / "LICENSE-LUCIDE.txt").read_text(encoding="utf-8")
        self.assertIn("(91 icons)", lic)
        self.assertIn("(76 icons)", lic)
        self.assertNotIn("(90 icons)", lic)
        self.assertNotIn("(75 icons)", lic)

        manifest = json.loads((ROOT / "assets" / "icons" / "modern" / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(len(manifest["icons"]), 167)
        self.assertEqual([x["index"] for x in manifest["icons"]], list(range(167)))

        # Verify offline sync refreshes a stale LICENSE-LUCIDE.txt while preserving verbatim license body
        mod = load_module("build_modern_icons", SCRIPTS / "build_modern_icons.py")
        with tempfile.TemporaryDirectory(prefix="cellan-1187-") as td:
            out_dir = Path(td)
            stale = lic.replace("(91 icons)", "(90 icons)").replace("(76 icons)", "(75 icons)")
            (out_dir / "LICENSE-LUCIDE.txt").write_text(stale, encoding="utf-8")
            mod.sync_license_file("1.82.0", 91, 76, out_dir=out_dir)
            refreshed = (out_dir / "LICENSE-LUCIDE.txt").read_text(encoding="utf-8")
            self.assertEqual(refreshed, lic)

    # ------------------------------------------------------------------
    # #1209: Stroke order reproducibility & 300+ verification
    # ------------------------------------------------------------------
    def test_1209_stroke_order_repro_and_verification(self):
        readme = (ROOT / "assets" / "stroke_order.README.md").read_text(encoding="utf-8")
        self.assertNotIn("work/probe/stroke_sort.ps1", readme)
        self.assertNotIn("work/probe/stroke_parity_xl.ps1", readme)
        self.assertNotRegex(readme, r"(?m)^\s*\.\.\.\s*$")
        self.assertIn("scripts/verify_stroke_order.py", readme)
        self.assertIn("Unihan.zip", readme)

        res = subprocess.run(
            [sys.executable, str(SCRIPTS / "verify_stroke_order.py")],
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertIn("27584 entries (55168 bytes)", res.stdout)
        self.assertIn("300/300", res.stdout)

        # Verify deterministic Unihan parsing & generation mode on a synthetic Unihan snippet
        with tempfile.TemporaryDirectory(prefix="cellan-1209-") as td:
            unihan_file = Path(td) / "Unihan_IRGSources.txt"
            out_bin = Path(td) / "stroke_unihan.bin"
            unihan_file.write_text(
                "# Synthetic Unihan snippet\n"
                "U+4E00\tkTotalStrokes\t1\n"
                "U+4E00\tkRSUnicode\t1.0\n"
                "U+4E8C\tkTotalStrokes\t2\n"
                "U+4E8C\tkRSUnicode\t7.0\n"
                "U+4E09\tkTotalStrokes\t3\n"
                "U+4E09\tkRSUnicode\t1.2\n"
                "U+738B\tkTotalStrokes\t4\n"
                "U+738B\tkRSUnicode\t96.0\n",
                encoding="utf-8",
            )
            gen = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS / "verify_stroke_order.py"),
                    "--generate",
                    "--unihan",
                    str(unihan_file),
                    "--out",
                    str(out_bin),
                ],
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(gen.returncode, 0, gen.stderr + gen.stdout)
            self.assertEqual(out_bin.stat().st_size, 55168)

            chk = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS / "verify_stroke_order.py"),
                    "--unihan",
                    str(unihan_file),
                ],
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(chk.returncode, 0, chk.stderr + chk.stdout)
            self.assertIn("unihan_kTotalStrokes=4/4", chk.stdout)

    # ------------------------------------------------------------------
    # #1649 & #1666: packaging/使用说明.txt CPU & save/recovery semantics
    # ------------------------------------------------------------------
    def test_1649_and_1666_user_manual(self):
        manual = (ROOT / "packaging" / "使用说明.txt").read_text(encoding="utf-8")
        # #1649: x86-64-v3 / AVX2 + VM/cloud desktop exposure
        self.assertIn("x86-64-v3", manual)
        self.assertIn("AVX2", manual)
        self.assertIn("虚拟机", manual)
        self.assertIn("透传", manual)

        # #1666: no false claim of silent auto-save on close; accurate prompt & independent autorecover
        self.assertNotIn("关闭已有工作簿或退出程序时，也会自动保存修改", manual)
        self.assertIn("弹出保存确认提示", manual)
        self.assertIn("不会静默自动覆写原文件", manual)
        self.assertIn("独立于“自动保存”的开关", manual)
        self.assertIn("关闭自动恢复开关后，将不再生成恢复草稿", manual)

    # ------------------------------------------------------------------
    # #1650: THIRD_PARTY_NOTICES.txt synchronized with Cargo.lock
    # ------------------------------------------------------------------
    def test_1650_third_party_notices_sync_and_verifier(self):
        res = subprocess.run(
            [sys.executable, str(SCRIPTS / "verify_third_party_notices.py")],
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertIn("0 stale, 0 missing", res.stdout)

        notices = (ROOT / "packaging" / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8")
        self.assertIn("cobyla 1.0.4 —", notices)
        self.assertIn("microlp 0.7.0 —", notices)
        self.assertNotIn("umya-spreadsheet", notices)

        # Negative test: verifier catches stale + missing entries
        mod = load_module("verify_third_party_notices", SCRIPTS / "verify_third_party_notices.py")
        with tempfile.TemporaryDirectory(prefix="cellan-1650-") as td:
            bad_notices = Path(td) / "THIRD_PARTY_NOTICES.txt"
            corrupted = notices.replace(
                "cobyla 1.0.4 — MIT (LICENSE.md, Copyright (c) 2020-2023 Rémi Lafage)",
                "umya-spreadsheet 3.1.1 — MIT",
            )
            bad_notices.write_text(corrupted, encoding="utf-8")
            errs = mod.audit_notices(notices_path=bad_notices, check_cache=False)
            joined = "\n".join(errs)
            self.assertIn("umya-spreadsheet 3.1.1", joined)
            self.assertIn("cobyla 1.0.4", joined)

    # ------------------------------------------------------------------
    # #1651: packaging/README.md accurate GPU backend selection order
    # ------------------------------------------------------------------
    def test_1651_packaging_readme_gpu_backend_order(self):
        text = (ROOT / "packaging" / "README.md").read_text(encoding="utf-8")
        self.assertNotIn("优先使用 OpenGL 3.3 `glow` 硬件加速，不支持时自动降级到 `wgpu`", text)
        self.assertIn("本地 Windows 桌面", text)
        self.assertIn("优先尝试 `wgpu`", text)
        self.assertIn("远程桌面（RDP）", text)
        self.assertIn("优先尝试 OpenGL 3.3（`glow`）", text)
        self.assertIn("`ui.ini`", text)
        self.assertIn("--renderer=", text)


if __name__ == "__main__":
    unittest.main(verbosity=2)
