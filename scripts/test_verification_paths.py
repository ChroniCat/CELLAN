"""T01 回归。先构建 sheetcore 两个 example，再运行本脚本，可传 --examples-dir。

只使用当前工作树 target 下的合成小表。目录清理仅模拟，不调用 Cargo 或 Office。
"""
from __future__ import annotations

import argparse
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
from copy import deepcopy
import stat
import subprocess
import sys
import tempfile
import unittest
from types import ModuleType, SimpleNamespace
from unittest.mock import patch
from zipfile import ZIP_DEFLATED, ZipFile

import openpyxl

import acceptance_e2e as acceptance
from formula_diff.output_paths import staged_files

SCRIPTS = Path(__file__).resolve().parent
TARGET = SCRIPTS.parent / "target"
EXAMPLES = TARGET / "debug" / "examples"
CASE = '{"id":"one","formula":"=3+4"}\n'


def snapshot(*paths: Path):
    return [hashlib.sha256(p.read_bytes()).hexdigest() if p.is_file() else None for p in paths]


@contextlib.contextmanager
def read_only(path: Path):
    path.chmod(stat.S_IREAD)
    try:
        yield
    finally:
        path.chmod(stat.S_IWRITE)


@contextlib.contextmanager
def temporary_environment(changes):
    # Only touch selected keys. Clearing the process environment on Windows
    # can drop unrelated empty values (including git config entries).
    previous = {k: os.environ.get(k) for k in changes}
    def apply(values):
        for key, value in values.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
    try:
        apply(changes)
        yield
    finally:
        apply(previous)


class SyntheticFiles(unittest.TestCase):
    def setUp(self):
        TARGET.mkdir(exist_ok=True)
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(dir=TARGET, prefix="verify-")))
        tmp = self.root / "private"
        tmp.mkdir()
        self.enterContext(temporary_environment({
            key: str(tmp) for key in ("TEMP", "TMP", "TMPDIR", "LOCALAPPDATA", "APPDATA")
        }))
        self.enterContext(patch.object(tempfile, "tempdir", str(tmp)))

    def book(self, path: Path, amount=99112233):
        path.parent.mkdir(parents=True, exist_ok=True)
        wb = openpyxl.Workbook()
        wb.active.title = "Keeper"
        wb.active["A1"] = amount
        wb.save(path)
        return path

    def command(self, program, *args, reject=False, fail_save=False):
        env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")
        env.pop("SC_FAIL_SAVE_STEP", None)
        if fail_save:
            env["SC_FAIL_SAVE_STEP"] = "sync-all"
        result = subprocess.run(
            [str(program), *map(str, args)], env=env, cwd=self.root, capture_output=True, timeout=60
        )
        stderr = result.stderr.decode("utf-8", errors="replace")
        if reject:
            self.assertNotEqual(result.returncode, 0, f"accepted {args}")
            self.assertTrue(stderr.strip())
        else:
            self.assertEqual(result.returncode, 0, stderr)
        if fail_save:
            self.assertIn("sync-all", stderr)
        return result


def rewrite_same_metadata(path: Path, *, replace=False):
    info = path.stat()
    data = path.read_bytes()
    if replace:
        other = path.with_suffix(".replacement")
        other.write_bytes(data)
        other.replace(path)
    else:
        path.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
    os.utime(path, ns=(info.st_atime_ns, info.st_mtime_ns))


class OutputVersions(SyntheticFiles):
    def test_zero_records_require_an_explicit_write(self):
        log, stats = self.root / "cases.jsonl", self.root / "stats.json"
        log.write_bytes(b"old cases")
        stats.write_bytes(b"old stats")
        before = snapshot(log, stats)
        with self.assertRaisesRegex(ValueError, "未写入"):
            with staged_files([], [log, stats]) as files:
                files.stages[stats].write_bytes(b"{}")
                files.record(stats)
                files.record(log, allow_empty=True)
        self.assertEqual(snapshot(log, stats), before)
        self.assertFalse(list(self.root.glob(".cellan-*")))
        with staged_files([], [log, stats]) as files:
            files.stages[log].write_bytes(b"")
            files.record(log, allow_empty=True)
            files.stages[stats].write_bytes(b"{}")
            files.record(stats)
        self.assertEqual((log.read_bytes(), stats.read_bytes()), (b"", b"{}"))

    def test_whole_group_rejects_rewritten_or_replaced_members(self):
        for member in ("input", "destination", "stage"):
            for replace in (False, True):
                with self.subTest(member=member, replace=replace):
                    source, first, last, a, b = [self.root / f for f in ("src", "first", "last", "a", "b")]
                    for path in (source, first, last, a, b):
                        path.write_bytes(b"new" if path in (a, b) else b"old")
                    files = acceptance.FileOutputs([source], [first, last])
                    files.record(first, a)
                    files.record(last, b)
                    changed = {"input": source, "destination": last, "stage": b}[member]
                    stamp = changed.stat()
                    rewrite_same_metadata(changed, replace=replace)
                    self.assertEqual(stamp.st_mtime_ns, changed.stat().st_mtime_ns)
                    self.assertEqual(stamp.st_size, changed.stat().st_size)
                    before = snapshot(source, first, last)
                    with self.assertRaises(ValueError):
                        files.publish()
                    self.assertEqual(snapshot(source, first, last), before)

    def test_missing_extra_empty_or_aliased_member_keeps_all_old_files(self):
        first, last, a, b = [self.root / f for f in ("first", "last", "a", "b")]
        for path in (first, last, a):
            path.write_bytes(b"old" if path != a else b"new")
        b.touch()
        for stages in ({first: a}, {first: a, last: b}, {first: a, last: a},
                       {first: a, last: first}, {first: a, b: last}):
            with self.subTest(stages=stages):
                files = acceptance.FileOutputs([], [first, last])
                with self.assertRaises(ValueError):
                    files.publish(stages)
                self.assertEqual((first.read_bytes(), last.read_bytes()), (b"old", b"old"))

    def test_publish_rechecks_later_destination_and_the_whole_result(self):
        first, last, a, b = [self.root / f for f in ("first", "last", "a", "b")]
        replace = Path.replace
        for changed in (first, last, b):
            with self.subTest(changed=changed):
                first.write_bytes(b"old")
                last.write_bytes(b"old")
                a.write_bytes(b"new")
                b.write_bytes(b"new")
                files = acceptance.FileOutputs([], [first, last])

                def interleave(path, dest):
                    result = replace(path, dest)
                    if dest == first:
                        rewrite_same_metadata(changed)
                    return result

                with patch.object(Path, "replace", interleave), self.assertRaisesRegex(ValueError, "部分文件"):
                    files.publish({first: a, last: b})
                self.assertFalse(a.exists())
                self.assertEqual(b.exists(), changed != first)
                if changed == b:
                    self.assertEqual(last.read_bytes(), b"old")
                self.assertNotEqual(changed.read_bytes(), b"new")


