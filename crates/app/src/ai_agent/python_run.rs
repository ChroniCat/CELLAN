//! Per-turn Python data dependencies, on-demand snapshots and durable file receipts.
use super::*;
use crate::ai_sandbox::{CreatedOutputFile, host_ops::WorkbookBridge};
use sheetcore::Workbook;
use std::path::{Path, PathBuf};

pub(super) type SnapshotRequest = mpsc::Sender<Box<Workbook>>;

pub(super) struct PythonSnapshot {
    pub(super) revision: (u64, u64, u64),
    pub(super) calculated: bool,
    pub(super) wb: Box<Workbook>,
}

pub(crate) struct PythonExports {
    pub(super) index: usize,
    pub(super) rx: mpsc::Receiver<(PathBuf, CreatedOutputFile)>,
}

#[derive(Default)]
pub(crate) struct PythonReport {
    reads: Vec<(usize, Rect, u64)>,
    tabs: bool,
    files: Vec<CreatedOutputFile>,
    file_check: Option<JsonValue>,
    business_check: Option<JsonValue>,
    jobs: [Option<JsonValue>; 2],
    deliveries: Vec<u64>,
    files_read: usize,
    root: Option<PathBuf>,
    warning: Option<&'static str>,
}

impl PythonReport {
    pub(crate) fn capture(bridge: &WorkbookBridge) -> Self {
        Self {
            reads: bridge.range_reads().collect(),
            tabs: bridge.read_tabs(),
            files: bridge.exported_files().to_vec(),
            file_check: bridge.file_verification(),
            business_check: bridge.business_receipt(),
            jobs: bridge.job_receipts(),
            deliveries: bridge.delivered_jobs(),
            files_read: bridge.successful_file_reads(),
            root: bridge.output_root().map(Path::to_owned),
            warning: bridge.list_files_warning(),
        }
    }

    pub(super) fn files_mismatch(&self) -> bool {
        self.file_check
            .as_ref()
            .is_some_and(|v| v["matched"] == false)
    }

    pub(crate) fn annotate(
        self,
        ai: &mut AiState,
        wb: &Workbook,
        label: &mut String,
        result: &mut JsonValue,
    ) {
        if let Some(turn) = ai.active_round.as_mut() {
            let failed = result["ok"] != true || self.jobs.iter().flatten().any(|r| r["failed"] == true);
            let plan = &turn.execution.business_plan;
            turn.execution.job_policy.observe(&self.deliveries, failed, plan.needs_ledger() || plan.needs_combine());
        }
        if self.files_read != 0 && result["stats"].is_object() {
            result["stats"]["files_read"] = json!(self.files_read);
        }
        if let Some(check) = self.business_check {
            label.push_str(&format!("（表格分析 {} 次，逐笔核对 {} 次，异常 {} 项，待确认 {} 次）",
                check["calls"], check["compared"], check["issues"], check["needs_review"]));
            if check["stale"] == true {
                label.push_str("（核对后已修改工作簿，需重算复核）");
                // Keep the Python expression's value intact. Its results describe
                // an earlier snapshot, including when nested in a list.
                result["business_hint"] = json!("核对后工作簿有修改，原结论只适用于写入前，请重算后重新核对");
            }
            result["business_check"] = check;
        }
        for ((key, job), check) in [("ledger_check", "核销"), ("combine_check", "汇总")]
            .into_iter()
            .zip(self.jobs)
        {
            let Some(check) = check else { continue };
            label.push_str(&format!(
                "（{job}来源 {} 份，明细 {} 行，待复核 {} 项）",
                check["sources"], check["rows"], check["issues"]
            ));
            if check["failed"] == true {
                label.push_str("（任务未完成）");
            }
            if check["stale"] == true {
                label.push_str("（来源已修改，需复核）");
            }
            if check["report_verified"] == true {
                label.push_str("（已重开核对报告）");
            }
            result[key] = check;
        }
        if let Some(warning) = self.warning {
            result["warnings"] = json!([warning]);
            label.push_str("（目录列表已截断，请继续分页）");
        }
        if (result["ok"] == true || result["error_code"] == "file_mismatch")
            && let Some(check) = self.file_check
        {
            if check["matched"] == false {
                label.push_str("（文件核对有差异）");
            }
            result["file_check"] = check;
        }
        if result["ok"] != true {
            if !self.files.is_empty() {
                ai.record_python_exports(self.root.as_deref(), &self.files);
                result["exported_files"] = json!(self.files);
                label.push_str(&format!("（已导出 {} 个文件）", self.files.len()));
            }
            return;
        }
        // Resolve newly created tabs only after the patch has assigned their live IDs.
        if let Some(turn) = ai.active_round.as_mut() {
            if self.tabs {
                turn.python_tabs = Some(
                    wb.sheets
                        .iter()
                        .map(|s| (s.identity, s.name.clone()))
                        .collect(),
                );
            }
            let mut seen: HashSet<_> = turn
                .python_reads
                .iter()
                .map(|f| (f.sheet, f.target.clone()))
                .collect();
            for (index, rect, hash) in self.reads {
                let Some(sh) = wb.sheets.get(index) else {
                    continue;
                };
                let target = FootprintTarget::Rect(rect);
                if seen.insert((sh.identity, target.clone())) {
                    turn.python_reads.push(Footprint {
                        sheet: sh.identity,
                        target,
                        values: true,
                        hash: Some(hash),
                        snap: Default::default(),
                    });
                }
            }
        }
    }
}

