//! Turn-local progress survives prompt compaction and transport retries. Only the
//! authoritative tool completion path advances a batch, never a preview or enqueue.
use super::*;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Execution {
    pub(super) recovery: business::repair::Recovery,
    pub(super) job_policy: crate::ai_sandbox::host_ops::JobPolicy,
    pub(super) business_plan: business::plan::Plan,
    pub(super) attachment_job: Option<business::plan::Job>,
    // Each group stores a contiguous, confirmed prefix. No need to retain Python
    // sources, entire file lists or a record per row for a long-running job.
    groups: BTreeMap<String, (u64, u64)>,
    blocked_groups: BTreeSet<String>,
    mounts: Option<Vec<std::path::PathBuf>>,
    pub(super) refreshed_system: Option<String>,
    // A previous snippet can rebind a host name. Defer those calls to the
    // actual REPL instead of applying a stale host signature.
    pub(super) shadowed: BTreeSet<String>,
    recent: VecDeque<JsonValue>,
    mismatch_count: usize,
    stale_checks: HashSet<u64>,
    completed: usize,
    failed: usize,
    exported: usize,
    writes: usize,
    python_used: bool,
    verify_mismatch: HashSet<u64>,
    file_mismatch: bool,
    business_review: bool,
    schedule_interrupted: bool,
    reminded: bool,
    pub(super) time: Timing,
}

#[derive(Default)]
pub(super) struct Timing {
    model_start: Option<Instant>,
    requests: usize,
    calc_start: Option<Instant>,
    model: Duration,
    pub(super) preflight: Duration,
    python: Duration,
    host: Duration,
    pub(super) commit: Duration,
    pub(super) recalc: Duration,
}

impl Timing {
    pub(super) fn start_model(&mut self) {
        self.requests += 1;
        self.model_start = Some(Instant::now());
    }
    pub(super) fn end_model(&mut self) {
        if let Some(t) = self.model_start.take() {
            self.model += t.elapsed();
        }
    }
    pub(super) fn start_calc(&mut self) {
        self.calc_start.get_or_insert_with(Instant::now);
    }
    pub(super) fn end_calc(&mut self) {
        if let Some(t) = self.calc_start.take() {
            self.recalc += t.elapsed();
        }
    }
    // Parent wall time includes worker IPC and OS calls. Host calls are a subset.
    pub(super) fn sandbox(&mut self, elapsed: u64, host: u64) {
        self.python += Duration::from_millis(elapsed.saturating_sub(host));
        self.host += Duration::from_millis(host.min(elapsed));
    }
    pub(super) fn as_json(&self) -> JsonValue {
        json!({"model_wait":self.model.as_millis(),"python":self.python.as_millis(),
            "host":self.host.as_millis(),"commit":self.commit.as_millis(),
            "recalc":self.recalc.as_millis(),"preflight":self.preflight.as_millis()})
    }
    fn summary(&self) -> String {
        format!(
            "模型等待 {} ms（{} 次请求），Python {} ms，宿主 {} ms，提交 {} ms，重算 {} ms",
            self.model.as_millis(),
            self.requests,
            self.python.as_millis(),
            self.host.as_millis(),
            self.commit.as_millis(),
            self.recalc.as_millis()
        )
    }
}

impl Execution {
    pub(super) fn accepts_mounts(&self, paths: &[std::path::PathBuf], batched: bool) -> bool {
        // Appending an input preserves existing virtual names for ordinary scripts.
        // A batch always requires the original source set, including its order.
        self.mounts
            .as_deref()
            .is_none_or(|old| old == paths || (!batched && paths.starts_with(old)))
    }

    pub(super) fn set_mounts(&mut self, paths: &[std::path::PathBuf]) -> bool {
        if self.mounts.as_deref() == Some(paths) {
            return false;
        }
        let changed = self.mounts.replace(paths.to_vec()).is_some();
        if changed {
            self.business_plan.invalidate();
            self.blocked_groups.extend(self.groups.keys().cloned());
        }
        changed
    }

    pub(super) fn blocked(&self, args: &JsonValue) -> bool {
        args["batch_id"]
            .as_str()
            .is_some_and(|id| self.blocked_groups.contains(id))
    }