class FixturePaths(SyntheticFiles):
    def generate(self, out, *args, reject=False):
        self.command(sys.executable, "-B", SCRIPTS / "formula_diff/gen_fuzz.py",
                     "--out-dir", out, "--count", 2, *args, reject=reject)

    def test_incomplete_requests_do_not_replace_previous_results(self):
        out = self.root / "work"
        self.generate(out)
        paths = [out / name for name in ("fixture.xlsx", "fixture_map.json", "cases.jsonl", "fuzz_stats.json")]
        before = snapshot(*paths)
        self.generate(out, "--count", "-1", reject=True)
        self.assertEqual(snapshot(*paths), before)
        self.assertFalse(list(out.glob(".cellan-*")))

    def test_fixture_requires_paired_map(self):
        for mode in ("unspecified", "missing", "default"):
            with self.subTest(mode=mode):
                out = self.root / mode
                book = self.book(out / "fixture.xlsx" if mode == "default" else out / "keeper.xlsx")
                args = [] if mode == "default" else ["--fixture", book]
                if mode == "missing":
                    args += ["--fixture-map", out / "absent.json"]
                before = snapshot(book)
                self.generate(out, *args, reject=True)
                self.assertEqual(snapshot(book), before)
                self.assertEqual(list(out.iterdir()), [book])

    def test_new_and_paired_generation_preserve_inputs(self):
        out = self.root / "work"
        self.generate(out)
        book, mapping = out / "fixture.xlsx", out / "fixture_map.json"
        self.assertEqual(json.loads(mapping.read_text("utf-8"))["workbook"], str(book))
        before = snapshot(book, mapping)
        paired = self.root / "separate"
        self.generate(paired, "--fixture", book, "--fixture-map", mapping)
        self.assertEqual(snapshot(book, mapping), before)
        self.assertEqual((paired / "cases.jsonl").read_bytes(), (out / "cases.jsonl").read_bytes())
        self.assertEqual(json.loads((paired / "fuzz_stats.json").read_text("utf-8"))["total_cases"], 2)
        self.generate(out)
        self.assertEqual(snapshot(book, mapping), before)
        self.generate(paired, "--fixture-map", mapping)
        self.assertEqual(snapshot(book, mapping), before)

    def test_fixture_implicit_output_aliases(self):
        out = self.root / "work"
        self.generate(out)
        book, mapping = out / "fixture.xlsx", out / "fixture_map.json"
        for name, source in (("cases.jsonl", book), ("fuzz_stats.json", mapping)):
            with self.subTest(name=name):
                dest = self.root / name.replace(".", "_")
                dest.mkdir()
                (dest / name).hardlink_to(source)
                before = snapshot(book, mapping)
                self.generate(dest, "--fixture", book, "--fixture-map", mapping, reject=True)
                self.assertEqual(snapshot(book, mapping), before)
                self.assertEqual(list(dest.iterdir()), [dest / name])

    def test_fixture_builder_rejects_workbook_map_collision(self):
        book = self.book(self.root / "input.xlsx")
        before = snapshot(book)
        self.command(sys.executable, "-B", SCRIPTS / "formula_diff/fixture_builder.py",
                     "--output", book, "--map", book, reject=True)
        self.assertEqual(snapshot(book), before)

    def test_zero_cases_and_standalone_fixture_are_complete(self):
        out = self.root / "empty"
        self.generate(out, "--count", 0)
        self.assertEqual((out / "cases.jsonl").read_bytes(), b"")
        self.assertEqual(json.loads((out / "fuzz_stats.json").read_text("utf-8"))["total_cases"], 0)
        book = self.root / "single.xlsx"
        self.command(sys.executable, "-B", SCRIPTS / "formula_diff/fixture_builder.py", "--output", book)
        with contextlib.closing(openpyxl.load_workbook(book, read_only=True)) as wb:
            self.assertEqual(wb.sheetnames, ["Data", "HiddenRows", "Sheet2", "Eval"])

    @unittest.skipUnless(os.name == "nt", "Windows file sharing")
    def test_locked_stats_or_map_keeps_all_fixture_outputs(self):
        for mode in ("fuzz", "builder"):
            with self.subTest(mode=mode):
                dest = self.root / mode
                dest.mkdir()
                book, mapping = dest / "fixture.xlsx", dest / "fixture_map.json"
                cases, stats = dest / "cases.jsonl", dest / "fuzz_stats.json"
                if mode == "fuzz":
                    cases.write_bytes(b"old cases")
                    report = stats
                    cmd = ("gen_fuzz.py", "--out-dir", dest, "--count", "1")
                else:
                    self.book(book)
                    report = mapping
                    cmd = ("fixture_builder.py", "--output", book, "--map", mapping)
                report.write_bytes(b'{"old":true}')
                before = snapshot(book, mapping, cases, stats)
                args = (sys.executable, "-B", SCRIPTS / "formula_diff" / cmd[0], *cmd[1:])
                for hold in (lambda p: p.open("rb"), read_only):
                    with hold(report):
                        self.command(*args, reject=True)
                    self.assertEqual(snapshot(book, mapping, cases, stats), before)
                    self.assertEqual(list(dest.glob(".cellan-*")), [])
                self.command(*args)
                self.assertNotIn("old", json.loads(report.read_text("utf-8")))
                self.assertTrue(book.is_file() and mapping.is_file())


class HostUse(SyntheticFiles):
    def setUp(self):
        super().setUp()
        self.enterContext(patch.object(acceptance, "office_activation", return_value=contextlib.nullcontext()))

    def test_t19_snapshot_sees_late_checkpoints_in_both_schemas(self):
        # acceptance_probe scans the 1-based interval 6 through 201 inclusive.
        # Row 80 previously disappeared at the Office-side range(6, 80).
        class Sheets:
            Count = 1

            def __call__(self, si):
                return SimpleNamespace(Name="检查点", Cells=self.cells)

        for schema in ("status", "numeric"):
            with self.subTest(schema=schema):
                sheets = Sheets()
                cells = {(5, 6): "状态" if schema == "status" else ""}
                for r in (6, 79, 80, 201):
                    cells[r, 1] = f"cp-{r}"
                    cells[r, 3] = "42"
                    cells[r, 4] = "42"
                    cells[r, 5] = "42"
                    cells[r, 6] = "PASS" if r != 201 else "FAIL"
                sheets.cells = lambda row, col: SimpleNamespace(
                    Text=cells.get((row, col), ""),
                    Value2=42.03 if col == 5 and row == 201 else 42.0,
                )
                book = SimpleNamespace(Worksheets=sheets, Names=SimpleNamespace(Count=0),
                                       Close=lambda save: None)
                app = SimpleNamespace(Version="16.0", Hwnd=103, Visible=False, Quit=lambda: None,
                                      Workbooks=SimpleNamespace(Count=0, Open=lambda *args: book))
                com = ModuleType("win32com")
                com.client = ModuleType("win32com.client")
                com.client.DispatchEx = lambda prog: app
                with (patch.dict(sys.modules, {"win32com": com, "win32com.client": com.client}),
                      patch.object(acceptance, "running_office_pids", return_value={71}),
                      patch.object(acceptance, "office_pid_from_hwnd", return_value=81)):
                    result = acceptance.office_snapshot("excel", self.root / "fake.xlsx")
                self.assertTrue(result["ok"], result)
                points = {point["id"]: point for point in result["checkpoints"]}
                self.assertEqual(set(points), {"cp-6", "cp-79", "cp-80", "cp-201"})
                if schema == "status":
                    self.assertEqual(points["cp-201"]["status"], "FAIL")
                else:
                    self.assertEqual(points["cp-201"]["expected_value"], 42.0)
                    self.assertEqual(points["cp-201"]["actual_value"], 42.03)
                    self.assertEqual(points["cp-201"]["actual"], points["cp-201"]["expected"])
                    self.assertTrue(acceptance.office_issues("ordinary.xlsx", result, result))

    def test_t02_old_busy_unidentified_instances_are_untouched(self):
        # Inject at the actual DispatchEx import and the process-snapshot helpers.
        for host in ("excel", "wps"):
            for case, pid, count in (("old", 71, 0), ("old-busy", 71, 1), ("busy", 81, 1),
                                     ("unknown-count", 81, None), ("invalid", 0, 0), ("visible", 81, 0),
                                     ("swapped", 81, 0), ("lost", 81, 0), ("new", 81, 0)):
                with self.subTest(host=host, case=case):
                    events = []

                    class Books:
                        @property
                        def Count(self):
                            if count is None:
                                raise RuntimeError("no workbook count")
                            return count

                        def Open(self, name, update, ro):
                            events.append(("open", update, ro))
                            return SimpleNamespace(Worksheets=SimpleNamespace(Count=0),
                                                   Names=SimpleNamespace(Count=0),
                                                   Close=lambda save: events.append(("close", save)))

                    class App:
                        Version, Hwnd = "16.0", 103
                        Visible = case == "visible"
                        Workbooks = Books()

                        def __setattr__(self, key, value):
                            events.append(("write", key))

                        def Quit(self):
                            events.append(("quit",))

                    com = ModuleType("win32com")
                    com.client = ModuleType("win32com.client")
                    com.client.DispatchEx = lambda prog: App()
                    with (patch.dict(sys.modules, {"win32com": com, "win32com.client": com.client}),
                          patch.object(acceptance, "running_office_pids", return_value={71}),
                          patch.object(acceptance, "office_pid_from_hwnd", side_effect=[
                              pid, 71 if case == "swapped" else pid, 71 if case == "lost" else pid])):
                        result = acceptance.office_snapshot(host, self.root / "fake-only.xlsx")
                    if case in ("new", "lost"):
                        self.assertTrue(result["ok"], result)
                        self.assertEqual([e for e in events if e[0] != "write"],
                                         [("open", 0, True), ("close", False)] + ([("quit",)] if case == "new" else []))
                    else:
                        self.assertEqual(events, [])
                        self.assertFalse(result["ok"])


