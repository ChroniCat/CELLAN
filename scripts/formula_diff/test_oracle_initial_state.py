"""Live, local synthetic regression. Run explicitly on an Excel/WPS test host."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import openpyxl

scripts = Path(__file__).resolve().parent


def run(host, script, out, *args):
    subprocess.run([
        "powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
        "-File", str(scripts / (script + ".ps1")), "-Engine", host,
        "-TimeoutSeconds", "15", "-OutDir", str(out), *map(str, args)],
        check=True, timeout=100)
    meta = json.loads(next(out.glob("*.meta.json")).read_text("utf-8-sig"))
    assert meta["new_private_instance"] and not meta["error"], meta
    name = "oracle" if script == "oracle_com" else "snapshots"
    data = (out / f"{name}_{host}.jsonl").read_text("utf-8-sig")
    return [json.loads(row) for row in data.splitlines() if row.strip()]


def main(host):
    root = scripts.parents[1] / "target"
    root.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        base = Path(tmp)
        fixture = base / "initial.xlsx"
        book = openpyxl.Workbook()
        sh = book.active
        sh.title = "Data"
        sh["D2"] = 10
        sh["D3"] = 20
        sh["A1"] = 7
        sh["B1"] = "=A1*2"
        book.create_sheet("Eval")
        book.save(fixture)
        original = hashlib.sha256(fixture.read_bytes()).digest()
        common = dict(sheet="Eval", cell="A1", isolated=True, is_array=False, max_rows=1, max_cols=1)
        mutate = dict(common, id="mutate", formula="=Data!D2", setup=[
            dict(sheet="Data", cell="D2", value=dict(type="number", value=99))])
        total = dict(common, id="sum", formula="=SUM(Data!D2:D3)")
        failures = []
        for idx, rows in enumerate([[mutate, total], [total, mutate]]):
            cases = base / "cases.jsonl"
            cases.write_text("".join(json.dumps(row)+"\n" for row in rows), "utf8")
            results = run(host, "oracle_com", base / str(idx), "-Cases", cases,
                          "-Fixture", fixture, "-BatchSize", "2")
            values = {r["id"]: r["result"]["value"] for r in results}
            print("isolated", idx, values)
            if values != {"sum": 30, "mutate": 99}:
                failures.append(values)
        plans = base / "plans.json"
        plan = dict(workbook=str(fixture), watch_ranges=[dict(sheet="Data", range="A1:B1")], steps=[])
        plans.write_text(json.dumps([dict(plan, plan_id=k) for k in ("first", "second")]), "utf8")
        samples = run(host, "stateful_oracle", base / "snapshots", "-Plan", plans)
        assert len(samples) == 2
        for snapshot in samples:
            cells = {k: cell.get("result", cell.get("value"))["value"] for k, cell in snapshot["cells"].items()}
            print(snapshot["plan_id"], cells)
            if cells != {"Data!A1": 7, "Data!B1": 14}:
                failures.append(snapshot["plan_id"])
        assert original == hashlib.sha256(fixture.read_bytes()).digest()
        assert not failures, failures


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", choices=["excel", "wps"], default="excel")
    main(parser.parse_args().host)
