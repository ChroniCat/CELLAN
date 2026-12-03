"""Run with python -m unittest discover -s benchmarks."""
import json
import os
from argparse import Namespace
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from compare import baseline, classify, compact, load_reference, summarize
from report import render
from run import measure, run, save
from scenarios import APP, Job, jobs, parse


def fixture():
    return dict(schema=1, version="1.98.0", commit="a" * 40, dirty=False, started="2026-12-03",
                mode="Quick", repeats=3, warmups=1, baseline=None, warnings=[], metrics=[],
                environment=dict(os="Windows", cpu="CPU", logical_cpus=8, rustc="rustc",
                                 backend="glow", profile="bench"), cases=["example"],
                rounds=[{"example": {"time_ms": t}} for t in (11, 12, 13)])


CASE = Job("perf_wave_bench", [], {"example": ("<script>alert(1)</script>", "time_ms")})
LINE = 'PERF_WAVE_JSON: {"bench":"example","metrics":{"time_ms":12}}'


class ProtocolTests(unittest.TestCase):
    def test_tiers_are_nested_and_unique(self):
        previous = set()
        for mode, count in (("Quick", 6), ("Standard", 40), ("Full", 47)):
            cases = [k for job in jobs(mode) for k in job.cases]
            self.assertEqual(len(cases), count)
            self.assertEqual(len(set(cases)), count)
            self.assertLess(previous, set(cases))
            previous = set(cases)
        with self.assertRaises(ValueError):
            jobs("Quick", "missing")

    def test_app_prefix_and_partial_output(self):
        app, = jobs("Standard", "app_chart")
        lines = ["test ignored_test ... PERF_WAVE_APP_JSON: " + json.dumps({
            "bench": k, "metrics": dict.fromkeys(fields.split(), 0)
        }) for k, (_, fields) in APP.items()]
        self.assertEqual(parse(app, "\n".join(lines)).keys(), APP.keys())
        with self.assertRaises(ValueError):
            parse(app, lines[0])

    def test_rejects_false_success(self):
        for text in ("", LINE + "\n" + LINE, LINE.replace("time_ms", "typo"),
                     LINE.replace("12", "NaN"), LINE.replace("12", "-1"), LINE.replace("12", "true"),
                     LINE.replace("example", "other"), LINE[:-1]):
            with self.subTest(text=text), self.assertRaises(ValueError):
                parse(CASE, text)
        with self.assertRaisesRegex(ValueError, "save failed"):
            parse(jobs("Quick", "chain")[0], '{"kind":"chain","cells":10000,"error":"save failed"}')
        with self.assertRaisesRegex(ValueError, "hits"):
            parse(jobs("Standard", "merge_query")[0], 'PERF_WAVE_JSON: ' + json.dumps({
                "bench": "merge_query_10k_tall", "metrics": {
                    "build_10k_ms": 1, "query_100k_lookups_ms": 2, "batch_2k_into_2k_ms": 1, "hits": 0
                }}))

    def test_missing_memory_reading_is_not_an_improvement(self):
        job = Job("perf_probe", [], {"values_1": ("memory", "rss_load_mb")})
        with self.assertRaisesRegex(ValueError, "rss_load_mb"):
            parse(job, '{"kind":"values","cells":1,"rss_load_mb":0}')

    def test_probe_isolation_and_cleanup_on_failure(self):
        with tempfile.TemporaryDirectory() as parent, patch.dict(os.environ, {"SC_BAD": "1"}):
            with patch("run.execute", side_effect=RuntimeError("failed")) as execute:
                with self.assertRaises(RuntimeError):
                    measure(CASE, "fake", Path(parent))
            env = execute.call_args.kwargs["env"]
            self.assertNotIn("SC_BAD", env)
            self.assertEqual(env["TEMP"], env["LOCALAPPDATA"])
            self.assertEqual(env["TMP"], env["SC_PERF_DIR"])
            self.assertEqual(Path(env["TMP"]).parent, Path(parent))
            self.assertFalse(Path(env["TMP"]).exists())