class AcceptanceOrigin(SyntheticFiles):
    def setUp(self):
        self.enterContext(patch.object(acceptance, "candidate_source", return_value={"commit": "c" * 40, "dirty": False}))
        super().setUp()
        self.caller = self.root / "caller"
        self.caller.mkdir()
        self.enterContext(contextlib.chdir(self.caller))

    def run_case(self, which, *, implicit=None, explicit=None, swap=False, release=False):
        root = self.root / which
        source = self.book(root / "samples" / "a.xlsx")
        work = root / "work"
        if swap == "during":
            self.book(source.parent / "b.xlsx")
        build, calls = [], []
        args = ["acceptance_e2e.py", "--acceptance-dir", str(source.parent),
                "--work-dir", str(work), "--host", "none"]
        if explicit:
            args.extend(["--target-dir", str(explicit)])
        if release:
            args.append("--release")
        expected = b"build-" + which.encode()
        original_check = acceptance.check_paths
        original_build = acceptance.build_probe

        def check(sources, targets, *other, **kwargs):
            for target in targets:
                self.assertTrue(Path(target).absolute().is_relative_to(root),
                                f"cross-tree check {target}")  # before any outside stat
            return original_check(sources, targets, *other, **kwargs)

        def fake(cmd, **kwargs):
            self.assertEqual(Path(kwargs["cwd"]), root)
            if cmd[0] == "cargo-test-double":
                self.assertIn("acceptance_probe", cmd)
                self.assertIn("--offline", cmd)
                self.assertIn("--locked", cmd)
                self.assertEqual("--release" in cmd, release)
                target = Path(kwargs["env"]["CARGO_TARGET_DIR"])
                self.assertTrue(target.is_absolute() and target.is_relative_to(root / "target"))
                self.assertTrue(target.resolve().is_relative_to(root / "target"))
                exe = target / ("release" if release else "debug") / "examples" / "acceptance_probe.exe"
                exe.parent.mkdir(parents=True, exist_ok=True)
                exe.write_bytes(expected)
                build.append(exe)
                return subprocess.CompletedProcess(cmd, 0)
            self.assertEqual(Path(cmd[0]), build[-1])
            calls.append(Path(cmd[0]).read_bytes())
            if swap == "during":
                build[-1].write_bytes(b"x" * len(expected))
            output = Path(cmd[2])
            self.assertTrue(output.resolve().is_relative_to(work))
            self.assertTrue(Path(cmd[4]).resolve().is_relative_to(work))
            output.write_bytes(Path(cmd[1]).read_bytes())
            data = dict(input=cmd[1], output=cmd[2], output_bytes=output.stat().st_size,
                        output_sha256=snapshot(output)[0], load_ms=1, recalc_ms=2, save_ms=3,
                        sheets=1, reload_sheets=1, formulas=0, charts=0, tables=0, notes=0, pivots=0, reload_pivots=0,
                        mutations=[], load_fatal=False, reload_fatal=False, load_problem_count=0,
                        reload_problem_count=0, load_problems_sample=[], pivot_checks=[], filter_date_checks=[],
                        checkpoints=dict(present=False, ids=[], total=0, passed=0, failed=0, failures=[]))
            data["reload_checkpoints"] = deepcopy(data["checkpoints"])
            Path(cmd[4]).write_text(json.dumps(data), encoding="utf-8")
            return subprocess.CompletedProcess(cmd, 0)

        def built(*a, **kw):
            result = original_build(*a, **kw)
            if swap == "built":
                stamp = build[-1].stat()
                build[-1].write_bytes(b"x" * len(expected))
                os.utime(build[-1], ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
            return result

        with (temporary_environment({"CARGO_TARGET_DIR": str(implicit) if implicit else None}),
              patch.object(acceptance, "ROOT", root),
              patch.object(acceptance, "check_paths", side_effect=check),
              patch.object(acceptance, "cargo_bin", return_value="cargo-test-double"),
              patch.object(acceptance, "build_probe", side_effect=built),
              patch.object(acceptance.subprocess, "run", side_effect=fake),
              patch.object(sys, "argv", args), contextlib.redirect_stdout(io.StringIO())):
            status = acceptance.main()
        if explicit and str(explicit).startswith(".."):
            self.assertEqual(status, 2)
            self.assertFalse(build or calls)
        elif swap:
            self.assertEqual(len(build), 1)
            self.assertNotEqual(status, 0)
            self.assertEqual(calls, [expected] if swap == "during" else [])
            self.assertFalse((work / "saved" / "a.xlsx").exists())
        elif implicit and status != 0:
            self.assertFalse(build or calls, "foreign override may be rejected before building")
        else:
            self.assertEqual(status, 0)
            self.assertEqual(len(build), 1)
            self.assertEqual(calls, [expected])
            meta = json.loads((work / "report.json").read_text("utf8"))["meta"]
            self.assertEqual(meta["candidate"]["commit"], "c" * 40)
            self.assertEqual(meta["probe"]["path"], str(build[-1]))
            self.assertEqual(meta["probe"]["sha256"], hashlib.sha256(expected).hexdigest())
            self.assertEqual((work / "saved" / "a.xlsx").read_bytes(), source.read_bytes())
        return build

    def test_defaults_local_override_and_foreign_environment(self):
        a = self.run_case("Base")[0]
        b = self.run_case("Head")[0]
        self.assertNotEqual(a, b)
        self.run_case("Relative", explicit="target/acceptance", release=True)
        self.run_case("Inherited", implicit=a.parents[2])
        self.run_case("Reject", explicit="../Base/target")
        self.assertEqual(a.read_bytes(), b"build-Base")
        self.assertEqual(b.read_bytes(), b"build-Head")

    def test_changed_after_build_before_probe(self):
        self.run_case("SameSize", swap="built")
        self.run_case("BetweenInputs", swap="during")


class AcceptancePaths(SyntheticFiles):
    def drive(self, src, work, target=None, failure=None, only=None, after_probe=None):
        def probe(cmd, **_):
            if failure == "exit":
                return subprocess.CompletedProcess(cmd, 7, stderr="simulated failure")
            if failure == "missing":
                return subprocess.CompletedProcess(cmd, 0)
            if failure == "concurrent":
                (work / "saved/a.xlsx").write_bytes(b"new outside edit")
            output = Path(cmd[2])
            output.write_bytes(b"invalid" if failure == "invalid" else Path(cmd[1]).read_bytes())
            data = {
                "input": cmd[1], "output": cmd[2], "output_bytes": output.stat().st_size,
                "output_sha256": snapshot(output)[0],
                "load_ms": 1, "recalc_ms": 2, "save_ms": 3, "sheets": 1, "reload_sheets": 1,
                "formulas": 0, "charts": 0, "tables": 0, "notes": 0, "pivots": 0, "reload_pivots": 0, "mutations": [],
                "load_fatal": False, "reload_fatal": False, "load_problem_count": 0,
                "reload_problem_count": 0, "load_problems_sample": [], "pivot_checks": [], "filter_date_checks": [],
                "checkpoints": {"present": False, "ids": [], "total": 0, "passed": 0, "failed": 0, "failures": []},
            }
            data["reload_checkpoints"] = deepcopy(data["checkpoints"])
            if failure == "reload_drift":
                data["reload_checkpoints"].update(present=True, total=1, ids=["A"], passed=1)
            if failure == "stale":
                data["output"] = str(work / "saved" / output.name)
            if failure == "size":
                data["output_bytes"] += 1
            if failure == "pivot_missing":
                data.update(pivots=1, reload_pivots=1)
            if failure == "wrong_total":
                data["checkpoints"].update(present=True, total=2, passed=1)
            if failure == "failure_missing":
                data["checkpoints"].update(present=True, total=1, failed=1)
            if failure == "no_digest":
                data.pop("output_sha256")
            if failure == "short":
                data.pop("reload_fatal")
            if failure != "no_json":
                Path(cmd[4]).write_text(json.dumps(data), encoding="utf-8")
            if failure == "partial" and output.name == "b.xlsx":
                return subprocess.CompletedProcess(cmd, 7, stderr="simulated failure")
            if after_probe:
                after_probe()
            return subprocess.CompletedProcess(cmd, 0)

        args = ["acceptance_e2e.py", "--acceptance-dir", str(src), "--work-dir", str(work),
                "--target-dir", str(target or self.root / "build"), "--host", "none"]
        if only is not None:
            args.extend(["--only", only])
        with (
            patch.object(sys, "argv", args),
            patch.object(acceptance.shutil, "rmtree") as remove,
            patch.object(acceptance, "candidate_source", return_value={"commit": "a" * 40, "dirty": False}),
            patch.object(acceptance, "build_probe", return_value=acceptance.probe_version(Path(__file__))) as build,
            patch.object(acceptance.subprocess, "run", side_effect=probe),
            contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()),
        ):
            status = acceptance.main()
        # Only an exclusive session directory may be cleaned, never the caller's trees.
        for call in remove.call_args_list:
            path = Path(call.args[0])
            if path.parent != work or not path.name.startswith(".cellan-run-"):
                return status, remove.call_count, build.call_count
        return status, 0, build.call_count

    def test_t19_silent_changes_on_reload_and_partly_unmatched_selectors(self):
        src, work = self.root / "source", self.root / "round"
        self.book(src / "a.xlsx")
        self.assertEqual(self.drive(src, work, only="a.xlsx,missing"), (2, 0, 0))
        self.assertEqual(self.drive(src, work, failure="reload_drift"), (1, 0, 1))
        report = json.loads((work / "report.json").read_text("utf-8"))
        self.assertFalse(report["meta"]["passed"])
        self.assertTrue(report["results"][0]["hard_issues"])

    def test_t19_unfiltered_plan_partitions_success_and_failure_even_with_old_files(self):
        src, work = self.root / "source", self.root / "round"
        for i, filename in enumerate(("a.xlsx", "b.xlsx", "c.xlsx")):
            self.book(src / filename, i + 1)
        self.assertEqual(self.drive(src, work), (0, 0, 1))
        old = snapshot(work / "saved/b.xlsx", work / "json/b.json")
        self.book(src / "b.xlsx", 2027)
        self.assertEqual(self.drive(src, work, failure="partial"), (1, 0, 1))
        report = json.loads((work / "report.json").read_text("utf-8"))
        self.assertFalse(report["meta"]["passed"])
        self.assertEqual((report["meta"]["selected_count"], report["meta"]["archived_count"]), (3, 2))
        self.assertEqual(report["meta"]["probe_failures"], {"b.xlsx": 7})
        self.assertCountEqual([r["file"] for r in report["results"]], ["a.xlsx", "c.xlsx"])
        self.assertEqual(snapshot(work / "saved/b.xlsx", work / "json/b.json"), old)

    @staticmethod
    def baseline():
        sheet = dict(name="Dashboard", visible=-1, tables=14, charts=45, comments=2,
                     cf=267, pivots=[], page=dict(orientation=1, paper=9))
        cp = [dict(id="A", name="Net", status="PASS", actual="42"),
              dict(id="B", name="Gross", status="PASS", actual="50")]
        return dict(host="excel", ok=True, version="16.0", open_ms=3, sheet_count=1,
                    defined_names=2, sheets=[sheet], checkpoints=cp)

    def test_t19_saved_checkpoint_drift_reaches_command_exit_and_report(self):
        original = self.book(self.root / "src/ordinary.xlsx")
        verify = acceptance.run_office_verification
        for variant in ("match", "reordered", "lost", "failed", "duplicate", "duplicate-base",
                        "different-id", "data-value", "lost-sheet"):
            with self.subTest(variant=variant):
                before = self.baseline()
                after = deepcopy(before)
                cp = after["checkpoints"]
                if variant == "reordered":
                    cp.reverse()
                elif variant == "lost":
                    cp.pop()
                elif variant == "failed":
                    cp[1]["status"] = "FAIL"
                elif variant == "duplicate":
                    cp.insert(0, dict(cp[0], status="FAIL"))
                elif variant == "duplicate-base":
                    before["checkpoints"].append(dict(cp[0]))
                elif variant == "different-id":
                    cp[0]["id"] = "other"
                elif variant == "data-value":
                    for point in (cp[0], before["checkpoints"][0]):
                        point.pop("status")
                        point["expected"] = "42"
                    cp[0]["actual"] = "99"
                elif variant == "lost-sheet":
                    after["sheets"][0]["name"] = "Unknown"
                work = self.root / variant
                # Keep the real main, Office diff, verdict, publishing and exit code.
                # Replace only the probe executable and two observations.
                with (patch.object(acceptance, "office_snapshot", side_effect=[before, after]) as take,
                      patch.object(acceptance, "run_office_verification",
                                   side_effect=lambda mode, staged, saved: verify("excel", staged, saved))):
                    status, unsafe_cleanup, builds = self.drive(original.parent, work)
                self.assertEqual((take.call_count, unsafe_cleanup, builds), (2, 0, 1))
                report = json.loads((work / "report.json").read_text("utf-8"))
                ok = variant in ("match", "reordered")
                self.assertEqual((status, report["meta"]["passed"], report["results"][0]["passed"]),
                                 (0, True, True) if ok else (1, False, False))
                if not ok:
                    self.assertTrue(report["results"][0]["hard_issues"])

    @staticmethod
    def probe(filename, count, pivots=0, mutation=False):
        ids = sorted(acceptance.REGISTERED_POINTS.get(filename, set()))[:count]
        cp = dict(present=bool(count), ids=ids, total=count, passed=count, failed=0, failures=[])
        mutation_record = dict(name="deep_chain_B14_plus_1_and_restore", passed=True,
                               detail="before=5, after=6, restored=5")
        return dict(input=filename, sheets=1, reload_sheets=1, load_fatal=False, reload_fatal=False,
                    charts=45, tables=14, notes=48, pivots=pivots, reload_pivots=pivots, checkpoints=cp,
                    reload_checkpoints=deepcopy(cp),
                    pivot_checks=[dict(name=f"P{i}", compute_ok=True, date_fields=[]) for i in range(pivots)],
                    mutations=[mutation_record] if mutation else [], filter_date_checks=[])

    def test_t19_registered_rendering_sample_must_not_silently_lose_content(self):
        probe = self.probe("02_rendering_layout.xlsx", 5)
        for key, replacement in (("charts", 44), ("tables", 13), ("comments", 0),
                                 ("page", dict(orientation=2, paper=9)), ("unchanged", None)):
            with self.subTest(key=key):
                before = self.baseline()
                before["checkpoints"] = [dict(id=k, actual="42", status="PASS")
                                         for k in probe["checkpoints"]["ids"]]
                before["sheets"][0]["comments"] = 48
                for point in before["checkpoints"]:
                    point.pop("status")
                    point["expected"] = point["actual"]
                    point.update(expected_value=42, actual_value=42.0)
                after = deepcopy(before)
                if replacement is not None:
                    after["sheets"][0][key] = replacement
                with patch.object(acceptance, "office_snapshot", side_effect=[before, after]):
                    _, runs, _ = acceptance.run_office_verification("excel", self.root / "a", self.root / "b")
                ok, issues = acceptance.evaluate_workbook_verdict(probe, runs)
                self.assertEqual(ok, key == "unchanged", issues)
                if not ok:
                    self.assertTrue(issues)

    def test_t19_wrong_on_both_sides_cannot_pass_numeric_checkpoints(self):
        sample = "02_rendering_layout.xlsx"
        probe = self.probe(sample, 5)
        before = self.baseline()
        before["sheets"][0]["comments"] = 48
        before["checkpoints"] = [dict(id=k, actual="42", expected="42",
                                      expected_value=42.0, actual_value=42.0)
                                 for k in probe["checkpoints"]["ids"]]
        for label, changed, ok in [
            ("within", {"actual_value": 41.99}, True),
            ("edge", {"actual_value": 0.02, "expected_value": 0.0}, True),
            ("outside", {"actual_value": 42.021}, False),
            ("same wrong value", {"actual_value": 99, "actual": "99"}, False),
            ("bad status schema", {"status": "PASS"}, False),
            ("unavailable", {"actual_value": None}, False),
            ("expected missing", {"expected_value": None}, False),
            ("numeric text", {"actual_value": "42"}, False),
            ("boolean", {"expected_value": 1, "actual_value": True}, False),
            ("positive integer", {"expected_value": 2148139012, "actual_value": 2148139012}, True),
            ("spreadsheet error", {"expected_value": -2146826281, "actual_value": -2146826281}, False),
            ("not finite", {"actual_value": float("nan")}, False),
            ("infinite", {"expected_value": float("inf")}, False),
        ]:
            with self.subTest(label=label):
                observation = deepcopy(before)
                next(v for v in observation["checkpoints"] if v["id"] == "V02").update(changed)
                run = dict(host="wps", base=observation, saved=deepcopy(observation))
                verdict, issues = acceptance.evaluate_workbook_verdict(probe, [run])
                self.assertEqual(verdict, ok, issues)
                if not ok:
                    for side in ("原件", "保存副本"):
                        self.assertTrue(any(side in issue and "V02" in issue for issue in issues), issues)

        # A descriptive row in an unrelated workbook is not a failed numeric formula.
        before["checkpoints"] = [dict(id="note", actual="Example", expected="Explanation",
                                      expected_value=None, actual_value=None)]
        self.assertFalse(acceptance.office_issues("ordinary.xlsx", before, deepcopy(before)))

    def test_t19_registered_sample_evidence_counts_and_propagation(self):
        for filename, count, pivots, mutation, expected in (
            ("ordinary.xlsx", 0, 0, False, True),
            ("01_formula_engine.xlsx", 10, 0, True, True),
            ("01_formula_engine.xlsx", 0, 0, True, False),
            ("01_formula_engine.xlsx", 9, 0, True, False),
            ("01_formula_engine.xlsx", 10, 0, False, False),
            ("03_data_pivots.xlsx", 36, 4, False, True),
            ("03_data_pivots.xlsx", 35, 4, False, False),
            ("03_data_pivots.xlsx", 36, 3, False, False),
        ):
            with self.subTest(sample=filename, count=count, mutation=mutation, pivots=pivots):
                probe = self.probe(filename, count, pivots, mutation)
                ok, reasons = acceptance.evaluate_workbook_verdict(probe, [])
                self.assertEqual(ok, expected, reasons)
                if not expected:
                    self.assertTrue(reasons)

    def test_input_intersection_stops_before_any_cleanup(self):
        for slot in ("stage", "saved", "json", "temp", "saved/nested", ".", ".."):
            with self.subTest(slot=slot):
                work = self.root / slot.replace(".", "parent").replace("/", "-") / "work"
                src = (work / slot).resolve()
                books = [self.book(src / f"{name}.xlsx") for name in ("a", "b")]
                (work / "stage").mkdir(parents=True, exist_ok=True)
                before = snapshot(*books)
                self.assertEqual(self.drive(src, work), (2, 0, 0))
                self.assertEqual(snapshot(*books), before)

    def test_empty_input_or_colliding_output_keeps_old_run(self):
        src, work = self.root / "src", self.root / "work"
        src.mkdir()
        old = self.book(work / "saved/old.xlsx")
        self.assertEqual(self.drive(src, work), (2, 0, 0))
        book = self.book(src / "a.xlsx")
        before = snapshot(old, book)
        self.assertEqual(self.drive(src, work, work / "temp/build"), (2, 0, 0))
        (work / "report.json").hardlink_to(book)
        self.assertEqual(self.drive(src, work), (2, 0, 0))
        self.assertEqual(snapshot(old, book), before)

    def test_independent_outputs_keep_sample_bytes(self):
        work = self.root / "work"
        src = work / "sources"
        books = [self.book(src / f"{name}.xlsx") for name in ("a", "b")]
        before = snapshot(*books)
        self.assertEqual(self.drive(src, work), (0, 0, 1))
        self.assertEqual(snapshot(*books), before)
        self.assertEqual(snapshot(*(work / "saved" / p.name for p in books)), before)
        results = json.loads((work / "report.json").read_text("utf-8"))["results"]
        self.assertEqual([r["file"] for r in results], ["a.xlsx", "b.xlsx"])
        self.assertTrue((work / "report.md").is_file())

    def test_partial_session_never_reuses_old_results(self):
        for mode in ("exit", "missing", "concurrent"):
            with self.subTest(mode=mode):
                work = self.root / mode
                source = self.book(work / "incoming/a.xlsx")
                saved = self.book(work / "saved/a.xlsx", 2025)
                old = work / "json/a.json"
                old.parent.mkdir()
                old.write_text('{"old":true}', encoding="utf-8")
                sentinel = self.book(work / "temp/unrelated.xlsx")
                before = snapshot(source, sentinel, old, saved)
                status = 1 if mode == "exit" else 2
                self.assertEqual(self.drive(source.parent, work, failure=mode), (status, 0, 1))
                self.assertEqual(snapshot(source, sentinel, old), before[:3])
                if mode == "concurrent":
                    self.assertEqual(saved.read_bytes(), b"new outside edit")
                else:
                    self.assertEqual(snapshot(saved), before[3:])
                if mode == "exit":
                    self.assertEqual(json.loads((work / "report.json").read_text("utf-8"))["results"], [])
                else:
                    self.assertFalse((work / "report.json").exists())

    def test_only_without_matches_never_replaces_previous_summary(self):
        source = self.book(self.root / "input/a.xlsx")
        work = self.root / "work"
        saved = self.book(work / "saved/a.xlsx", 2025)
        summary = work / "report.json"
        summary.write_bytes(b'{"old":true}')
        before = snapshot(source, saved, summary)
        for only in ("typo", "", "  ,   "):
            with self.subTest(only=only):
                self.assertEqual(self.drive(source.parent, work, only=only), (2, 0, 0))
                self.assertEqual(snapshot(source, saved, summary), before)
        self.assertEqual(self.drive(source.parent, work, only="a.xlsx"), (0, 0, 1))
        self.assertEqual(snapshot(saved), before[:1])

    def test_only_keeps_all_references_and_explicitly_fails_the_skipped_pair(self):
        src, work = self.root / "src", self.root / "work"
        books = [self.book(src / f"{name}.xlsx", i) for i, name in enumerate(("a", "b", "ref"))]
        saved = self.book(work / "saved/b.xlsx", 2025)
        old = work / "json/b.json"
        old.parent.mkdir()
        old.write_bytes(b"old")
        before = snapshot(saved, old)
        self.assertEqual(self.drive(src, work, only="a.xlsx,b.xlsx", failure="partial"), (1, 0, 1))
        self.assertEqual(snapshot(saved, old), before)
        self.assertEqual(snapshot(*(work / "stage" / b.name for b in books)), snapshot(*books))
        self.assertEqual(snapshot(work / "saved/a.xlsx"), snapshot(books[0]))
        self.assertFalse((work / "saved/ref.xlsx").exists())
        report = json.loads((work / "report.json").read_text("utf-8"))
        self.assertIs(report["meta"]["passed"], False)
        self.assertEqual(report["meta"]["probe_failures"], {"b.xlsx": 7})
        self.assertEqual([r["file"] for r in report["results"]], ["a.xlsx"])
        self.assertIn("FAIL** b.xlsx", (work / "report.md").read_text("utf-8"))

    def test_probe_success_requires_a_fresh_matching_pair(self):
        source = self.book(self.root / "src/a.xlsx")
        for mode in ("invalid", "no_json", "stale", "size", "no_digest", "short",
                     "wrong_total", "failure_missing", "pivot_missing"):
            with self.subTest(mode=mode):
                work = self.root / mode
                saved = self.book(work / "saved/a.xlsx", 2025)
                old = work / "json/a.json"
                old.parent.mkdir()
                old.write_bytes(b"old")
                summary = work / "report.json"
                summary.write_bytes(b"old")
                before = snapshot(saved, old, summary)
                self.assertEqual(self.drive(source.parent, work, failure=mode), (2, 0, 1))
                self.assertEqual(snapshot(saved, old, summary), before)
                self.assertFalse((work / "stage/a.xlsx").exists())

    def test_equal_length_workbook_swap_before_driver_records_probe_is_rejected(self):
        source = self.book(self.root / "src/a.xlsx", 2025)
        other = self.book(self.root / "other.xlsx", 2026)
        # Both are valid workbooks. Pad only the ZIP comments to equal sizes.
        size = max(source.stat().st_size, other.stat().st_size) + 8
        for path in (source, other):
            with ZipFile(path, "a") as archive:
                archive.comment = b"x" * (size - path.stat().st_size)
        self.assertEqual(source.stat().st_size, other.stat().st_size)
        self.assertNotEqual(snapshot(source), snapshot(other))
        work = self.root / "work"
        saved = self.book(work / "saved/a.xlsx", 2000)
        report = work / "report.json"
        report.write_bytes(b"old")
        before = snapshot(source, saved, report)

        def swap():
            staged, = work.glob(".cellan-run-*/saved/a.xlsx")
            self.assertEqual(snapshot(staged), snapshot(source))
            staged.write_bytes(other.read_bytes())

        self.assertEqual(self.drive(source.parent, work, after_probe=swap), (2, 0, 1))
        self.assertEqual(snapshot(source, saved, report), before)
        self.assertFalse((work / "json/a.json").exists())

    def test_sample_added_after_staging_refuses_old_subset(self):
        source = self.book(self.root / "src/a.xlsx")
        work = self.root / "work"
        old = self.book(work / "saved/a.xlsx", 2025)
        before = snapshot(source, old)
        incoming = source.with_name("b.xlsx")
        self.assertEqual(self.drive(source.parent, work, after_probe=lambda: self.book(incoming)), (2, 0, 1))
        self.assertEqual(snapshot(source, old), before)
        self.assertTrue(incoming.is_file())
        self.assertFalse((work / "report.json").exists())

    def test_summary_is_last_and_rechecks_previously_published_files(self):
        source = self.book(self.root / "src/a.xlsx")
        work = self.root / "work"
        saved = self.book(work / "saved/a.xlsx", 2000)
        report, markdown = work / "report.json", work / "report.md"
        for path in (report, markdown):
            path.write_bytes(b"old")
        replace = Path.replace
        published = []

        def interleave(path, dest):
            result = replace(path, dest)
            published.append(dest)
            if dest == markdown:
                rewrite_same_metadata(saved)
            return result

        with patch.object(Path, "replace", interleave):
            self.assertEqual(self.drive(source.parent, work), (2, 0, 1))
        self.assertIn(markdown, published)
        self.assertNotIn(report, published)
        self.assertEqual(report.read_bytes(), b"old")
        self.assertIn("退出码为 0", markdown.read_text("utf-8"))
        self.assertEqual(self.drive(source.parent, work), (0, 0, 1))
        meta = json.loads(report.read_text("utf-8"))["meta"]
        self.assertIs(meta["passed"], True)
        self.assertIn("退出码为 0", meta["admission_rule"])
        self.assertEqual(snapshot(saved), snapshot(source))

    def test_late_change_to_saved_copy_or_unselected_reference_rejects_run(self):
        src = self.root / "src"
        source = self.book(src / "a.xlsx")
        reference = self.book(src / "ref.xlsx")
        for slot in ("saved", "reference"):
            with self.subTest(slot=slot):
                work = self.root / slot
                old = self.book(work / "saved/a.xlsx", 2025)
                before = snapshot(source, reference, old)

                def edit_after_probe(_mode, stage, output):
                    rewrite_same_metadata(output if slot == "saved" else stage.parent / reference.name)
                    return "none", [], []

                with patch.object(acceptance, "run_office_verification", side_effect=edit_after_probe):
                    self.assertEqual(self.drive(src, work, only="a.xlsx"), (2, 0, 1))
                self.assertEqual(snapshot(source, reference, old), before)
                self.assertFalse((work / "report.json").exists())

    @unittest.skipUnless(os.name == "nt", "Windows file sharing")
    def test_held_summary_stops_before_build_and_again_before_publication(self):
        src, work = self.root / "input", self.root / "work"
        inputs = [self.book(src / name) for name in ("one.xlsx", "two.xlsx")]
        old = [self.book(work / "saved" / p.name, 2025) for p in inputs]
        reports = [work / "report.json", work / "report.md"]
        for report in reports:
            report.write_bytes(b'{"old":true}')
        before = snapshot(*inputs, *old, *reports)
        for report in reports:
            with report.open("rb"):
                self.assertEqual(self.drive(src, work, only="one"), (2, 0, 0))
            with contextlib.ExitStack() as locks:
                hold = lambda: locks.enter_context(report.open("rb"))
                self.assertEqual(self.drive(src, work, only="one", after_probe=hold), (2, 0, 1))
            self.assertEqual(snapshot(*inputs, *old, *reports), before)
            self.assertFalse((work / "json/one.json").exists())
            self.assertFalse((work / "stage/one.xlsx").exists())
        self.assertEqual(self.drive(src, work, only="one"), (0, 0, 1))
        self.assertEqual(snapshot(*inputs, *old), [*before[:2], before[0], before[3]])
        self.assertNotIn("old", json.loads(reports[0].read_text("utf-8")))


