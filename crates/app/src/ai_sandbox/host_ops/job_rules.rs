//! Derive repair information and reusable selectors only from actual host calls.
//! No file names, user-defined headers, scripts or workbook data are retained.
use super::*;
use crate::ai_agent::business::plan::Requirements;
use crate::ai_runtime::traits::ReportHistory;
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Clone, Default)]
pub(crate) struct JobPolicy {
    pub(crate) requirements: Requirements,
    pub(super) reuse: reuse::TurnCache,
    #[cfg(test)]
    pub(crate) evaluation_only: bool,
    blocked: ReportHistory,
    // Unverified subsets can be independent selections in later scripts.
    // Only a verified whole-task delivery has identity across bridges.
    local: ReportHistory,
}

impl WorkbookBridge {
    pub(crate) fn with_report_history(mut self, history: ReportHistory) -> Self {
        self.job_policy.blocked = history;
        self
    }
}

// Reserve before opening the output. Any error leaves a retry possible,
// without holding a lock across I/O or sharing the bridge's permissions.
pub(super) struct PendingReport {
    id: u64,
    release_on_failure: Option<ReportHistory>,
}

impl Drop for PendingReport {
    fn drop(&mut self) {
        if let Some(history) = &self.release_on_failure {
            history.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        }
    }
}

impl JobPolicy {
    #[cfg(test)]
    pub(crate) fn for_attempt(&self) -> Self {
        Self {
            requirements: self.requirements,
            reuse: self.reuse.clone(),
            evaluation_only: self.evaluation_only,
            blocked: self.blocked.clone(),
            local: ReportHistory::default(),
        }
    }

    // The evaluator uses the ordinary sandbox. Check actual, evaluated arguments
    // here so variables, aliases and loops cannot expand its approved outputs.
    #[cfg(test)]
    pub(super) fn allows_evaluation_call(&self, req: &HostRequest) -> bool {
        if !self.evaluation_only {
            return true;
        }
        let pos = match req.name.as_str() {
            "list_files" | "list_files_page" | "read_table" | "read_text" | "analyze_tables"
            | "verify_files" => return true,
            "reconcile_ledgers" => 3,
            "combine_tables" => 1,
            _ => return false,
        };
        req.param(pos, "report")
            .is_none_or(|v| v.is_null() || v == "result.xlsx")
    }

    pub(super) fn validate_report(
        &self,
        req: &HostRequest,
        summary: &JsonValue,
        specs: &[JsonValue],
    ) -> Result<PendingReport, HostResponse> {
        self.requirements
            .validate(&req.name, summary)
            .map_err(HostResponse::value_error)?;
        let mut hash = DefaultHasher::new();
        req.name.hash(&mut hash);
        specs.hash(&mut hash);
        let id = hash.finish();
        let whole = summary["coverage_verified"] == true;
        let (history, other) = if whole {
            (&self.blocked, &self.local)
        } else {
            (&self.local, &self.blocked)
        };
        let already_sent = other.lock().unwrap_or_else(|e| e.into_inner()).contains(&id);
        if already_sent || !history.lock().unwrap_or_else(|e| e.into_inner()).insert(id) {
            return Err(HostResponse::value_error(
                "相同业务任务已交付报告，后续脚本失败不能改名重放，请先核查已有交付",
            ));
        }
        Ok(PendingReport {
            id,
            release_on_failure: Some(history.clone()),
        })
    }

    pub(super) fn delivered(&mut self, mut report: PendingReport) {
        report.release_on_failure = None;
    }
}

#[cfg(test)]
mod m5p2a_r;

pub(crate) fn reusable_field_name(name: &str) -> bool {
    matches!(
        name,
        "订单编号"
            | "订单号"
            | "客户名称"
            | "客户编号"
            | "金额"
            | "回款金额"
            | "应收金额"
            | "应付金额"
            | "币种"
            | "日期"
            | "名称"
            | "编号"
            | "数量"
            | "单价"
            | "部门"
            | "供应商"
            | "商品编号"
            | "税额"
            | "含税金额"
            | "未税金额"
    )
}

fn selector(input: &JsonValue, ledger: bool) -> Option<JsonValue> {
    let mut fields = serde_json::Map::new();
    for name in ["header_row", "header_depth"] {
        if let Some(n) = input[name].as_u64() {
            fields.insert(name.into(), json!(n));
        }
    }
    let col = |value: &JsonValue| {
        io_helpers::parse_col_0based(value)
            .ok()
            .map(|n| json!(n + 1))
    };
    if ledger {
        for name in ["key_col", "amount_col", "currency_col", "party_col"] {
            if let Some(n) = col(&input[name]) {
                fields.insert(name.into(), n);
            }
        }
    } else if let Some(map) = input["columns"].as_object() {
        // Unknown target labels are deliberately not saved, even if a script
        // provided them explicitly. A partial map would silently drop columns.
        if map.len() > 12 {
            return None;
        }
        let mut columns = json!({});
        for (name, value) in map {
            if !reusable_field_name(name) {
                return None;
            }
            columns[name] = col(value)?;
        }
        fields.insert("columns".into(), columns);
    }
    Some(JsonValue::Object(fields))
}

