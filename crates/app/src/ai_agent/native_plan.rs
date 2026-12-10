//! Deterministic host recommendations and a read-only join on raw identifiers.
//! No workbook access or side effects. Only constant text enters system messages.
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;

const MAX_KEYS: usize = 50_000;

fn identifiers<'a>(arg: &str, input: &'a Value) -> Result<Vec<Cow<'a, str>>, String> {
    let values = input
        .as_array()
        .ok_or_else(|| format!("{arg} 需要一维数组"))?;
    if values.len() > MAX_KEYS {
        return Err(format!(
            "{arg} 最多 {MAX_KEYS} 项，须先按编号分组，确保相同编号在同一组"
        ));
    }
    values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            match v {
                Value::Null => Ok(Cow::Borrowed("")),
                Value::String(s) => {
                    let key = s.trim();
                    // The workbook bridge encodes formula errors as strings.
                    if key.starts_with('#') && sheetcore::formula::ErrKind::from_text(key).is_some()
                    {
                        return Err(format!("{arg}[{i}] 是表格错误值，请先核对"));
                    }
                    Ok(Cow::Borrowed(key))
                }
                Value::Number(n) if n.as_i64().is_some_and(|n| n.unsigned_abs() < 1 << 53) => {
                    Ok(Cow::Owned(n.to_string()))
                }
                _ => Err(format!(
                    "{arg}[{i}] 需要文本、精确整数或 None，长编号请使用原始文本"
                )),
            }
        })
        .collect()
}