MAIN = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
REL = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
PKG = "http://schemas.openxmlformats.org/package/2006/relationships"


def synthetic_cache(path, external, local_cached, first_external=10):
    # Write the values and exact formulas independently of the engines.
    cases = []
    if external:
        cases.extend([("[1]Data!A1", first_external), ("[1]Data!A1*2+1", 21)])
    if local_cached is not None:
        cases.append(("1+2", local_cached))
    rows = "".join(f'<row r="{i}"><c r="A{i}"><f>{f}</f><v>{v}</v></c></row>'
                   for i, (f, v) in enumerate(cases, 1))
    types = (
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>'
        '<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>')
    rels = (f'<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/worksheet" '
            'Target="worksheets/sheet1.xml"/>')
    workbook = (f'<workbook xmlns="{MAIN}" xmlns:r="{REL}"><sheets>'
                '<sheet name="Test" sheetId="1" r:id="rId1"/></sheets>')
    parts = {
        "_rels/.rels": (f'<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/officeDocument" '
                        'Target="xl/workbook.xml"/></Relationships>'),
        "xl/worksheets/sheet1.xml": f'<worksheet xmlns="{MAIN}"><sheetData>{rows}</sheetData></worksheet>',
    }
    if external:
        types += ('<Override PartName="/xl/externalLinks/externalLink1.xml" '
                  'ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.externalLink+xml"/>')
        rels += f'<Relationship Id="rId2" Type="{REL}/externalLink" Target="externalLinks/externalLink1.xml"/>'
        workbook += '<externalReferences><externalReference r:id="rId2"/></externalReferences>'
        parts["xl/externalLinks/externalLink1.xml"] = (
            f'<externalLink xmlns="{MAIN}" xmlns:r="{REL}"><externalBook r:id="rId1">'
            '<sheetNames><sheetName val="Data"/></sheetNames><sheetDataSet><sheetData sheetId="0">'
            '<row r="1"><cell r="A1"><v>10</v></cell></row></sheetData></sheetDataSet>'
            '</externalBook></externalLink>')
        # A local, deliberately absent sibling, never a real or remote workbook.
        parts["xl/externalLinks/_rels/externalLink1.xml.rels"] = (
            f'<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/externalLinkPath" '
            'Target="other-synthetic.xlsx" TargetMode="External"/></Relationships>')
    parts["[Content_Types].xml"] = types + "</Types>"
    parts["xl/workbook.xml"] = workbook + "</workbook>"
    parts["xl/_rels/workbook.xml.rels"] = rels + "</Relationships>"
    with ZipFile(path, "x", compression=ZIP_DEFLATED) as z:
        for name, part in parts.items():
            z.writestr(name, part.encode("utf-8"))


