//! Pair identical questions only. Never divide a larger suite by a shorter
//! baseline, mix replay with provider traffic, or treat missing usage as zero.
use super::{JsonValue, Question, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
};

type Result<T> = std::result::Result<T, &'static str>;

pub(super) struct Baseline(BTreeMap<&'static str, JsonValue>);

impl Baseline {
    pub(super) fn load(path: &Path, mode: &str, questions: &[Question]) -> Result<Self> {
        const LIMIT: u64 = 4 * 1024 * 1024;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
            .map_err(|_| "could not read baseline file")?;
        if bytes.len() > LIMIT as usize {
            return Err("baseline exceeds 4 MiB");
        }
        let report: JsonValue =
            serde_json::from_slice(&bytes).map_err(|_| "invalid baseline JSON")?;
        Self::parse(&report, mode, questions)
    }

    fn parse(report: &JsonValue, mode: &str, questions: &[Question]) -> Result<Self> {
        let token_source = if mode == "live" {
            "provider_usage_or_null"
        } else {
            "synthetic_usage"
        };
        if report["schema_version"] != 1
            || report["mode"] != mode
            || report["token_source"] != token_source
        {
            return Err("baseline mode, usage source or schema differs");
        }
        let samples = report["samples"]
            .as_array()
            .ok_or("missing baseline samples")?;
        let passed = samples.iter().filter(|s| s["passed"] == true).count();
        if report["cases"] != samples.len()
            || report["passed"] != passed
            || report["failed"] != samples.len() - passed
        {
            return Err("incorrect baseline coverage");
        }
        let mut seen = BTreeSet::new();
        let mut matched = BTreeMap::new();
        for sample in samples {
            let id = sample["case"].as_str().ok_or("missing case identifier")?;
            if id.is_empty()
                || !seen.insert(id)
                || !sample["passed"].is_boolean()
                || !sample["elapsed_ms"].is_u64()
                || !sample["model_calls"].is_u64()
                || !sample
                    .get("tokens")
                    .is_some_and(|t| t.is_null() || t.is_u64())
            {
                return Err("invalid or duplicate baseline sample");
            }
            if let Some(q) = questions.iter().find(|q| q.id() == id) {
                if sample["prompt"] != q.prompt() {
                    return Err("the baseline question has changed");
                }
                matched.insert(q.id(), sample.clone());
            }
        }
        if matched.is_empty() {
            return Err("no comparable baseline questions");
        }
        Ok(Self(matched))
    }

    pub(super) fn compare(&self, samples: &[JsonValue]) -> JsonValue {
        let mut pairs = vec![];
        let mut unpaired = vec![];
        for sample in samples {
            let id = sample["case"].as_str().unwrap();
            if let Some(before) = self.0.get(id) {
                pairs.push((before, sample));
            } else {
                unpaired.push(id);
            }
        }
        let mut rows = vec![];
        for &(old, new) in &pairs {
            let mut row = metrics(&[(old, new)]);
            row["case"] = new["case"].clone();
            row["baseline_passed"] = old["passed"].clone();
            row["current_passed"] = new["passed"].clone();
            rows.push(row);
        }
        json!({"matched_cases":pairs.len(), "new_cases":unpaired,
            "baseline_passed":pairs.iter().filter(|(old,_)|old["passed"]==true).count(),
            "current_passed":pairs.iter().filter(|(_,new)|new["passed"]==true).count(),
            "totals":metrics(&pairs), "samples":rows})
    }
}

fn metrics(pairs: &[(&JsonValue, &JsonValue)]) -> JsonValue {
    let mut out = json!({});
    for metric in [
        "model_calls",
        "tokens",
        "elapsed_ms",
        "approved_scripts",
        "tool_results",
        "request_bytes",
    ] {
        let sum = |current: bool| {
            pairs.iter().try_fold(0u64, |total, &(a, b)| {
                total.checked_add((if current { b } else { a })[metric].as_u64()?)
            })
        };
        let baseline = sum(false);
        let current = sum(true);
        let delta = baseline
            .zip(current)
            .and_then(|(a, b)| i64::try_from(i128::from(b) - i128::from(a)).ok());
        let change_pct = baseline
            .filter(|&a| a > 0)
            .zip(delta)
            .map(|(a, d)| (10000.0 * d as f64 / a as f64).round() / 100.0);
        out[metric] =
            json!({"baseline":baseline,"current":current,"delta":delta,"change_pct":change_pct});
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::Suite;
    use super::*;

    #[test]
    fn model_eval_comparison_rejects_mixed_modes_changed_prompts_and_partial_usage() {
        let questions = Suite::All.questions();
        let samples: Vec<_> = questions.iter().map(|q|json!({
            "case":q.id(),"prompt":q.prompt(),"passed":true,"tokens":100,"model_calls":2,"elapsed_ms":35
        })).collect();
        let mut report = json!({"schema_version":1,"mode":"live","token_source":"provider_usage_or_null",
            "cases":2,"passed":2,"failed":0,"samples":[samples[1],samples[0]]});
        assert!(Baseline::parse(&report, "loopback_replay", &questions).is_err());
        assert!(Baseline::parse(&report, "live", &Suite::Extended.questions()).is_err());
        report["samples"][0]["tokens"] = JsonValue::Null;
        report["samples"][1]["model_calls"] = json!(6);
        let result = Baseline::parse(&report, "live", &questions)
            .unwrap()
            .compare(&samples);
        assert_eq!(result["matched_cases"], 2);
        assert_eq!(
            result["new_cases"].as_array().unwrap().len(),
            questions.len() - 2
        );
        assert_eq!(result["totals"]["model_calls"]["delta"], -4);
        assert_eq!(result["totals"]["model_calls"]["change_pct"], -50.);
        assert_eq!(result["samples"][0]["model_calls"]["baseline"], 6);
        assert_eq!(result["totals"]["tokens"]["current"], 200);
        assert!(result["totals"]["tokens"]["delta"].is_null());
        assert!(result["totals"]["tokens"]["change_pct"].is_null());
        report["samples"][0]["prompt"] = json!("changed");
        assert!(Baseline::parse(&report, "live", &questions).is_err());
        report["samples"][0] = samples[0].clone();
        assert!(Baseline::parse(&report, "live", &questions).is_err());
    }
}