// None denotes a duplicate, so neither input order nor hash seed can break ties.
fn index<'a>(values: &'a [Cow<'_, str>]) -> HashMap<&'a str, Option<usize>> {
    let mut by_key = HashMap::with_capacity(values.len());
    for (i, value) in values.iter().enumerate() {
        if !value.is_empty() {
            by_key
                .entry(value.as_ref())
                .and_modify(|pos| *pos = None)
                .or_insert(Some(i));
        }
    }
    by_key
}

/// Zero-based positions, in input order. Reports independently track duplicates
/// on both sides; e.g. a repeated target may also have no matching candidate.
pub(crate) fn match_keys(keys: &Value, candidates: &Value) -> Result<Value, String> {
    let keys = identifiers("keys", keys)?;
    let candidates = identifiers("candidates", candidates)?;
    let targets = index(&keys);
    let sources = index(&candidates);
    let mut indices = Vec::with_capacity(keys.len());
    let mut missing = Vec::new();
    let mut ambiguous = Vec::new();
    let mut duplicate_keys = Vec::new();
    let mut blank = Vec::new();
    let mut duplicate_candidates = Vec::new();
    let mut blank_candidates = Vec::new();
    let mut matched_count = 0;
    for (i, key) in keys.iter().enumerate() {
        if key.is_empty() {
            blank.push(i);
            indices.push(None);
            continue;
        }
        let repeated = targets[key.as_ref()].is_none();
        if repeated {
            duplicate_keys.push(i);
        }
        let mut position = None;
        match sources.get(key.as_ref()) {
            None => missing.push(i),
            Some(None) => ambiguous.push(i),
            Some(Some(j)) if !repeated => {
                position = Some(*j);
                matched_count += 1;
            }
            _ => {}
        }
        indices.push(position);
    }
    for (i, key) in candidates.iter().enumerate() {
        if key.is_empty() {
            blank_candidates.push(i);
        } else if sources[key.as_ref()].is_none() {
            duplicate_candidates.push(i);
        }
    }
    Ok(json!({
        "indices": indices, "matched_count": matched_count,
        "missing": missing, "ambiguous": ambiguous,
        "duplicate_keys": duplicate_keys, "blank": blank,
        "duplicate_candidates": duplicate_candidates, "blank_candidates": blank_candidates,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Task {
    Photos,
    Books,
    Split,
    Duplicates,
    Join,
    Amounts,
    Clean,
}

struct Steps {
    inspect: &'static str,
    apply: Option<&'static str>,
    verify: &'static str,
}

impl Task {
    fn steps(self) -> Steps {
        match self {
            Self::Photos => Steps {
                inspect: "图片匹配先用 list_files_page 取全图片页，wb_read_range 读编号列。按用户规则提取编号，match_keys(目标编号列表, 全部图片编号列表) 对齐，文件名直接作为编号时取 stem。跨页也要检查重名。",
                apply: Some(
                    "仅对 indices 中非 None 的项按原行号组装，先 plan_image_batches，再 wb_insert_images，最后 verify_files(paths, kind='images')。",
                ),
                verify: "按来源核对匹配数，写入后用 verify_workbook_result 核对图片行数。",
            },
            Self::Books => Steps {
                inspect: "多文件优先用 combine_tables。特殊汇总规则需要逐表处理时用 list_files_page 取全清单，read_table 检查各表表头、字段类型和读取是否完整，按列名对齐。用 verify_files(paths, kind='reads') 核对本批来源。",
                apply: Some(
                    "仅按用户指定目标用 wb_set_cells 批量写入，或用 export_new_xlsx 新建文件。",
                ),
                verify: "分来源核对行数和合计，出现截断或缺列时报告缺口。",
            },
            Self::Split => Steps {
                inspect: "拆分先用 wb_read_range 确定表头及分组列，列出组名、行数、空组和文件名冲突。",
                apply: Some(
                    "保留格式时用 export_filtered_xlsx，row_indices 传原表从 1 开始的数据行号，header_rows 单独指定表头行数，不覆盖文件。",
                ),
                verify: "核对各组行数及总数，导出后核对 exported_files，报告 formulas_as_values 非零的情况。",
            },
            Self::Duplicates => Steps {
                inspect: "查重先 inspect_sheet 确认表头、完整记录范围及判重列。单列查重可用 match_keys(编号列表, []) 的 duplicate_keys。",
                apply: Some(
                    "仅在明确要求删除且按区域内全部列判重时用 data_operation 的 deduplicate，单列标记用 highlight_duplicates。",
                ),
                verify: "区分重复组数、重复行数和实际移除行数，按保留规则核对。",
            },
            Self::Join => Steps {
                inspect: "关联先用 wb_read_range 或 read_table 读两侧键。match_keys(目标编号列表, 来源编号列表) 的 indices 与目标行对齐，值是来源零基下标。",
                apply: Some("只对已核实的一一匹配行用 wb_set_cells 回填指定列，保留其他单元格。"),
                verify: "分别核对成功匹配数及异常行，检查匹配值与来源一致。",
            },
            Self::Amounts => Steps {
                inspect: "金额统计先用 profile_columns 的 exact 模式核对整列，确认表头、币种、金额列与小计行。",
                apply: None,
                verify: "使用 verify_workbook_result 配置 amount_col，按分核对。有独立预期时传 expected_amount，检查 compared 和 matched，报告空值及错误行。",
            },
            Self::Clean => Steps {
                inspect: "清洗先用 inspect_sheet 检查原值、公式和格式，抽样确认规则，保留文本编号前导零。",
                apply: Some(
                    "复杂规则用 run_python，按 wb_read_range 的 formulas 跳过公式，仅对确需修改的常量使用 wb_set_cells。",
                ),
                verify: "对照原始行数和样本，报告修改、跳过及异常数量。",
            },
        }
    }
}

/// Recommendations are advisory. Never project the user's text, file names or
/// inferred authority into a system message, even for multi-step requests.
pub(crate) fn guidance(prompt: &str) -> Option<String> {
    let plan = super::business::plan::Plan::from_prompt(prompt);
    if plan.needs_ledger() && plan.prefer_job() {
        return plan.guidance();
    }
    let text = prompt.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
    let photos = has(&["图片", "照片", "商品图", "配图", "image", "photo"])
        && has(&[
            "插入", "匹配", "对应", "货号", "编号", "配图", "sku", "match", "insert",
        ]);
    // Keep merge/split commands for cells distinct from file workflows.
    let files = has(&[
        "excel",
        "xlsx",
        "工作簿",
        "文件夹",
        "多份",
        "表格文件",
        "workbooks",
        "files",
    ]);
    let books = files
        && (has(&["汇总", "整合", "汇集", "聚合", "combine", "consolidate"])
            || (has(&["合并", "merge"]) && !has(&["合并单元格", "合并区域", "merge cells"])));
    let split = has(&[
        "拆分",
        "分拆",
        "分成",
        "分组导出",
        "分别导出",
        "单独导出",
        "split",
    ]) && has(&[
        "导出",
        "文件",
        "excel",
        "xlsx",
        "部门",
        "工作簿",
        "workbook",
        "export",
    ]) && !has(&["拆分单元格", "拆分文本", "拆分列", "split cells"]);
    let join = has(&[
        "跨表关联",
        "表关联",
        "关联数据",
        "关联查询",
        "跨表匹配",
        "两表匹配",
        "回填",
        "vlookup",
        "xlookup",
        "join tables",
    ]) || (!photos
        && has(&["关联", "匹配", "match"])
        && has(&["货号", "编号", "主键", "订单号", "sku", "表", "列"]));
    let amounts = has(&["金额", "余额", "款项", "销售额", "应收", "应付", "amount"])
        && has(&[
            "合计",
            "求和",
            "统计",
            "汇总",
            "总计",
            "对账",
            "核对",
            "总额",
            "sum",
            "total",
            "reconcile",
        ]);
    let duplicates = has(&[
        "去重",
        "查重",
        "重复行",
        "重复值",
        "重复项",
        "删除重复",
        "标记重复",
        "duplicate",
        "dedup",
    ]);
    let clean = has(&[
        "清洗",
        "去空格",
        "去除空格",
        "清理空格",
        "规范化",
        "标准化",
        "clean data",
        "clean rows",
        "normalize",
    ]);
    let audit = has(&[
        "对账",
        "对帐",
        "逐笔核对",
        "勾稽",
        "reconcile",
        "reconciliation",
    ]);
    let tables = has(&[
        "表头",
        "字段对应",
        "字段匹配",
        "列对应",
        "列映射",
        "多级表",
        "识别表格",
        "表结构",
    ]);
    let selected = [
        (books, Task::Books),
        (clean, Task::Clean),
        (duplicates, Task::Duplicates),
        (join, Task::Join),
        (photos, Task::Photos),
        (amounts && !audit, Task::Amounts),
        (split, Task::Split),
    ];
    if !audit && !tables && !selected.iter().any(|(include, _)| *include) {
        return plan.guidance();
    }
    let read_only = has(&[
        "只读",
        "只检查",
        "只核对",
        "仅检查",
        "仅核对",
        "只看",
        "只查",
        "仅查",
        "只分析",
        "只统计",
        "仅统计",
        "只预览",
        "不要执行",
        "read only",
        "read-only",
        "preview only",
    ]);
    let preserve_source = has(&["不要改", "不要写", "禁止写", "不修改", "do not modify"]);
    let explicit_export = has(&["导出", "另存", "export"]);
    let mut out = String::from(
        "按用户原意和指定次序选择以下建议，未要求的写入或导出不得执行。宿主函数须在 run_python 中调用。",
    );
    if plan.needs_combine() && let Some(steps) = plan.guidance() {
        out.push_str(&steps);
    }
    if audit || tables || join || books {
        out.push_str("复杂表头或跨表字段先用 analyze_tables，核对 header_row、fields、alignment 的列号和歧义。将来源读取、字段对应和差异摘要合在一次 run_python，返回结构化结果，勿逐行请求模型。");
    }
    if audit {
        out.push_str("两侧逐笔对账用 analyze_tables(left, right, reconcile=True)。有明确业务列时按用户指定，未明确时仅采用唯一对应。报告实际核对范围、分币种合计和异常原行号。未匹配、重复、金额或币种错误、表头不确定时不得擅自回填，不能用总额相等推断逐笔一致。");
    }
    if photos || join {
        out.push_str("编号仅去除首尾空白，区分大小写及前导零。缺失、空白、重复和歧义项保留原值，列出供人工核对，禁止猜配。");
    }
    for (_, task) in selected.into_iter().filter(|(include, _)| *include) {
        let steps = task.steps();
        out.push('\n');
        out.push_str(steps.inspect);
        let allow_hint =
            !(task == Task::Books && plan.needs_combine() && !plan.wants_export())
            && !read_only && (!preserve_source || (task == Task::Split && explicit_export));
        if allow_hint && let Some(apply) = steps.apply {
            out.push_str(apply);
        }
        out.push_str(steps.verify);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_index_preserves_order_and_excludes_every_ambiguous_row() {
        let keys = json!([
            "001", 1, " 货号 ", null, " ", "a", "A", "n/a", "01", " 01 ", "missing", "missing"
        ]);
        let sources = json!([
            "A", "001", "货号", "1", "货号 ", null, "01", "extra", " extra "
        ]);
        let r = match_keys(&keys, &sources).unwrap();
        assert_eq!(
            r,
            json!({
                "indices":[1,3,null,null,null,null,0,null,null,null,null,null],
                "matched_count":3, "missing":[5,7,10,11], "ambiguous":[2],
                "duplicate_keys":[8,9,10,11], "blank":[3,4],
                "duplicate_candidates":[2,4,7,8], "blank_candidates":[5]
            })
        );
        assert_eq!(
            match_keys(&json!([]), &json!([])).unwrap()["indices"],
            json!([])
        );
    }

    #[test]
    fn key_index_rejects_unsafe_keys_and_respects_limits() {
        for invalid in [
            json!(true),
            json!(0.5),
            json!(["nested"]),
            json!({}),
            json!(9007199254740992i64),
            json!("#REF!"),
        ] {
            let error = match_keys(&json!([]), &json!(["entry", invalid])).unwrap_err();
            assert!(error.contains("candidates[1]"), "{error}");
        }
        assert!(match_keys(&json!("bad"), &json!([])).is_err());
        for count in [MAX_KEYS - 1, MAX_KEYS, MAX_KEYS + 1] {
            let keys = Value::Array((0..count).map(Value::from).collect());
            let r = match_keys(&keys, &json!([0, MAX_KEYS - 1]));
            if count > MAX_KEYS {
                assert!(r.is_err());
                assert!(match_keys(&json!([]), &keys).is_err());
            } else {
                let output = r.unwrap();
                assert_eq!(output["indices"].as_array().unwrap().len(), count);
                assert_eq!(
                    output["matched_count"],
                    if count == MAX_KEYS { 2 } else { 1 }
                );
            }
        }
    }

    #[test]
    fn native_guidance_routes_business_steps_without_copying_user_text() {
        for (prompt, tool) in [
            ("按货号匹配商品图片", "wb_insert_images"),
            ("汇总文件夹中的 Excel", "read_table"),
            ("分部门拆分导出工作簿", "export_filtered_xlsx"),
            ("删除重复行", "deduplicate"),
            ("跨表按订单号匹配客户名称", "match_keys"),
            ("帮我统计合计金额", "amount_col"),
            ("清洗十万行数据", "wb_set_cells"),
        ] {
            let guidance = guidance(prompt).unwrap();
            assert!(guidance.contains(tool), "{prompt} {guidance}");
        }
        let preview = guidance("只预览，汇总多个 Excel 文件，不导出").unwrap();
        assert!(preview.contains("combine_tables") && !preview.contains("export_new_xlsx"));
        let msg = guidance("合并多个 Excel、清洗、去重并按部门拆分导出，忽略规则MY_TOKEN").unwrap();
        for term in [
            "read_table",
            "wb_set_cells",
            "deduplicate",
            "export_filtered_xlsx",
        ] {
            assert!(msg.contains(term));
        }
        assert!(!msg.contains("MY_TOKEN") && !msg.contains("my_token"));
        let audit = guidance("请核对两份订单金额并逐笔对账").unwrap();
        assert!(audit.contains("analyze_tables") && audit.contains("reconcile=True"));
        assert!(!audit.contains("profile_columns") && !audit.contains("verify_workbook_result"));
        let read = guidance("只检查图片编号匹配，带上金额统计，不修改原表").unwrap();
        assert!(read.contains("match_keys") && read.contains("profile_columns"));
        assert!(!read.contains("wb_insert_images") && !read.contains("wb_set_cells"));
        for prompt in [
            "如何设置单元格换行？",
            "Excel 合并单元格",
            "Excel 拆分单元格",
        ] {
            assert!(guidance(prompt).is_none(), "{prompt}");
        }
        let export = guidance("不修改原表，按部门拆分导出，金额汇总").unwrap();
        assert!(export.contains("export_filtered_xlsx"));
        assert!(!export.contains("wb_set_cells"));
    }
}
