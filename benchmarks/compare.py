"""Advisory median comparisons. Reference files contain no raw paths or host names."""
import json
import re
import statistics
import tomllib
from pathlib import Path

from scenarios import valid_number

HERE = Path(__file__).resolve().parent
SCHEMA = 1
LIMITS = tomllib.loads((HERE / "thresholds.toml").read_text(encoding="utf-8"))


def classify(value, base, unit):
    if base is None:
        return "new", None
    floor = LIMITS["floor_ms" if unit == "ms" else "floor_mib"]
    if base == 0:
        return ("stable" if value <= floor else "incomparable"), None
    pct = (value - base) / base * 100
    if abs(value - base) <= floor or abs(pct) <= LIMITS["notice_pct"]:
        status = "stable"
    elif pct < 0:
        status = "improved"
    elif pct > LIMITS["severe_pct"]:
        status = "severe"
    elif pct > LIMITS["warning_pct"]:
        status = "warning"
    else:
        status = "notice"
    return status, pct


def noisy(metric):
    samples = metric["samples"]
    floor = LIMITS["floor_ms" if metric["unit"] == "ms" else "floor_mib"]
    return (max(samples) - min(samples) > max(2 * floor, metric["median"] * LIMITS["spread_pct"] / 100))


def compact(result):
    ref = {k: result[k] for k in ("schema", "version", "commit", "dirty", "started", "mode",
                                   "environment", "warmups", "repeats")}
    ref["values"] = {f"{m['scenario']}.{m['metric']}": m["median"] for m in result["metrics"]}
    ref["noisy"] = [f"{m['scenario']}.{m['metric']}" for m in result["metrics"] if noisy(m)]
    return ref


def validate(ref, path):
    if not isinstance(ref, dict) or ref.get("schema") != SCHEMA:
        raise ValueError(f"Unsupported benchmark schema in {path}")
    if (not isinstance(ref.get("version"), str) or not re.fullmatch(r"\d+\.\d+\.\d+", ref["version"])
            or not isinstance(ref.get("commit"), str) or not re.fullmatch(r"[0-9a-f]{40}", ref["commit"])
            or type(ref.get("dirty")) is not bool or not isinstance(ref.get("started"), str)
            or type(ref.get("repeats")) is not int or ref["repeats"] < 1
            or type(ref.get("warmups")) is not int or ref["warmups"] < 0):
        raise ValueError(f"Invalid baseline metadata in {path}")
    if "metrics" in ref:
        ref = compact(ref)
    values = ref.get("values")
    if (not isinstance(values, dict) or not values
            or not all(valid_number(v) and (v > 0 or not k.endswith("_mb")) for k, v in values.items())
            or not isinstance(ref.get("noisy", []), list)
            or not all(isinstance(k, str) and k in values for k in ref.get("noisy", []))
            or not isinstance(ref.get("environment"), dict)):
        raise ValueError(f"Invalid baseline in {path}")
    return ref


def load_reference(path):
    return validate(json.loads(path.read_text(encoding="utf-8-sig")), path)


def baseline(choice, history, current):
    key = choice.lower()
    if key == "none":
        return None
    if key == "reference":
        name = "desktop.json" if current and current["mode"] == "Desktop" else "reference.json"
        return load_reference(HERE / "baselines" / name)
    if key not in ("previous", "previousrelease"):
        return load_reference(Path(choice))
    # Only completed runs with exactly the same case selection qualify.
    best = None
    for path in sorted(history.glob("*/result.json"), reverse=True):
        try:
            run = json.loads(path.read_text(encoding="utf-8"))
            ref = validate(run, path)
        except (ValueError, OSError, KeyError, TypeError, OverflowError, AttributeError):
            current["warnings"].append(f"已跳过无效的历史结果 {path.parent.name}。")
            continue
        if (run.get("cases") != current["cases"] or ref["environment"] != current["environment"]
                or ref["warmups"] != current["warmups"] or ref["repeats"] != current["repeats"]):
            continue
        if key == "previous":
            return ref
        version = tuple(map(int, ref["version"].split(".")))
        if ref["dirty"] or version >= tuple(map(int, current["version"].split("."))):
            continue
        if best is None or version > best[0]:
            best = (version, ref)
    if best:
        return best[1]
    raise ValueError(f"No matching {choice} run in {history}. Supply a JSON file or use -Compare None.")


def summarize(result, selected, ref):
    warnings = result["warnings"]
    values = {}
    incompatible = False
    if ref:
        result["baseline"] = {k: ref[k] for k in ("commit", "version", "dirty", "started", "repeats", "warmups")}
        values = ref["values"]
        incompatible = result["environment"] != ref["environment"]
        if incompatible:
            warnings.append("环境与基线不一致，本次仅保留读数，不判定退化。")
        if (ref["warmups"], ref["repeats"]) != (result["warmups"], result["repeats"]):
            incompatible = True
            warnings.append("预热或采样轮数与基线不同，本次不评级。")
    if result["repeats"] < 3:
        incompatible = True
        warnings.append("采样不足三轮，仅适合检查运行流程。")
    noisy_reference = set(ref.get("noisy", ())) if ref else set()
    noisy_count = 0
    for job in selected:
        for key, (label, fields) in job.cases.items():
            for field in fields.split():
                samples = [r[key][field] for r in result["rounds"]]
                median = statistics.median(samples)
                unit = "MiB" if field.endswith("_mb") else "ms"
                name = f"{key}.{field}"
                base = values.get(name)
                metric = dict(scenario=key, label=label, metric=field, unit=unit,
                              samples=samples, median=median, reference=base)
                status, pct = classify(median, base, unit)
                if noisy(metric) or name in noisy_reference:
                    noisy_count += 1
                    status, pct = "noisy", None
                elif incompatible and base is not None:
                    status, pct = "incomparable", None
                result["metrics"].append(dict(metric, status=status, change_pct=pct))
    if noisy_count:
        warnings.append(f"{noisy_count} 项指标在本次或基线采样中波动较大，标为需复测，未参与评级。")
    if ref and not any(m["reference"] is not None for m in result["metrics"]):
        warnings.append("本次场景与基线没有共同指标。")
