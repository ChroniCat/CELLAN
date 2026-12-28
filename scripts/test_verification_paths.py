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
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile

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


class SyntheticFiles(unittest.TestCase):
    def setUp(self):
        TARGET.mkdir(exist_ok=True)
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(dir=TARGET, prefix="verify-")))
        tmp = self.root / "private"
        tmp.mkdir()
        self.enterContext(patch.dict(os.environ, {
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
                "formulas": 0, "charts": 0, "pivots": 0, "reload_pivots": 0, "mutations": [],
                "load_fatal": False, "reload_fatal": False, "load_problem_count": 0,
                "reload_problem_count": 0, "load_problems_sample": [], "pivot_checks": [], "filter_date_checks": [],
                "checkpoints": {"present": False, "total": 0, "passed": 0, "failed": 0, "failures": []},
            }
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
            patch.object(acceptance, "build_probe", return_value="simulated") as build,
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


class ExamplePaths(SyntheticFiles):
    def example(self, name, *args, **kwargs):
        exe = EXAMPLES / (name + (".exe" if os.name == "nt" else ""))
        self.assertTrue(exe.is_file(), f"请先构建示例程序 {exe}")
        return self.command(exe, *args, **kwargs)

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
            patch.object(acceptance, "build_probe", return_value=exe),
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