    pub(super) fn preflight(&mut self, args: &JsonValue) -> Result<(), &'static str> {
        if ["batch_id", "batch_index", "batch_count"]
            .iter()
            .all(|k| args.get(k).is_none())
        {
            return Ok(());
        }
        let (Some(id), Some(index), Some(total)) = (
            args["batch_id"].as_str(),
            args["batch_index"].as_u64(),
            args["batch_count"].as_u64(),
        ) else {
            return Err("分批时须同时提供 batch_id、batch_index 和 batch_count");
        };
        if id.is_empty()
            || id.len() > 40
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            || !(1..=5000).contains(&total)
            || !(1..=total).contains(&index)
        {
            return Err(
                "批次标识限 1 至 40 个英文字母、数字、下划线或短横线，批次序号从 1 开始且总数最多 5000",
            );
        }
        if self.blocked(args) {
            return Err(
                "附件已变化，不能沿用旧批组。请先重新核对来源与已完成范围，再为剩余项使用新批组",
            );
        }
        let (done, planned) = self.groups.get(id).copied().unwrap_or_default();
        if index <= done {
            return Err("该批已经完成，请勿重复执行");
        }
        if index != done + 1 {
            return Err("前面的批次尚未完成，请从 next_batch 继续");
        }
        if done > 0 && (planned == done || total < planned) {
            return Err("不能重开已完成的批组或减少已确认的计划总数");
        }
        if planned == 0 && self.groups.len() >= 32 {
            return Err("本任务已有 32 个批组，请先完成已有计划");
        }
        self.groups.insert(id.to_owned(), (done, total));
        Ok(())
    }

    pub(super) fn note_result(
        &mut self,
        call: &ToolCallSpec,
        sheet: Option<u64>,
        label: &mut String,
        result: &mut JsonValue,
    ) {
        let ok = result["ok"] == true && result.get("error").is_none();
        // A schedule returns the last slice. It cannot prove the entire job.
        if result["schedule"].is_object() {
            for key in ["ledger_check", "combine_check"] {
                if result[key].is_object() {
                    result[key]["multiple"] = json!(true);
                }
            }
        }
        self.business_plan.observe(&call.name, result);
        if ok && call.name == "verify_workbook_result" {
            let key = Self::check_key(sheet, &call.arguments);
            self.stale_checks.remove(&key);
            if result["matched"] == false {
                self.verify_mismatch.insert(key);
            } else {
                self.verify_mismatch.remove(&key);
            }
        }
        if call.name != "run_python" {
            return;
        }
        self.python_used = true;
        for key in ["ledger_check", "combine_check"] {
            if let Some(check) = result.get(key) {
                self.business_review |= check["issues"].as_u64().unwrap_or(0) > 0
                    || check["stale"] == true || check["multiple"] == true;
            }
        }
        if let Some(check) = result.get("business_check") {
            self.business_review |= ["issues","needs_review"].iter()
                .any(|&k| check[k].as_u64().unwrap_or(0)>0);
        }
        if result["schedule"]["check_partial_effects"] == true {
            self.schedule_interrupted = true;
        }
        if ok && result["file_check"]["matched"] == false {
            self.file_mismatch = true;
            self.mismatch_count += 1;
            result["recovery"] =
                json!({"action":"inspect_and_repair_missing_only","replay_entire_batch":false});
        }
        self.note_batch(call, label, result, ok);
    }

    pub(super) fn note_batch(
        &mut self,
        call: &ToolCallSpec,
        label: &mut String,
        result: &mut JsonValue,
        ok: bool,
    ) {
        if let Some(id) = call.arguments["batch_id"].as_str()
            && let Some((done, total)) = self.groups.get_mut(id)
            && let Some(index) = call.arguments["batch_index"].as_u64()
        {
            if ok && index == *done + 1 {
                *done = index;
                self.reminded = false;
            }
            result["batch"] = json!({"id":id,"index":index,"completed":*done,"total":*total,
                "next_batch":(*done < *total).then_some(*done + 1)});
            *label = format!("[{id} {index}/{total}] {label}");
        }
    }

    pub(super) fn note_observation(
        &mut self,
        tool: &str,
        result: &mut JsonValue,
        failed: bool,
        exports: usize,
        writes: usize,
    ) {
        self.exported = exports;
        self.writes = writes;
        if failed {
            // Failures before Python starts or in sibling tools have no PythonReport.
            if self.business_plan.needs_ledger() || self.business_plan.needs_combine() {
                self.job_policy.observe(&[], true, true);
            }
            self.failed += 1;
        } else {
            self.completed += 1;
            // Never promote model text, script values or local paths into the system prompt.
            let mut receipt =
                json!({"step":self.completed,"undo_entries":writes,"files_created":exports});
            if !tool.is_empty()
                && tool.len() <= 64
                && tool.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            {
                receipt["tool"] = json!(tool);
            }
            if tool == "run_python"
                && let Some(batch) = result.get("batch")
            {
                receipt["batch"] = batch.clone();
            }
            if let Some(matched) = result["file_check"]["matched"]
                .as_bool()
                .or_else(|| result["matched"].as_bool())
            {
                receipt["matched"] = json!(matched);
            }
            if let Some(check) = result.get("business_check") {
                receipt["business_check"] = check.clone();
            }
            if let Some(summary) = result.get("schedule") {
                receipt["schedule"] = json!({"completed":summary["completed"].as_u64(),"total":summary["total"].as_u64()});
            }
            if let Some(compared) = result["compared"].as_bool() {
                receipt["compared"] = json!(compared);
            }
            if let Some(mutated) = result["mutated_workbook"].as_bool() {
                receipt["mutated_workbook"] = json!(mutated);
            }
            if self.recent.len() == 6 {
                self.recent.pop_front();
            }
            self.recent.push_back(receipt);
        }
        if !result.is_object() {
            return;
        }
        if failed {
            let code = result["error_code"].as_str().unwrap_or("tool_failed");
            let action = match code {
                "image_limit" => "replan_smaller_batches",
                "file_mismatch" => "correct_files_and_retry_batch",
                "source_changed" => "recheck_inputs_before_resuming",
                "batch_order" => "resume_next_batch",
                "timeout" | "memory_limit" | "worker_lost" => "reinitialize_and_reduce_work",
                "commit_rejected" | "room_rejected" => "inspect_workbook_before_retry",
                "python_preflight" | "script_error" | "invalid_arguments" => {
                    "correct_arguments_or_script"
                }
                _ => "inspect_error_before_retry",
            };
            let code = code.to_owned();
            result["error_code"] = json!(code);
            if !result["recovery"].is_object() {
                result["recovery"] = json!({"action":action});
            }
            let recovery = &mut result["recovery"];
            recovery["completed_steps"] = json!(self.completed);
            recovery["undo_entries"] = json!(writes);
            recovery["files_created"] = json!(exports);
            recovery["preserve_existing_exports"] = json!(exports > 0);
            if result["schedule"]["check_partial_effects"] == true {
                result["recovery"]["action"] = json!("inspect_and_repair_missing_only");
                result["recovery"]["replay_entire_batch"] = json!(false);
            }
        }
        if self.python_used || failed {
            result["timing_ms"] = self.time.as_json();
        }
    }

    fn pending(&self, blocked: bool) -> bool {
        self.groups
            .iter()
            .any(|(id, (done, total))| done < total && self.blocked_groups.contains(id) == blocked)
    }
    pub(super) fn needs_reminder(&mut self) -> bool {
        if self.reminded || !self.pending(false) {
            return false;
        }
        self.reminded = true;
        true
    }

    pub(super) fn completion_note(&self) -> Option<String> {
        let mut warnings = Vec::new();
        if let Some(hint) = self.recovery.hint() { warnings.push(hint); }
        if self.schedule_interrupted {
            warnings.push("连续计划中断，请先核对已提交内容及遗漏项");
        }
        if self.pending(true) {
            warnings.push("附件变更后原批组已暂停，请核对补做范围");
        }
        if self.pending(false) {
            warnings.push("分批任务尚未全部完成");
        }
        if !self.verify_mismatch.is_empty() {
            warnings.push("工作簿核对仍有未解决的差异");
        }
        if !self.stale_checks.is_empty() {
            warnings.push("核对后数据或表结构已变化，结果需复核");
        }
        if self.business_review {
            warnings.push("表格分析曾发现差异或未确认项，请按原始行号和字段核实");
        }
        if self.file_mismatch {
            warnings.push("文件核对曾发现差异，请核实遗漏项");
        }
        let existing = (!warnings.is_empty()).then(|| format!("程序核对提示：{}。", warnings.join("，")));
        match (existing, self.business_plan.completion_note()) {
            (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
            (a, b) => a.or(b),
        }
    }

    fn check_key(sheet: Option<u64>, args: &JsonValue) -> u64 {
        // Renaming a tab must not orphan unresolved checks or transfer them to
        // another tab which later takes its old name.
        let mut key = args.clone();
        key["sheet"] = json!(sheet);
        let mut h = DefaultHasher::new();
        key.hash(&mut h);
        h.finish()
    }

    pub(super) fn check_changed(&mut self, read: &ReadObservation) {
        if read.call.name == "verify_workbook_result" {
            self.stale_checks
                .insert(Self::check_key(read.sheet, &read.call.arguments));
        }
    }

    pub(super) fn session(&self, warm: bool) -> &'static str {
        if warm {
            "warm"
        } else if self.python_used {
            "reset"
        } else {
            "not_started"
        }
    }

    pub(super) fn context(&self, warm: bool) -> Option<JsonValue> {
        if self.completed + self.failed == 0 && self.groups.is_empty() {
            return None;
        }
        let groups: Vec<_> = self
            .groups
            .iter()
            .map(|(id, &(done, total))| {
                let blocked = self.blocked_groups.contains(id);
                json!({"id":id, "completed":done, "total":total,"source_changed":blocked,
                "next_batch":(!blocked && done < total).then_some(done+1)})
            })
            .collect();
        Some(
            json!({"completed_steps":self.completed,"failed_attempts":self.failed,
            "undo_entries":self.writes,"files_created":self.exported,"batches":groups,
            "python_session":self.session(warm),
            "business_repair":self.recovery.context(),
            "recent_steps":self.recent, "verification_mismatch":!self.verify_mismatch.is_empty(),
            "verification_stale":!self.stale_checks.is_empty(),"business_review":self.business_review,"file_discrepancies":self.mismatch_count}),
        )
    }

    pub(super) fn finish_log(&mut self, message: &mut AiMessage) {
        self.time.end_model();
        self.time.end_calc();
        if let Some(last) = message.tool_logs.last_mut() {
            last.push_str(&format!(" · {}", self.time.summary()));
            if !self.time.preflight.is_zero() {
                last.push_str(&format!(
                    " · Monty {} · 脚本预检 {} ms",
                    crate::ai_sandbox::runtime::VERSION,
                    self.time.preflight.as_millis()
                ));
            }
        }
    }
}

pub(super) fn sandbox_error_code(error: &crate::ai_sandbox::SandboxError) -> &'static str {
    use crate::ai_sandbox::SandboxError::*;
    match error {
        Timeout { .. } => "timeout",
        MemoryLimitExceeded { .. } => "memory_limit",
        WorkerFailed { .. } => "worker_lost",
        InvalidConfig(_) => "invalid_arguments",
        Cancelled => "cancelled",
        ScriptError { message, .. }
            if message.contains("IMAGE_COUNT_LIMIT") || message.contains("IMAGE_BYTES_LIMIT") =>
        {
            "image_limit"
        }
        ScriptError { .. } => "script_error",
    }
}

pub(super) fn compact_file_check(check: &JsonValue) -> JsonValue {
    let mut summary = json!({"matched":check["matched"],"stale":check["stale"]});
    for kind in ["images", "reads"] {
        if let Some(report) = check.get(kind).filter(|v| v.is_object()) {
            for key in [
                "matched",
                "stale",
                "expected_count",
                "actual_count",
                "missing_count",
                "extra_count",
            ] {
                if let Some(value) = report.get(key) {
                    summary[kind][key] = value.clone();
                }
            }
        }
    }
    summary
}
