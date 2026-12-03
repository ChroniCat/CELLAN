"""Offline checks for GUI fixtures. No windows, user input or desktop access."""
from pathlib import Path
import tempfile
import unittest
from xml.etree import ElementTree as ET
from zipfile import ZipFile

from desktop import create_fixture


class DesktopFixtureTests(unittest.TestCase):
    def test_reproducible_package_and_numeric_grid(self):
        with tempfile.TemporaryDirectory() as folder:
            a, b = (Path(folder) / name for name in ("a.xlsx", "b.xlsx"))
            create_fixture(a, 3)
            create_fixture(b, 3)
            self.assertEqual(a.read_bytes(), b.read_bytes())
            with ZipFile(a) as archive:
                self.assertIsNone(archive.testzip())
                self.assertTrue(all(part.date_time == (1980, 1, 1, 0, 0, 0) for part in archive.infolist()))
                parts = {name: ET.fromstring(archive.read(name)) for name in archive.namelist()}
                self.assertEqual(parts["_rels/.rels"][0].get("Target"), "xl/workbook.xml")
                self.assertEqual(parts["xl/_rels/workbook.xml.rels"][0].get("Target"), "worksheets/sheet1.xml")
                self.assertEqual(parts["xl/workbook.xml"].find(".//{*}sheet").get("name"), "Bench")
                sheet = parts["xl/worksheets/sheet1.xml"]
                self.assertEqual(sheet.find("{*}dimension").get("ref"), "A1:T3")
                cells = [(cell.get("r"), int(cell[0].text)) for cell in sheet.iterfind(".//{*}c")]
                self.assertEqual(cells, [(f"{chr(65 + i % 20)}{i // 20 + 1}", i + 1) for i in range(60)])

    def test_workload_sizes(self):
        with tempfile.TemporaryDirectory() as folder:
            for rows in (5_000, 50_000):
                path = Path(folder) / f"{rows}.xlsx"
                create_fixture(path, rows)
                with ZipFile(path) as archive, archive.open("xl/worksheets/sheet1.xml") as data:
                    # Read the stream incrementally rather than creating a million XML nodes.
                    first = data.read(1024)
                    self.assertIn(b'<c r="A1"><v>1</v></c>', first)
                    tail = first
                    while block := data.read(65536):
                        tail = (tail[-128:] + block)[-128:]
                    self.assertIn(f'<c r="T{rows}"><v>{20 * rows}</v></c>'.encode("ascii"), tail)

    def test_invalid_sizes_and_existing_files(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "workbook.xlsx"
            for rows in (0, -1, 1_048_577, 1.5, True):
                with self.assertRaises(ValueError):
                    create_fixture(path, rows)
            self.assertFalse(path.exists())
            path.write_bytes(b"existing")
            with self.assertRaises(FileExistsError):
                create_fixture(path, 5_000)
            self.assertEqual(path.read_bytes(), b"existing")


def reading():
    return dict(rows=5000, columns=20, first_swap_ms=100, grid_ready_ms=110, editable_ms=120,
                width_points=1200, height_points=760, pixels_per_point=1., smooth_scroll=True,
                wheel_lines=3, final_scroll_y=1200, changed_grid_pixels=2048, text_samples_ms=[10.] * 24,
                commit_samples_ms=list(range(24, 0, -1)), wheel_samples_ms=list(range(1, 121)))


class DesktopMeasurementTests(unittest.TestCase):
    def test_nearest_rank_and_stalls(self):
        from desktop import statistics_for_window
        data = statistics_for_window(reading(), 5000)
        self.assertEqual(data["wheel_p95_ms"], 114)
        self.assertEqual(data["wheel_p99_ms"], 119)
        self.assertEqual(data["commit_p95_ms"], 23)
        self.assertEqual(data["commit_samples_ms"][0], 24)
        self.assertEqual(data["wheel_over_50ms_count"], 70)
        self.assertEqual(data["wheel_over_100ms_count"], 20)
        self.assertEqual(data["wheel_over_500ms_count"], 0)

    def test_invalid_or_unverified_frame_data(self):
        from desktop import statistics_for_window
        for bad in (dict(wheel_samples_ms=[1] * 119), dict(text_samples_ms=[float("nan")] * 24),
                    dict(commit_samples_ms=[-1] * 24), dict(text_samples_ms=[False] * 24),
                    dict(first_swap_ms=112), dict(editable_ms=0), dict(final_scroll_y=0),
                    dict(rows=50000), dict(changed_grid_pixels=0), dict(smooth_scroll=None)):
            with self.subTest(field=list(bad)), self.assertRaises(ValueError):
                statistics_for_window({**reading(), **bad}, 5000)

    def test_modes_and_filters(self):
        from scenarios import jobs
        self.assertEqual(len(jobs("Desktop")), 2)
        for name in ("desktop_100k", "desktop_1m"):
            job, = jobs("Desktop", name)
            self.assertEqual(list(job.cases), [name])
            self.assertEqual(len(job.cases[name][1].split()), 15)
        self.assertFalse(any(j.binary == "desktop" for j in jobs("Full")))

    def test_display_and_viewport_drift(self):
        from desktop import check_window
        from unittest.mock import patch
        result = {"environment": {"display": {"dpi": 96}}}
        with patch("desktop.display_environment", return_value={"dpi": 96}):
            check_window(result, {"a": reading()})
            with self.assertRaises(ValueError):
                check_window(result, {"a": {**reading(), "pixels_per_point": 1.5}})
        with patch("desktop.display_environment", return_value={"dpi": 120}), self.assertRaises(ValueError):
            check_window(result, {"a": reading()})

    def test_process_isolation_and_no_false_success(self):
        import json
        import os
        from unittest.mock import patch
        from run import measure
        from scenarios import jobs
        job, = jobs("Desktop", "desktop_100k")

        def fake(command, *, env, timeout):
            tmp = Path(env["TEMP"])
            self.assertEqual(env["TMP"], str(tmp))
            self.assertNotIn("SC_SAVE_PROBE", env)
            self.assertEqual(env["APPDATA"], env["LOCALAPPDATA"])
            self.assertEqual(Path(env["LOCALAPPDATA"]), tmp / "profile")
            self.assertEqual(env["SC_INSTANCE_PORT"], "0")
            self.assertEqual(env["SC_AUTO_SHARE"], "0")
            self.assertEqual(env["SC_UPDATE_URL"], "off")
            self.assertEqual(command, ["mock.exe", "--renderer=glow", str(tmp / "bench.xlsx")])
            self.assertTrue((tmp / "desktop-probe").is_file())
            if payload is not None:
                (tmp / "desktop.json").write_text(json.dumps(payload), encoding="utf-8")
            return ""

        with (tempfile.TemporaryDirectory() as parent, patch.dict(os.environ, {"SC_SAVE_PROBE": "1"}),
              patch("run.execute", side_effect=fake), patch("desktop.create_fixture")):
            for payload in (None, {"error": "typing failed"}):
                with self.assertRaises(RuntimeError):
                    measure(job, "mock.exe", Path(parent))
            payload = {"metrics": reading()}
            records = measure(job, "mock.exe", Path(parent))
            self.assertEqual(records["desktop_100k"]["text_p95_ms"], 10)
            self.assertFalse(list(Path(parent).iterdir()))

    def test_desktop_report_and_environment_comparison(self):
        from compare import compact, summarize
        from desktop import statistics_for_window
        from report import render
        from scenarios import jobs
        from test_benchmark import fixture
        job, = jobs("Desktop", "desktop_100k")
        key, = job.cases
        data = statistics_for_window(reading(), 5000)
        result = {**fixture(), "mode": "Desktop", "cases": [key], "rounds": [{key: data}] * 3}
        result["environment"].update(
            display=dict(adapter="GPU <script>bad()", width_px=1920, height_px=1080, refresh_hz=60, dpi=96),
            window=dict(width_points=1200, height_points=760, pixels_per_point=1., wheel_lines=3))
        summarize(result, [job], None)
        html = render(result)
        self.assertEqual(html.count("<rect "), 360)
        self.assertIn("10.00 / 10.00 / 10.00 ms", html)
        self.assertIn("回车提交最长 <b>24.00 ms", html)
        self.assertIn("第 120 次 · 120.00 ms", html)
        self.assertIn("210 / 60 / 0", html)
        self.assertNotIn("GPU <script>", html)
        ref = compact(result)
        current = {**result, "environment": {**result["environment"], "backend": "other"}, "metrics": []}
        summarize(current, [job], ref)
        self.assertEqual(len(current["metrics"]), 15)
        self.assertEqual({m["status"] for m in current["metrics"]}, {"incomparable"})

    def test_explicit_desktop_baseline_checked_before_window_opens(self):
        from argparse import Namespace
        from unittest.mock import patch
        from run import run
        with (tempfile.TemporaryDirectory() as tmp, patch("run.execute", return_value="a" * 40),
              patch("run.environment", return_value={}), patch("desktop.display_environment", return_value={}),
              patch("run.build") as build):
            args = Namespace(mode="Desktop", compare=str(Path(tmp) / "absent.json"),
                             filter="", repeats=3, warmups=1, list=False)
            with self.assertRaises(FileNotFoundError):
                run(args)
            build.assert_not_called()

    def test_desktop_baseline_uses_only_native_metrics(self):
        from compare import baseline
        from scenarios import jobs
        reference = baseline("Reference", None, {"mode": "Desktop"})
        self.assertEqual(reference["mode"], "Desktop")
        self.assertFalse(reference["dirty"])
        self.assertGreaterEqual(reference["repeats"], 3)
        fields = {f"{key}.{field}" for job in jobs("Desktop")
                  for key, (_, names) in job.cases.items() for field in names.split()}
        self.assertEqual(reference["values"].keys(), fields)
        self.assertIn("display", reference["environment"])
        self.assertIn("window", reference["environment"])