impl PythonSnapshot {
    pub(super) fn matches(
        &self,
        revision: (u64, u64, u64),
        calculated: bool,
        wb: &Workbook,
        live: &Workbook,
    ) -> bool {
        self.revision == revision
            && self.calculated == calculated
            && self.wb.coord_epoch() == wb.coord_epoch()
            && self.wb.path == wb.path
            && self.wb.decrypted == live.decrypted
            && self.wb.sheets.iter().zip(&live.sheets).all(|(a, b)| {
                a.identity == b.identity
                    && a.freeze == b.freeze
                    && a.rows.revision() == b.rows.revision()
                    && a.cols.revision() == b.cols.revision()
            })
            && self.wb.sheets.len() == wb.sheets.len()
            && self.wb.sheets.iter().zip(&wb.sheets).all(|(a, b)| {
                a.identity == b.identity
                    && a.name == b.name
                    && a.cell_version() == b.cell_version()
                    && a.display_style_revision() == b.display_style_revision()
            })
    }
}

impl AiState {
    pub(super) fn record_python_exports(
        &mut self,
        root: Option<&Path>,
        files: &[CreatedOutputFile],
    ) {
        let (Some(root), Some(last)) = (root, self.messages.last_mut()) else {
            return;
        };
        Self::append_python_exports(last, root, files);
    }

    fn append_python_exports(last: &mut AiMessage, root: &Path, files: &[CreatedOutputFile]) {
        for file in files {
            let host_path = root.join(&file.relative_path);
            if last
                .exported_files
                .iter()
                .any(|other| other.host_path == host_path)
            {
                continue;
            }
            last.exported_files.push(AiExportedFile {
                host_path,
                display_name: file
                    .relative_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&file.relative_path)
                    .to_owned(),
                virtual_path: file.virtual_path.clone(),
                bytes_written: file.bytes_written,
            });
        }
    }

    pub(super) fn record_live_python_exports(&mut self) {
        let messages = &mut self.messages;
        self.pending_python_exports.retain(|pending| {
            let Some(message) = messages.get_mut(pending.index) else {
                return false;
            };
            loop {
                match pending.rx.try_recv() {
                    Ok((root, file)) => Self::append_python_exports(message, &root, &[file]),
                    Err(TryRecvError::Empty) => return true,
                    Err(TryRecvError::Disconnected) => return false,
                }
            }
        });
    }
}

#[cfg(test)]
#[path = "python_run_tests.rs"]
mod tests;
