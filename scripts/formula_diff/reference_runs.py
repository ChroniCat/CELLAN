"""Tie formula comparisons to inputs and observations from one invocation."""
from __future__ import annotations

from collections import Counter
from contextlib import contextmanager
import csv
from pathlib import Path
import tempfile

from output_paths import FileOutputs
from schema import read_json, read_jsonl


# CELLAN_formula_baseline_Excel2021_20326_UTF8_r1, including its optional WPS reference.
# Never derive the expected set from the candidate's results or a local count.
FROZEN = {
    "04_CELLAN_formula_diagnostics_6c645ee.xlsx": "d62211ad1a642e1441b6fb43be0ab9f633b38ee9d2daa65eb177d86c68e1c315",
    "Excel_reference.xlsx": "1948a0fc309ffd6a740eb92137eb14882558f41cffd450e75d279bca4b81b1d8",
    "wps_29690_20261201/WPS_saved.xlsx": "996143385dccfcec73d3e9cee061d288fd7c9e62f2b8c08cbbfa8b76d82f25dc",
    "compare_recalculated.py": "8d87e43dfaa725f32928ec88df9d4cf2011312625bd226e13ba3d4e269634b1c",
    "core_case_ids.txt": "d259fdfd648b4e83f0c647503bb0bf052ecaa8f1fa886b315532e65439313f08",
    "cases_manifest.json": "dfeec6942771b7f7dbf9e67fefdbd8797d60b2d8b5e51be9ed124907000b14ea",
}


def new_trial(root: Path, name: str) -> Path:
    parent = root / name
    parent.mkdir(parents=True, exist_ok=True)
    return Path(tempfile.mkdtemp(dir=parent, prefix="run-"))


@contextmanager
def pinned_inputs(*paths: Path):
    versions = FileOutputs(list(paths), []).inputs
    for path, version in versions.items():
        if version.digest is None:
            raise FileNotFoundError(path)
    yield {path: version.digest.hex() for path, version in versions.items()}
    for version in versions.values():
        version.verify()


def unique_rows(rows):
    by_id = {}
    for row in rows:
        key = row.get("id")
        if not key or key in by_id:
            raise ValueError(f"Missing or duplicate case ID {key!r}")
        by_id[key] = row
    return by_id


def frozen_cases(root: Path, digests: dict):
    for path, digest in digests.items():
        if FROZEN[path.relative_to(root).as_posix()] != digest:
            raise ValueError(f"Unexpected frozen input version for {path.name}")
    manifest = read_json(root / "cases_manifest.json")
    universe = unique_rows([*manifest["cases"], *manifest["arrays"]])
    ids = (root / "core_case_ids.txt").read_text(encoding="utf-8-sig").splitlines()
    if len(ids) != 14_737 or len(set(ids)) != len(ids) or not set(ids) <= universe.keys():
        raise ValueError("Expected exactly 14,737 distinct registered core cases")
    return ids, universe


def frozen_results(folder: Path, universe: dict, summary: dict):
    with (folder / "differences.csv").open(encoding="utf-8-sig", newline="") as stream:
        rows = unique_rows(csv.DictReader(stream))
    counts = Counter(row["status"] for row in rows.values())
    if (rows.keys() != universe.keys() or summary["cases"] != len(universe)
            or counts != Counter(summary["counts"])
            or any(row.get("formula") != universe[key]["formula"] for key, row in rows.items())):
        raise ValueError(f"Results in {folder} do not match the frozen manifest")
    return rows


def requested_engines(engine: str):
    return ("excel", "wps") if engine == "both" else (engine,)


def host_report(folder: Path, kind: str, engine: str, inputs: dict):
    path = folder / f"{kind}_{engine}.jsonl"
    meta = read_json(path.with_suffix(".meta.json"))
    if (meta.get("engine") != engine or meta.get("available") is not True
            or meta.get("new_private_instance") is not True or not meta.get("engine_version")
            or meta.get("error") or meta.get("inputs") != inputs):
        raise ValueError(f"Invalid {engine} {kind} observations: {meta.get('error') or 'metadata mismatch'}")
    return path, meta


def batch_report(out: Path, engine: str, inputs: dict):
    cases = unique_rows(read_jsonl(out / "cases.jsonl"))
    actual = out / "actual.jsonl"
    if not cases:
        raise ValueError("Empty batch")
    versions = {"cellan": (actual, read_json(actual.with_suffix(".meta.json")))}
    for name in requested_engines(engine):
        versions[name] = host_report(out, "oracle", name, inputs)
    for name, (path, meta) in versions.items():
        rows = unique_rows(read_jsonl(path))
        count = meta.get("total_cases" if name == "cellan" else "case_count")
        if rows.keys() != cases.keys() or meta.get("engine") != name or count != len(cases):
            raise ValueError(f"Wrong {name} batch or case count")
        for key, row in rows.items():
            formula = cases[key]["formula"].strip()
            if not formula.startswith("="):
                formula = "=" + formula
            if (row.get("engine") != name or row.get("formula") != formula or not row.get("status")
                    or (row["status"] == "ok" and row.get("result") is None)):
                raise ValueError(f"Mismatched {name} result for {key}")
    return tuple(versions[name][0] if name in versions else None for name in ("excel", "wps"))


def corpus_observations(folder, engine, targets, inputs, workbook):
    """Keep successful reads distinct from unavailable engines and missing/failed cells."""
    path, meta = host_report(folder, "corpus", engine, inputs)
    if (meta.get("workbook") != workbook or meta.get("calculated") is not True
            or meta.get("target_count") != len(targets)):
        raise ValueError(f"No completed calculation for {engine} on {workbook}")
    rows = unique_rows(read_jsonl(path))
    good = {}
    for target in targets:
        row = rows.get(target["id"])
        if (row and row.get("engine") == engine and row.get("status") == "ok"
                and row.get("result") is not None
                and all(row.get(k) == target[k] for k in ("sheet", "cell", "formula"))
                and row.get("workbook", workbook) == workbook):
            good[target["id"]] = row
    return good, meta
