//! Bounded recovery for a failed business operation. Only the host can trigger
//! it. Normal approvals still apply to every corrected tool call.
use serde_json::{Value, json};

#[derive(Default)]
pub(crate) struct Recovery {
    pending: [Option<Advice>; 2],
    reminded: bool,
}

struct Advice {
    action: &'static str,
    hint: &'static str,
    source: Option<u64>,
    retry: bool,
}

impl Advice {
    fn from_check(check: &Value, effects: bool) -> Self {
        let (action, hint, retry) = if effects {
            (
                "inspect_and_repair_missing_only",
                "已有写入或交付。保留现有文件，先查回执，只修复遗漏项，不能整段重放。",
                false,
            )
        } else {
            match check["repair"].as_str() {
                Some("select_sheets") => (
                    "select_sheets",
                    "只读检查该文件的 sheets，再按用户指定的表名传 sheet。目标不明确时请用户确认。",
                    true,
                ),
                Some("remap_fields") => (
                    "remap_fields",
                    "用 analyze_tables 查看出错来源的表头与列号。仅按明确规则修正 header_row、columns 或业务列，保留其他来源的映射。",
                    true,
                ),
                Some("recheck_sources") => (
                    "recheck_sources",
                    "用 list_files_page 复查来源清单，排除重复区域并补齐漏项，不扩大授权范围。",
                    true,
                ),
                Some("check_mode") => (
                    "check_mode",
                    "按任务清单纠正 mode，不能自行放宽核销条件。",
                    true,
                ),
                Some("new_output_name") => (
                    "new_output_name",
                    "目标已存在，先确认新文件名，不得覆盖已有文件。",
                    false,
                ),
                Some("check_basis") => (
                    "check_basis",
                    "核对税额、币种、收付方向及退款冲销依据。口径不明确时先确认，不得通过改列名或改符号绕过核验。",
                    false,
                ),
                Some("refresh_values") => (
                    "refresh_values",
                    "须重算或取得已核实的值，不能使用未确认的公式缓存。",
                    false,
                ),
                Some("partition_keys") => (
                    "partition_keys",
                    "先核对全量统计。按完整业务键拆分，禁止截断明细或将同键交给不同任务。",
                    false,
                ),
                Some("keep_delivery") => (
                    "keep_delivery",
                    "报告已交付，禁止更名重做。先核实原回执。",
                    false,
                ),
                Some("confirm_access" | "stop") => {
                    ("stop", "已取消或缺少授权，停止该步骤。", false)
                }
                _ => (
                    "inspect_failure",
                    "核对具体失败原因，先说明缺口，不能假定操作成功。",
                    false,
                ),
            }
        };
        Self {
            action,
            hint,
            retry,
            source: check["source_index"].as_u64(),
        }
    }
    fn json(&self) -> Value {
        json!({"action":self.action,"source_index":self.source,"hint":self.hint,
            "replay_entire_batch":false,"requires_corrected_plan":self.retry})
    }
}

impl Recovery {
    pub(crate) fn observe(&mut self, r: &mut Value) -> bool {
        let effects = r["mutated_workbook"] == true
            || r["exported_files"]
                .as_array()
                .is_some_and(|f| !f.is_empty())
            || r["stats"]["files_exported"].as_u64().unwrap_or_default() > 0;
        let mut stop = false;
        for (i, key) in ["ledger_check", "combine_check"].into_iter().enumerate() {
            let Some(check) = r.get(key) else { continue };
            if check["failed"] == true || r["ok"] != true {
                let a = Advice::from_check(check, effects || check["report_created"] == true);
                r["recovery"] = a.json();
                self.pending[i] = Some(a);
                stop = true;
            } else if check["complete"] == true
                && check["stale"] == false
                && check["multiple"] == false
            {
                self.pending[i] = None;
            }
        }
        stop
    }
    pub(crate) fn context(&self) -> Option<Value> {
        self.pending.iter().flatten().next().map(Advice::json)
    }
    pub(crate) fn hint(&self) -> Option<&'static str> {
        self.pending.iter().flatten().next().map(|a| a.hint)
    }
    pub(crate) fn reminder(&mut self, answer: &str) -> Option<&'static str> {
        if self.reminded
            || ![
                "已完成",
                "已处理",
                "处理完成",
                "全部完成",
                "已生成",
                "已核平",
                "已导出",
                "已合并",
                "已核对",
                "已成功",
                "completed",
                "successfully",
            ]
            .iter()
            .any(|t| answer.contains(t))
            || [
                "无法",
                "失败",
                "未完成",
                "尚未",
                "请确认",
                "请提供",
                "需要确认",
                "不能",
            ]
            .iter()
            .any(|t| answer.contains(t))
        {
            return None;
        }
        let a = self.pending.iter().flatten().next()?;
        if !a.retry {
            return None;
        }
        self.reminded = true;
        Some(a.hint)
    }
}