class ExamplePaths(SyntheticFiles):
    def example(self, name, *args, **kwargs):
        exe = EXAMPLES / (name + (".exe" if os.name == "nt" else ""))
        self.assertTrue(exe.is_file(), f"请先构建示例程序 {exe}")
        return self.command(exe, *args, **kwargs)

    def test_t09_local_rate_excludes_correct_and_incorrect_external_links(self):
        for name, external, local, first, overall, local_pct, local_diff in (
            ("mixed", True, 77, 10, 200 / 3, 0, 1),
            ("external", True, None, 10, 100, None, 0),
            ("local", False, 3, 10, 100, 100, 0),
            ("local_wrong", False, 77, 10, 0, 0, 1),
            ("external_wrong", True, 3, 99, 200 / 3, 100, 0),
        ):
            with self.subTest(case=name):
                path, out = self.root / f"{name}.xlsx", self.root / name
                synthetic_cache(path, external, local, first)
                original = path.read_bytes()
                self.example("formula_diff", "scan-corpus", "--input", str(path), "--output", str(out))
                self.assertEqual(original, path.read_bytes())
                data = json.loads((out / "summary.json").read_text("utf-8"))
                cells = [json.loads(line) for line in (out / "cells.jsonl").read_text("utf-8").splitlines()]
                expected = []
                if external:
                    expected = [(True, "exact_match" if first == 10 else "value_diff"), (True, "exact_match")]
                if local is not None:
                    expected.append((False, "value_diff" if local_diff else "exact_match"))
                self.assertEqual([(c["has_external_link"], c["status"]) for c in cells], expected)
                self.assertEqual(data["compared_cells"], len(expected))
                self.assertEqual(data["local_diffs"], local_diff)
                self.assertEqual(data["local_compared_cells"], int(local is not None))
                self.assertEqual(data["local_matched_cells"], int(local is not None) - local_diff)
                self.assertAlmostEqual(data["match_rate_pct"], overall, delta=0.005)
                if local_pct is None:
                    self.assertIsNone(data["local_match_rate_pct"])
                else:
                    self.assertAlmostEqual(data["local_match_rate_pct"], local_pct, delta=0.005)

    def test_t19_real_probe_registered_formula_checks_and_restoration(self):
        for variant in ("complete", "nine", "absent", "no-input", "constant", "duplicate", "fail", "generic"):
            with self.subTest(case=variant):
                branch = self.root / variant
                src, work = branch / "source", branch / "result"
                src.mkdir(parents=True)
                wb = openpyxl.Workbook()
                name = "01_formula_engine.xlsx"
                ctrl = wb.active
                ctrl.title = "控制参数"
                if variant != "no-input":
                    ctrl["B14"] = 4
                deep = wb.create_sheet("深度依赖链")
                deep["A1"] = "='控制参数'!B14+1"
                if variant == "generic":
                    name = "ordinary.xlsx"
                elif variant != "absent":
                    points = wb.create_sheet("检查点")
                    points["F5"] = "状态"
                    for r in range(6, 15 if variant == "nine" else 16):
                        points[f"A{r}"] = f"CHK-{r - 5:03}"
                        points[f"B{r}"] = f"Net {r}"
                        points[f"C{r}"] = 5
                        points[f"D{r}"] = 5
                        points[f"F{r}"] = '=IF(C%d=D%d,"PASS","FAIL")' % (r, r)
                    if variant != "constant":
                        points["C10"] = "='深度依赖链'!A1"
                    if variant == "no-input":
                        # Isolate the missing propagation, with all ten CP values correct.
                        points["C10"] = 5
                    if variant == "duplicate":
                        points["A15"] = points["A6"].value
                    if variant == "fail":
                        points["C7"] = 77
                source = src / name
                wb.save(source)
                original = source.read_bytes()
                args = ["acceptance_e2e.py", "--acceptance-dir", str(src), "--work-dir", str(work),
                        "--target-dir", str(branch / "unused"), "--host", "none"]
                with (patch.object(sys, "argv", args),
                      patch.object(acceptance, "build_probe", return_value=acceptance.probe_version(EXAMPLES / "acceptance_probe.exe")),
                      contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO())):
                    status = acceptance.main()
                self.assertEqual(original, source.read_bytes())
                report = json.loads((work / "report.json").read_text("utf-8"))
                positive = variant in ("complete", "generic")
                self.assertEqual((status, report["meta"]["passed"]), (0, True) if positive else (1, False))
                if positive:
                    self.assertEqual(report["meta"]["probe_failures"], {})
                    self.assertEqual([item["file"] for item in report["results"]], [name])
                if variant == "complete":
                    proof = report["results"][0]["probe"]
                    self.assertEqual(proof["checkpoints"]["passed"], 10)
                    self.assertIn("deep_chain_B14_plus_1_and_restore",
                                  {m["name"] for m in proof["mutations"] if m["passed"]})
                    saved = openpyxl.load_workbook(work / "saved" / name, read_only=True, data_only=True)
                    try:
                        self.assertEqual(saved["控制参数"]["B14"].value, 4)
                        self.assertEqual(saved["检查点"]["C10"].value, 5)
                        self.assertTrue(all(saved["检查点"][f"F{i}"].value == "PASS" for i in range(6, 16)))
                    finally:
                        saved.close()

    def test_acceptance_session_with_real_probe(self):
        work = self.root / "work"
        source = self.book(self.root / "incoming/new.xlsx")
        unrelated = self.book(work / "stage/older.xlsx", 2000)
        saved = self.book(work / "saved/new.xlsx", 2025)
        before = snapshot(source, unrelated)
        exe = EXAMPLES / ("acceptance_probe.exe" if os.name == "nt" else "acceptance_probe")
        args = ["acceptance_e2e.py", "--acceptance-dir", str(source.parent), "--work-dir", str(work),
                "--target-dir", str(self.root / "build"), "--host", "none"]
        with (
            patch.object(sys, "argv", args),
            patch.object(acceptance.shutil, "rmtree") as remove,
            patch.object(acceptance, "build_probe", return_value=acceptance.probe_version(exe)),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            self.assertEqual(acceptance.main(), 0)
        for call in remove.call_args_list:
            self.assertTrue(Path(call.args[0]).name.startswith(".cellan-run-"))
        self.assertEqual(snapshot(source, unrelated), before)
        data = json.loads((work / "json/new.json").read_text("utf-8"))
        self.assertEqual(data["input"], str(work / "stage/new.xlsx"))
        self.assertEqual(data["output"], str(saved))
        self.assertEqual(data["output_sha256"], snapshot(saved)[0])
        self.assertEqual(json.loads((work / "report.json").read_text("utf-8"))["results"][0]["probe"], data)
        with contextlib.closing(openpyxl.load_workbook(saved, read_only=True)) as reloaded:
            self.assertEqual(reloaded["Keeper"]["A1"].value, 99112233)

    def test_eval_cases_metadata_and_fixture_aliases(self):
        for mode in ("same", "meta", "hardlink", "fixture"):
            with self.subTest(mode=mode):
                folder = self.root / mode
                book = self.book(folder / "input.xlsx")
                cases = folder / ("actual.meta.json" if mode == "meta" else "cases.jsonl")
                cases.write_text(CASE, encoding="utf-8")
                actual = cases if mode == "same" else folder / "actual.jsonl"
                if mode == "hardlink":
                    actual.hardlink_to(cases)
                if mode == "fixture":
                    (folder / "actual.meta.json").hardlink_to(book)
                before = snapshot(book, cases, actual)
                self.example("formula_diff", "eval-batch", "--cases", cases, "--fixture", book,
                             "--output", actual, reject=True)
                self.assertEqual(snapshot(book, cases, actual), before)

    def test_eval_partial_failure_and_success(self):
        cases, output, meta = [self.root / f for f in ("cases.jsonl", "out.jsonl", "out.meta.json")]
        cases.write_text(CASE + "invalid\n", encoding="utf-8")
        output.write_bytes(b"old results")
        meta.write_bytes(b"old metadata")
        before = snapshot(cases, output, meta)
        command = ("formula_diff", "eval-batch", "--cases", cases, "--output", output)
        self.example(*command, reject=True)
        self.assertEqual(snapshot(cases, output, meta), before)
        cases.write_text(CASE, encoding="utf-8")
        self.example(*command)
        self.assertEqual(json.loads(output.read_text("utf-8"))["id"], "one")
        self.assertEqual(json.loads(meta.read_text("utf-8"))["output_path"], str(output))

    def test_stateful_plan_and_late_relative_reference(self):
        for mode in ("plan", "book", "valid"):
            with self.subTest(mode=mode):
                folder = self.root / mode
                book = self.book(folder / "relative.xlsx")
                plan = folder / "plans.json"
                plan.write_text(json.dumps({"plans": [
                    {"plan_id": "first"}, {"plan_id": "second", "workbook": book.name},
                ]}), encoding="utf-8")
                output = {"plan": plan, "book": book}.get(mode, folder / "out.jsonl")
                before = snapshot(plan, book)
                self.example("formula_diff", "stateful-diff", "--plan", plan,
                             "--output", output, reject=mode != "valid")
                self.assertEqual(snapshot(plan, book), before)
                if mode == "valid":
                    self.assertEqual(len(output.read_text("utf-8").splitlines()), 2)

    def test_scan_implicit_paths_and_sibling_output(self):
        for name in ("cells.jsonl", "diffs.jsonl", "summary.json", "summary.md", "valid"):
            with self.subTest(name=name):
                src = self.root / name / "books"
                book = self.book(src / "input.xlsx")
                before = snapshot(book)
                dest = self.root / name / "scan"
                dest.mkdir()
                if name != "valid":
                    (dest / name).hardlink_to(book)
                self.example("formula_diff", "scan-corpus", "--input", src, "--output", dest,
                             reject=name != "valid")
                self.assertEqual(snapshot(book), before)
                if name == "valid":
                    self.assertEqual(json.loads((dest / "summary.json").read_text("utf-8"))["workbooks_loaded"], 1)
                    self.example("formula_diff", "scan-corpus", "--input", src,
                                 "--output", src / "nested", reject=True)
                    self.assertFalse((src / "nested").exists())

    def test_probe_and_recalc_sources_reports_and_existing_targets(self):
        for name in ("acceptance_probe", "formula_diff"):
            for mode in ("same", "report-input", "report-output", "alias", "ancestor", "syncfail", "valid"):
                with self.subTest(name=name, mode=mode):
                    folder = self.root / name / mode
                    book = self.book(folder / "input.xlsx")
                    output = book if mode == "same" else folder / "out.xlsx"
                    if mode not in ("same", "ancestor"):
                        self.book(output, 2025)
                    report = {"report-input": book, "report-output": output,
                              "ancestor": output / "report.json"}.get(mode, folder / "result.json")
                    if mode == "alias":
                        report.hardlink_to(book)
                    if mode == "syncfail":
                        report.write_bytes(b"old report")
                    args = ([book, output, "--json", report] if name == "acceptance_probe" else
                            ["recalc-workbook", "--input", book, "--output", output, "--report", report])
                    before = snapshot(book, output, report)
                    self.example(name, *args, reject=mode != "valid", fail_save=mode == "syncfail")
                    if mode != "valid":
                        self.assertEqual(snapshot(book, output, report), before)
                        self.assertFalse(output.is_dir())
                    else:
                        self.assertEqual(snapshot(book), before[:1])
                        with contextlib.closing(openpyxl.load_workbook(output, read_only=True)) as reloaded:
                            self.assertEqual(reloaded["Keeper"]["A1"].value, 99112233)
                        self.assertEqual(json.loads(report.read_text("utf-8"))["output"], str(output))

    @unittest.skipUnless(os.name == "nt", "Windows file sharing")
    def test_held_or_readonly_last_report_keeps_every_cli_output(self):
        book = self.book(self.root / "input.xlsx")
        cases = self.root / "cases.jsonl"
        cases.write_text(CASE, encoding="utf-8")
        for kind in ("probe", "recalc", "eval", "scan"):
            with self.subTest(kind=kind):
                dest = self.root / kind
                dest.mkdir()
                main, report = dest / "output.xlsx", dest / "report.json"
                if kind == "probe":
                    args = ("acceptance_probe", book, main, "--json", report)
                elif kind == "recalc":
                    args = ("formula_diff", "recalc-workbook", "--input", book, "--output", main, "--report", report)
                elif kind == "eval":
                    main, report = dest / "out.jsonl", dest / "out.meta.json"
                    args = ("formula_diff", "eval-batch", "--cases", cases, "--output", main)
                else:
                    main, report = dest / "cells.jsonl", dest / "summary.md"
                    args = ("formula_diff", "scan-corpus", "--input", book, "--output", dest)
                if kind in ("probe", "recalc"):
                    self.book(main, 2025)
                else:
                    main.write_bytes(b"old output")
                report.write_bytes(b"old report")
                before = snapshot(book, cases, main, report)
                for hold in (lambda p: p.open("rb"), read_only):
                    with hold(report):
                        self.example(*args, reject=True)
                    self.assertEqual(snapshot(book, cases, main, report), before)
                    self.assertEqual(set(dest.iterdir()), {main, report})
                self.example(*args)
                self.assertEqual(snapshot(book, cases), before[:2])
                self.assertNotEqual(snapshot(main), before[2:3])
                self.assertNotEqual(report.read_bytes(), b"old report")
                if kind in ("probe", "recalc"):
                    with contextlib.closing(openpyxl.load_workbook(main, read_only=True)) as reloaded:
                        self.assertEqual(reloaded["Keeper"]["A1"].value, 99112233)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--examples-dir", type=Path, default=EXAMPLES)
    opts, remaining = parser.parse_known_args()
    EXAMPLES = opts.examples_dir.resolve()
    unittest.main(argv=[sys.argv[0], *remaining], verbosity=2)
