"""Functional cases for three already-built examples. No compilation or Office."""
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import unittest
import zipfile
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
TREE = HERE.parent
EXAMPLES = TREE / "target" / "debug" / "examples"


class PerformanceExamples(unittest.TestCase):
    def setUp(self):
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory(dir=TREE / "target", prefix="perf-tools-")))
        self.enterContext(patch.object(tempfile, "tempdir", str(self.base)))

    def invocation(self, name, *args, fail=None):
        exe = (EXAMPLES / (name + ".exe")).resolve(strict=True)
        self.assertTrue(exe.is_relative_to(TREE / "target"))
        env = {k: v for k, v in os.environ.items() if k.upper() in
               {"SYSTEMROOT", "WINDIR", "COMSPEC", "NUMBER_OF_PROCESSORS", "PATH", "PATHEXT"}}
        env.update({k: str(self.base) for k in ("TEMP", "TMP", "TMPDIR", "APPDATA", "LOCALAPPDATA",
                                              "USERPROFILE", "HOME", "SC_PERF_DIR")})
        if fail:
            env["SC_FAIL_SAVE_STEP"] = fail
        return [str(exe), *map(str, args)], env

    def command(self, name, *args, fail=None):
        cmd, env = self.invocation(name, *args, fail=fail)
        return subprocess.run(cmd, env=env, cwd=self.base, timeout=120,
                              capture_output=True, text=True, encoding="utf-8", errors="replace")

    def test_probe_errors_exit_nonzero_and_do_not_count_old_fixture(self):
        path = self.base / "qa07-mixed-500.xlsx"
        for step in ("sync-all", "merge-sheet-data", "restore-unedited-sheets",
                     "rehome-sheets", "base-sheet-rels"):
            with self.subTest(step=step):
                result = self.command("perf_probe", "--one", 500, "mixed", fail=step)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(step, json.loads(result.stdout)["error"])
                self.assertTrue(json.loads(result.stdout)["error"].startswith("save:"))
                self.assertFalse(path.exists())
        ok = self.command("perf_probe", "--one", 500, "mixed")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        data = json.loads(ok.stdout)
        self.assertNotIn("error", data)
        self.assertEqual((data["kind"], data["cells"]), ("mixed", 500))
        self.assertTrue({"save_ms", "save2_ms", "load_ms"} <= data.keys())
        self.assertTrue(zipfile.is_zipfile(path))
        self.assertEqual(data["fixture_bytes"], path.stat().st_size)
        baseline = path.read_bytes()
        bad = self.command("perf_probe", "--one", 500, "mixed", fail="sync-all")
        self.assertNotEqual(bad.returncode, 0)
        self.assertEqual(path.read_bytes(), baseline)

    @unittest.skipUnless(os.name == "nt", "Windows file sharing")
    def test_second_write_denied_after_first_save_does_not_publish(self):
        cells = 10_000
        name = f"qa07-mixed-{cells}.xlsx"
        previous = self.base / "out" / name
        previous.parent.mkdir()
        previous.write_bytes(b"old")
        cmd, env = self.invocation("perf_probe", "--one", cells, "mixed")
        # Use distinct temp roots so the loader's snapshot is never the file being locked.
        output = previous.parent
        env["SC_PERF_DIR"] = str(output)
        with subprocess.Popen(cmd, env=env, cwd=self.base, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, encoding="utf-8", errors="replace") as child:
            # Outside the public output, the first atomic save has now committed.
            # Keep a read handle (without FILE_SHARE_DELETE) through the second save.
            try:
                until = time.monotonic() + 60
                while child.poll() is None and time.monotonic() < until:
                    stage = next(output.glob("*/" + name), None)
                    # Only a completed first workbook can be used to exercise save2.
                    if stage and zipfile.is_zipfile(stage):
                        with stage.open("rb") as lock:
                            self.assertTrue(zipfile.is_zipfile(lock))
                            out, err = child.communicate(timeout=120)
                        break
                    time.sleep(0.002)
                else:
                    self.fail("first workbook was not staged in time")
            finally:
                if child.poll() is None:
                    child.kill()
                    child.communicate(timeout=15)
        self.assertNotEqual(child.returncode, 0, err)
        self.assertTrue(json.loads(out)["error"].startswith("save2:"), out)
        self.assertEqual(previous.read_bytes(), b"old")

    def test_wave_selects_before_running(self):
        for args in [("--filter",), ("--filter", ""), ("--filter", "missing_probe_100k")]:
            p = self.command("perf_wave_bench", *args)
            self.assertNotEqual(p.returncode, 0)
            self.assertIn("no matching benchmark", p.stderr)
            self.assertNotIn("PERF_WAVE_JSON:", p.stdout)
        p = self.command("perf_wave_bench", "--list", "--filter", "date_format")
        self.assertEqual(p.returncode, 0)
        self.assertEqual(json.loads(p.stdout), ["date_format_100k"])
        all_items = self.command("perf_wave_bench", "--list")
        self.assertEqual(all_items.returncode, 0)
        names = json.loads(all_items.stdout)
        self.assertEqual(len(set(names)), len(names))
        self.assertGreaterEqual(len(names), 19)

    def test_wave_selection_has_exact_results(self):
        for term, expected in (("missing_probe_100k", []), ("date_format", ["date_format_100k"])):
            with self.subTest(term=term):
                p = self.command("perf_wave_bench", "--filter", term, "--no-warmup")
                names = [json.loads(line.partition(":")[2])["bench"] for line in p.stdout.splitlines()
                         if line.startswith("PERF_WAVE_JSON:")]
                self.assertEqual(names, expected)
                self.assertEqual(p.returncode == 0, bool(expected), p.stderr)

    def test_stress_edit_compares_to_forced_recalculation(self):
        import openpyxl
        for mode in ("auto", "manual"):
            with self.subTest(mode=mode):
                book = openpyxl.Workbook()
                book.active.title = "Base"
                sheet = book.create_sheet("Detail")
                sheet["D1"] = 2
                sheet["E1"] = "=D1*2"
                book.calculation.calcMode = mode
                book.calculation.fullCalcOnLoad = False
                buf = io.BytesIO()
                book.save(buf)
                path = self.base / (mode + ".xlsx")
                with zipfile.ZipFile(buf) as z, zipfile.ZipFile(path, "w") as out:
                    for name in z.namelist():
                        data = z.read(name)
                        if name == "xl/worksheets/sheet2.xml":
                            data, count = re.subn(rb'(<f>D1\*2</f>)<v(?:></v>|/>)',
                                                  rb'\1<v>4</v>', data)
                            self.assertEqual(count, 1)
                        out.writestr(name, data)
                read = openpyxl.load_workbook(path, data_only=True)
                self.assertEqual(read["Detail"]["E1"].value, 4)
                read.close()
                baseline = path.read_bytes()
                p = self.command("stress", "edit", path)
                log = p.stdout + p.stderr
                self.assertEqual(path.read_bytes(), baseline)
                self.assertEqual(p.returncode == 0, mode == "auto", log)
                if mode == "manual":
                    self.assertRegex(log, r"(?:R1C5|E1).*?\b4(?:\.0)?\b.*?\b14(?:\.0)?\b")
                else:
                    self.assertRegex(log, r"0\s*处差异")


if __name__ == "__main__":
    unittest.main()