class RunnerTests(unittest.TestCase):
    def test_warmup_excluded_and_failed_runs_not_published(self):
        args = Namespace(mode="Quick", filter="example", repeats=3, warmups=1, compare="None", list=False)
        records = [{"example": {"time_ms": value}} for value in (999, 11, 13, 12)]
        with (tempfile.TemporaryDirectory() as tmp, patch("run.HISTORY", Path(tmp)),
              patch("run.environment", return_value=fixture()["environment"]),
              patch("run.execute", side_effect=["a" * 40, "", "b" * 40, ""]),
              patch("run.jobs", return_value=[CASE]), patch("run.build", return_value={CASE.binary: "fake"}),
              patch("run.measure", side_effect=[*records, ValueError("failed check")]), patch("builtins.print")):
            run(args)
            with self.assertRaisesRegex(RuntimeError, "failed check"):
                run(args)
            result, = Path(tmp).glob("*/result.json")
            record = json.loads(result.read_text(encoding="utf-8"))
            self.assertEqual(record["metrics"][0]["samples"], [11, 13, 12])
            self.assertEqual(load_reference(result)["values"]["example.time_ms"], 12)
            self.assertTrue(result.with_name("report.html").is_file())
            failure, = Path(tmp).glob("*/failure.json")
            self.assertFalse(failure.with_name("reference.json").exists())
            self.assertIn("warmup", failure.read_text(encoding="utf-8"))


class ComparisonTests(unittest.TestCase):
    def test_thresholds_and_noise(self):
        for value, expected in [(94, "improved"), (95, "stable"), (105, "stable"), (106, "notice"),
                                (110, "notice"), (111, "warning"), (120, "warning"), (121, "severe")]:
            self.assertEqual(classify(value, 100, "ms")[0], expected)
        self.assertEqual(classify(0.8, 0.1, "ms")[0], "stable")
        self.assertEqual(classify(3, 1, "MiB")[0], "stable")
        self.assertEqual(classify(0, 0, "ms"), ("stable", None))
        self.assertEqual(classify(10, 0, "ms"), ("incomparable", None))
        self.assertEqual(classify(5, None, "ms"), ("new", None))

    def test_median_and_escaped_report(self):
        result = fixture()
        summarize(result, [CASE], None)
        self.assertEqual(result["metrics"][0]["median"], 12)
        html = render(result)
        self.assertNotIn("<script>alert(1)", html)
        self.assertIn("&lt;script&gt;", html)
        self.assertIn("11 · 12 · 13", html)

    def test_repository_baseline_covers_all_tiers(self):
        reference = baseline("Reference", None, {})
        self.assertFalse(reference["dirty"])
        self.assertGreaterEqual(reference["repeats"], 3)
        expected = {f"{key}.{field}" for job in jobs("Full")
                    for key, (_, fields) in job.cases.items() for field in fields.split()}
        self.assertEqual(reference["values"].keys(), expected)

    def test_previous_and_compatible_references(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            old = fixture()
            old["version"] = "1.97.0"
            summarize(old, [CASE], None)
            for folder, record in (("01", old), ("02", {**old, "dirty": True}),
                                   ("03", {**old, "cases": ["another"]})):
                (root / folder).mkdir()
                save(root / folder / "result.json", record)
            self.assertTrue(baseline("Previous", root, fixture())["dirty"])
            (root / "04").mkdir()
            save(root / "04/result.json", {**old, "version": "1.90.0"})
            (root / "05").mkdir()
            (root / "05/result.json").write_text("corrupt")
            now = fixture()
            chosen = baseline("PreviousRelease", root, now)
            self.assertFalse(chosen["dirty"])
            self.assertEqual(chosen["version"], "1.97.0")
            self.assertEqual(len(now["warnings"]), 1)
            self.assertEqual(load_reference(root / "01/result.json"), compact(old))
            ref = compact(old)
            ref["values"]["example.time_ms"] = 8
            current = fixture()
            summarize(current, [CASE], ref)
            self.assertEqual(current["metrics"][0]["status"], "severe")
            current = fixture()
            current["environment"]["cpu"] = "another"
            summarize(current, [CASE], ref)
            self.assertEqual(current["metrics"][0]["status"], "incomparable")
            self.assertIsNone(current["metrics"][0]["change_pct"])

    def test_noisy_measurements_do_not_trigger_a_regression(self):
        old = fixture()
        old["rounds"][-1]["example"]["time_ms"] = 200
        summarize(old, [CASE], None)
        self.assertEqual(old["metrics"][0]["median"], 12)
        self.assertEqual(old["metrics"][0]["status"], "noisy")
        ref = compact(old)
        self.assertEqual(ref["noisy"], ["example.time_ms"])
        current = fixture()
        summarize(current, [CASE], ref)
        self.assertEqual(current["metrics"][0]["status"], "noisy")

    def test_smoke_samples_are_never_rated(self):
        result = fixture()
        summarize(result, [CASE], None)
        ref = compact(result)
        for changes in ({"repeats": 1}, {"warmups": 0}):
            current = {**fixture(), **changes}
            summarize(current, [CASE], ref)
            self.assertEqual(current["metrics"][0]["status"], "incomparable")

    def test_invalid_baseline(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "bad.json"
            for obj in ({"schema": 2}, {"schema": 1, "values": {"k": -1}}):
                save(path, obj)
                with self.assertRaises(ValueError):
                    load_reference(path)