fn uniform(spec: &JsonValue, ledger: bool) -> Option<JsonValue> {
    let list = spec
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(spec));
    let first = selector(list.first()?, ledger)?;
    (!first.as_object()?.is_empty()
        && list
            .iter()
            .skip(1)
            .all(|s| selector(s, ledger).as_ref() == Some(&first)))
    .then_some(first)
}

fn repair(exc: HostExcType, msg: &str) -> &'static str {
    let mentions = |s: &str| s.split('|').any(|s| msg.contains(s));
    match exc {
        HostExcType::FileExistsError => "new_output_name",
        HostExcType::PermissionError => "confirm_access",
        HostExcType::FileNotFoundError => "recheck_sources",
        _ if mentions("相同业务任务已交付") => "keep_delivery",
        _ if mentions("取消|拒绝") => "stop",
        _ if mentions("口径|冲销|退款|单位|含税|未税|币种|应付|应收|收付") => {
            "check_basis"
        }
        _ if mentions("缓存|重算|未完整加载") => "refresh_values",
        _ if mentions("多张工作表|指定 sheet") => "select_sheets",
        _ if mentions("超过|上限|超出") => "partition_keys",
        _ if mentions("来源清单|重复或重叠|来源已|挂载|目录|已经变化") => {
            "recheck_sources"
        }
        _ if mentions("表头|字段|列|_col|columns|编号") => "remap_fields",
        _ if mentions("模式|mode|核销方式") => "check_mode",
        _ => "inspect_failure",
    }
}

pub(super) fn annotate(
    req: &HostRequest,
    result: &Result<JsonValue, HostResponse>,
    receipt: &mut JsonValue,
) {
    if let Err(HostResponse::Err { exc_type, message }) = result {
        receipt["repair"] = json!(repair(*exc_type, message));
        if let Some(n) = message
            .strip_prefix("来源 ")
            .and_then(|s| s.split_once('，'))
            .and_then(|(n, _)| n.parse::<u64>().ok())
            .filter(|n| (1..=128).contains(n))
        {
            receipt["source_index"] = json!(n);
        }
        return;
    }
    if result.is_err() {
        return;
    }
    let ledger = req.name == "reconcile_ledgers";
    for (i, key) in (if ledger {
        &["left", "right"][..]
    } else {
        &["sources"][..]
    })
    .iter()
    .enumerate()
    {
        if let Some(cols) = req.param(i, key).and_then(|v| uniform(v, ledger)) {
            receipt["selectors"][*key] = cols;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn business_evaluation_checks_concrete_host_calls_before_execution() {
        let _env = crate::test_env::TestEnv::new("business-eval-scope");
        let policy = JobPolicy {
            evaluation_only: true,
            ..Default::default()
        };
        let mut bridge = WorkbookBridge::from_workbook(&Workbook::new_blank(), 0, &[], None)
            .unwrap()
            .with_job_policy(policy.for_attempt());
        for (name, args) in [
            ("wb_set_cell", vec![json!(1), json!(1), json!(42)]),
            ("export_new_xlsx", vec![json!("result.xlsx")]),
            ("combine_tables", vec![json!([]), json!("other.xlsx")]),
            (
                "reconcile_ledgers",
                vec![json!([]), json!([]), json!("strict"), json!("other.xlsx")],
            ),
        ] {
            let result = bridge.handle_call(HostRequest {
                name: name.into(),
                args,
                kwargs: Default::default(),
            });
            assert!(
                matches!(result, HostResponse::Err { exc_type: HostExcType::PermissionError, message } if message.contains("评测范围"))
            );
        }
    }

    #[test]
    fn business_rules_preview_prevents_other_export_routes() {
        let _env = crate::test_env::TestEnv::new("business-preview");
        let plan = crate::ai_agent::business::plan::Plan::with_rules("按上次规则处理", None);
        let mut bridge = WorkbookBridge::from_workbook(&Workbook::new_blank(), 0, &[], None)
            .unwrap()
            .with_job_policy(JobPolicy {
                requirements: plan.requirements(),
                ..Default::default()
            });
        for name in [
            "export_new_xlsx",
            "export_filtered_xlsx",
            "export_sheet_image",
        ] {
            let result = bridge.handle_call(HostRequest {
                name: name.into(),
                args: vec![],
                kwargs: Default::default(),
            });
            assert!(
                matches!(result, HostResponse::Err { exc_type: HostExcType::PermissionError, message } if message.contains("禁止导出"))
            );
        }
    }

    #[test]
    fn business_rules_only_retain_uniform_bounded_column_selectors() {
        let a = json!({"path":"/input/private.csv","header_row":7,"key_col":"C","amount_col":5});
        assert_eq!(
            uniform(&json!([a, a]), true),
            Some(json!({"header_row":7,"key_col":3,"amount_col":5}))
        );
        assert!(uniform(&json!([a,{"key_col":"D"}]), true).is_none());
        assert!(uniform(&json!({"columns":{"金额":1,"自定义名称":2}}), false).is_none());
        assert_eq!(
            uniform(
                &json!({"folder":"/input","columns":{"金额":"B","订单号":"D"}}),
                false
            ),
            Some(json!({"columns":{"金额":2,"订单号":4}}))
        );
    }
}
