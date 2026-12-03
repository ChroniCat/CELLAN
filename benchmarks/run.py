"""Orchestrate existing Rust benchmarks without adding runtime dependencies to CELLAN."""
import argparse
from collections import Counter
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import tomllib

import desktop
from compare import SCHEMA, LIMITS, baseline, compact, summarize
from report import render
from scenarios import jobs, parse

ROOT = Path(__file__).resolve().parents[1]
HISTORY = ROOT / "benchmark-results"


def execute(cmd, *, env=None, timeout=1800):
    p = subprocess.run(cmd, cwd=ROOT, env=env, stdin=subprocess.DEVNULL, capture_output=True,
                       encoding="utf-8", errors="replace", timeout=timeout)
    if p.returncode:
        raise RuntimeError(f"{cmd[0]} exited {p.returncode}\n{p.stdout[-1500:]}\n{p.stderr[-3500:]}")
    return p.stdout.strip()


def build(selected):
    """Use Cargo's artifact paths, including with custom target directories."""
    names = {job.binary for job in selected}
    commands = []
    if "desktop" in names:
        commands.append(["build", "-p", "app", "--no-default-features", "--features", "desktop-bench",
                         "--bin", "app"])
    if examples := sorted(names - {"app", "desktop"}):
        commands.append(["build", "-p", "sheetcore"] + [x for name in examples for x in ("--example", name)])
    if "app" in names:
        commands.append(["test", "-p", "app", "--no-default-features", "--features", "glow",
                         "--bin", "app", "--no-run"])
    binaries = {}
    for command in commands:
        print("Building", command[2], "(offline, profile bench) ...", flush=True)
        output = execute(["cargo", *command, "--offline", "--locked", "--profile", "bench",
                          "--message-format=json-render-diagnostics"])
        for line in output.splitlines():
            artifact = json.loads(line)
            if artifact["reason"] == "compiler-artifact" and artifact.get("executable"):
                name = artifact["target"]["name"]
                if name == "app" and "desktop" in names:
                    name = "desktop"
                if name in names:
                    binaries[name] = artifact["executable"]
    if names != binaries.keys():
        raise RuntimeError(f"Cargo did not build: {names - binaries.keys()}")
    return binaries


def environment():
    cpu = platform.processor()
    if sys.platform == "win32":
        import winreg
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
            cpu = winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
    # Hash overrides instead of exporting local paths or arbitrary compiler flags.
    overrides = sorted((k, v) for k, v in os.environ.items()
                       if k in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET",
                                "CARGO_BUILD_RUSTFLAGS", "RAYON_NUM_THREADS") or
                       k.startswith(("CARGO_PROFILE_BENCH_", "CARGO_PROFILE_RELEASE_")) or
                       (k.startswith("CARGO_TARGET_") and k.endswith("_RUSTFLAGS")))
    return dict(cpu=cpu, logical_cpus=os.cpu_count(), os=platform.platform(), rustc=execute(["rustc", "-V"]),
                profile="bench", backend="app: glow (headless)",
                overrides=hashlib.sha256(json.dumps(overrides).encode()).hexdigest()[:16])


def measure(job, exe, directory):
    with tempfile.TemporaryDirectory(prefix="probe-", dir=directory) as scratch:
        env = {k: v for k, v in os.environ.items() if not k.upper().startswith("SC_")}
        env.update(TEMP=scratch, TMP=scratch, LOCALAPPDATA=scratch, SC_PERF_DIR=scratch,
                   SC_PERF_SOURCE_ROWS="256")
        if job.binary == "desktop":
            return {next(iter(job.cases)): desktop.run_window(execute, exe, scratch, env, int(job.args[0]))}
        output = execute([exe, *job.args], env=env, timeout=600)
        return parse(job, output)


def save(path, data):
    path.write_text(json.dumps(data, ensure_ascii=False, allow_nan=False, indent=2) + "\n", encoding="utf-8")


def run(args):
    selected = jobs(args.mode, args.filter)
    cases = [case for job in selected for case in job.cases]
    if args.list:
        for job in selected:
            for case, (label, _) in job.cases.items():
                print(f"{case:44} {label}")
        return
    now = datetime.now(timezone.utc)
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    commit = execute(["git", "rev-parse", "HEAD"])
    result = dict(schema=SCHEMA, mode=args.mode, started=now.isoformat(timespec="seconds"),
                  version=version, commit=commit, dirty=bool(execute(["git", "status", "--porcelain"])),
                  cases=cases, warmups=args.warmups, repeats=args.repeats, environment=environment(),
                  baseline=None, thresholds=LIMITS, warnings=[], rounds=[], metrics=[])
    native = args.mode == "Desktop"
    if native:
        result["environment"].update(backend="Glow · Windows", display=desktop.display_environment())
    # Actual window size and scale are only known once the native process has rendered.
    defer_history = native and args.compare.lower() in ("previous", "previousrelease")
    ref = None if defer_history else baseline(args.compare, HISTORY, result)
    directory = HISTORY / f"{now:%Y%m%dT%H%M%S%fZ}-{commit[:8]}-{args.mode}"
    directory.mkdir(parents=True, exist_ok=False)
    print(f"CELLAN {version} / {args.mode} / {len(cases)} scenarios\n{directory}", flush=True)
    stage = "build"
    try:
        binaries = build(selected)
        for i in range(-args.warmups, args.repeats):
            title = f"warmup {i + args.warmups + 1}" if i < 0 else f"sample {i + 1}/{args.repeats}"
            measured = {}
            for job in selected:
                stage = f"{title} / {next(iter(job.cases))}"
                print(stage, flush=True)
                records = measure(job, binaries[job.binary], directory)
                if native:
                    desktop.check_window(result, records)
                    if defer_history:
                        ref = baseline(args.compare, HISTORY, result)
                        defer_history = False
                measured.update(records)
            if i >= 0:
                result["rounds"].append(measured)
        stage = "report"
        summarize(result, selected, ref)
        (directory / "report.html").write_text(render(result), encoding="utf-8")
        save(directory / "reference.json", compact(result))
        # A result.json is the completion marker for future comparisons.
        staging = directory / "result.tmp"
        save(staging, result)
        staging.replace(directory / "result.json")
    except Exception as exc:
        save(directory / "failure.json", dict(stage=stage, commit=commit, error=str(exc)))
        raise RuntimeError(f"{stage}: {exc}") from exc
    for warning in result["warnings"]:
        print(warning)
    print("Metrics:", dict(Counter(m["status"] for m in result["metrics"])))
    print("Report:", directory / "report.html")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", type=str.capitalize, choices=["Quick", "Standard", "Full", "Desktop"], default="Quick")
    parser.add_argument("--filter", default="")
    parser.add_argument("--compare", default="Reference")
    parser.add_argument("--repeats", type=int, choices=range(1, 51), default=3)
    parser.add_argument("--warmups", type=int, choices=range(11), default=1)
    parser.add_argument("--list", action="store_true")
    try:
        run(parser.parse_args())
    except (ValueError, RuntimeError, OSError, KeyError, TypeError, subprocess.TimeoutExpired) as exc:
        sys.exit(f"Benchmark failed: {exc}")
