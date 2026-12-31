use super::*;

type CellRect = (u32, u32, u32, u32);
const DIFF_SAMPLE: usize = 512;
pub(super) const MAX_PREVIEW_RECTS: usize = 256;
const FILL_FORMULA_PREVIEW_INSPECT_CAP: usize = 4_096;
pub(super) const AUTO_BULK_OVERWRITE_THRESHOLD: usize = 50;

/// Bound `preview.rects` to at most [`MAX_PREVIEW_RECTS`] rectangles so overlay
/// rendering never iterates tens of thousands of filtered-row bands or single cells.
pub(super) fn cap_preview_rects(mut rects: Vec<CellRect>) -> Vec<CellRect> {
    if rects.len() <= MAX_PREVIEW_RECTS {
        return rects;
    }
    // First try coalescing adjacent/overlapping strips with identical column spans.
    rects.sort_unstable_by_key(|&(r1, c1, r2, c2)| (c1, c2, r1, r2));
    let mut merged: Vec<CellRect> = Vec::with_capacity(rects.len().min(MAX_PREVIEW_RECTS));
    for rect in rects {
        if let Some(last) = merged.last_mut()
            && last.1 == rect.1
            && last.3 == rect.3
            && rect.0 <= last.2.saturating_add(1)
        {
            last.2 = last.2.max(rect.2);
        } else {
            merged.push(rect);
        }
    }
    if merged.len() <= MAX_PREVIEW_RECTS {
        return merged;
    }
    // Fall back to the single bounding rectangle when still above the cap.
    let (mut r1, mut c1, mut r2, mut c2) = merged[0];
    for &(a, b, c, d) in &merged[1..] {
        r1 = r1.min(a);
        c1 = c1.min(b);
        r2 = r2.max(c);
        c2 = c2.max(d);
    }
    vec![(r1, c1, r2, c2)]
}

pub(super) fn data_bounds(
    sheet: &sheetcore::model::Sheet,
    requested: CellRect,
    op: &str,
) -> CellRect {
    let (r1, c1, r2, c2) = requested;
    if u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1) <= 200_000
        || matches!(op, "clear_contents" | "highlight_duplicates")
    {
        return requested;
    }
    let (_, _, last_row, last_col) = sheet.used_bounds().unwrap_or((r1, c1, r1, c1));
    (r1, c1, r2.min(last_row.max(r1)), c2.min(last_col.max(c1)))
}

fn raw_value(value: &Value) -> String {
    match value {
        // The draft must distinguish a numeric text identifier from the same
        // displayed number, and literal formula/error text from spreadsheet syntax.
        Value::Text(s)
            if s.is_empty()
                || s.starts_with(['=', '#', '\''])
                || matches!(s.as_ref(), "TRUE" | "FALSE")
                || s.parse::<f64>().is_ok() =>
        {
            format!("'{s}")
        }
        Value::Number(n) => n.to_string(),
        _ => value.display(),
    }
}

fn raw_cell(cell: &Cell) -> String {
    cell.formula
        .as_deref()
        .map(|f| format!("={}", f.trim_start_matches('=')))
        .unwrap_or_else(|| raw_value(&cell.value))
}

fn raw_cell_visible(cell: &Cell, formula_hidden: bool) -> String {
    if formula_hidden {
        raw_value(&cell.value)
    } else {
        raw_cell(cell)
    }
}

fn normalize_pattern(
    fp: Option<sheetcore::style_ext::SimpleFillPattern>,
) -> Option<sheetcore::style_ext::SimpleFillPattern> {
    fp.filter(|p| p.kind != 0)
}

fn format_font_size_pt(sz: f32) -> String {
    if (sz - sz.round()).abs() < 0.01 {
        format!("{}pt", sz.round() as i32)
    } else {
        format!("{sz:.1}pt")
    }
}

fn format_border_short(b: sheetcore::style::Border) -> String {
    if b.is_none() {
        return "无".to_string();
    }
    let name = sheetcore::style::Border::ooxml_name(b.style);
    if b.color == [0, 0, 0] {
        name.to_string()
    } else {
        let [r, g, b2] = b.color;
        format!("{name} #{r:02X}{g:02X}{b2:02X}")
    }
}

pub(super) fn describe_style_change(
    initial: &sheetcore::style::CellStyle,
    changed: &sheetcore::style::CellStyle,
    old: &mut String,
    new: &mut String,
) {
    let init_pat = normalize_pattern(initial.fill_pattern);
    let chg_pat = normalize_pattern(changed.fill_pattern);
    let mut norm_initial = initial.clone();
    norm_initial.fill_pattern = init_pat;
    let mut norm_changed = changed.clone();
    norm_changed.fill_pattern = chg_pat;

    let fields = |s: &sheetcore::style::CellStyle| {
        let mut parts = Vec::new();
        if norm_initial.font != norm_changed.font {
            parts.push(if s.font.is_empty() {
                "默认字体".to_string()
            } else {
                format!("字体 {}", s.font)
            });
        }
        if (norm_initial.size - norm_changed.size).abs() > 0.01 {
            parts.push(if s.size <= 0.0 {
                "默认字号".to_string()
            } else {
                format!("字号 {}", format_font_size_pt(s.size))
            });
        }
        if norm_initial.bold != norm_changed.bold {
            parts.push(if s.bold { "加粗" } else { "取消加粗" }.to_string());
        }
        if norm_initial.italic != norm_changed.italic {
            parts.push(if s.italic { "斜体" } else { "取消斜体" }.to_string());
        }
        if (
            norm_initial.underline,
            norm_initial.double_underline,
            norm_initial.accounting_underline,
        ) != (
            norm_changed.underline,
            norm_changed.double_underline,
            norm_changed.accounting_underline,
        ) {
            parts.push(
                match (s.underline, s.double_underline, s.accounting_underline) {
                    (false, _, _) => "无下划线",
                    (true, false, false) => "下划线",
                    (true, true, false) => "双下划线",
                    (true, false, true) => "会计用单下划线",
                    (true, true, true) => "会计用双下划线",
                }
                .to_string(),
            );
        }
        if norm_initial.strikethrough != norm_changed.strikethrough {
            parts.push(if s.strikethrough { "删除线" } else { "取消删除线" }.to_string());
        }
        if norm_initial.vert_align != norm_changed.vert_align {
            parts.push(
                match s.vert_align {
                    0 => "常规字位",
                    1 => "上标",
                    2 => "下标",
                    _ => "其他字位",
                }
                .to_string(),
            );
        }
        if norm_initial.vertical_text != norm_changed.vertical_text {
            parts.push(if s.vertical_text { "竖排文字" } else { "横排文字" }.to_string());
        }
        if norm_initial.rotation != norm_changed.rotation {
            parts.push(format!("旋转 {}°", s.rotation));
        }
        if norm_initial.format != norm_changed.format {
            parts.push(if s.format.is_empty() {
                "常规格式".to_string()
            } else {
                format!("数字格式 {}", s.format)
            });
        }
        if norm_initial.fill != norm_changed.fill {
            parts.push(match s.fill {
                Some([r, g, b]) => format!("背景色 #{r:02X}{g:02X}{b:02X}"),
                None => "无填充".to_string(),
            });
        }
        if norm_initial.fill_pattern != norm_changed.fill_pattern {
            parts.push(match normalize_pattern(s.fill_pattern) {
                Some(fp) => {
                    let [r, g, b] = fp.fg;
                    format!("图案填充 {} #{r:02X}{g:02X}{b:02X}", fp.ooxml_name())
                }
                None => "无图案填充".to_string(),
            });
        }
        if norm_initial.color != norm_changed.color {
            parts.push(if s.color == [0, 0, 0] {
                "自动字色".to_string()
            } else {
                let [r, g, b] = s.color;
                format!("字体色 #{r:02X}{g:02X}{b:02X}")
            });
        }
        if norm_initial.halign != norm_changed.halign {
            parts.push(
                match s.halign {
                    0 => "常规对齐",
                    1 => "左对齐",
                    2 => "居中对齐",
                    3 => "右对齐",
                    4 => "跨列居中",
                    5 => "分散对齐",
                    _ => "其他对齐",
                }
                .to_string(),
            );
        }
        if norm_initial.valign != norm_changed.valign {
            parts.push(
                match s.valign {
                    0 => "垂直常规",
                    1 => "顶端对齐",
                    2 => "垂直居中",
                    3 => "底端对齐",
                    _ => "其他垂直对齐",
                }
                .to_string(),
            );
        }
        if norm_initial.wrap != norm_changed.wrap {
            parts.push(if s.wrap { "自动换行" } else { "取消换行" }.to_string());
        }
        if norm_initial.shrink_to_fit != norm_changed.shrink_to_fit {
            parts.push(
                if s.shrink_to_fit {
                    "缩小字体填充"
                } else {
                    "取消缩小填充"
                }
                .to_string(),
            );
        }
        if norm_initial.indent != norm_changed.indent {
            parts.push(format!("缩进 {}", s.indent));
        }
        if norm_initial.border != norm_changed.border {
            if s.border.iter().all(|b| b.is_none()) {
                parts.push("无边框".to_string());
            } else if s.border.iter().all(|b| *b == s.border[0]) {
                parts.push(format!("全边框({})", format_border_short(s.border[0])));
            } else {
                const SIDE_LABELS: [&str; 4] = ["左", "右", "上", "下"];
                let mut side_parts = Vec::new();
                for (i, label) in SIDE_LABELS.iter().enumerate() {
                    if norm_initial.border[i] != norm_changed.border[i] {
                        side_parts.push(format!("{label}:{}", format_border_short(s.border[i])));
                    }
                }
                parts.push(format!("边框 {}", side_parts.join("/")));
            }
        }
        if norm_initial.diagonal != norm_changed.diagonal {
            parts.push(match &s.diagonal {
                Some(d) => {
                    let dir = match (d.up, d.down) {
                        (true, true) => "双向",
                        (true, false) => "右上",
                        (false, true) => "右下",
                        (false, false) => "无",
                    };
                    if d.color == [0, 0, 0] {
                        format!("对角线({dir} {})", d.style)
                    } else {
                        let [r, g, b] = d.color;
                        format!("对角线({dir} {} #{r:02X}{g:02X}{b:02X})", d.style)
                    }
                }
                None => "无对角线".to_string(),
            });
        }
        if norm_initial.locked != norm_changed.locked {
            parts.push(if s.locked { "锁定" } else { "取消锁定" }.to_string());
        }
        if norm_initial.hidden != norm_changed.hidden {
            parts.push(if s.hidden { "隐藏公式" } else { "取消隐藏公式" }.to_string());
        }
        parts.join(" · ")
    };
    if norm_initial != norm_changed {
        let old_desc = fields(&norm_initial);
        let new_desc = fields(&norm_changed);
        if !old_desc.is_empty() || !new_desc.is_empty() {
            old.push_str(&format!(" [{old_desc}]"));
            new.push_str(&format!(" [{new_desc}]"));
        } else {
            old.push_str(" [样式变化]");
            new.push_str(" [样式变化]");
        }
    }
}

fn reorder_preview(
    book: Option<&sheetcore::Workbook>,
    sheet: &sheetcore::model::Sheet,
    styles: &sheetcore::style::StyleTable,
    idx: usize,
    rect: CellRect,
    op: &str,
    key: u32,
) -> Result<AiPendingPreview, String> {
    use sheetcore::{data_tools, sort_filter};
    let sheet_protected = sheet.protection.as_ref().is_some_and(|p| p.sheet);
    let (r1, c1, r2, c2) = rect;
    sort_filter::validate_sort_region(sheet, rect)?;
    let header = sort_filter::has_header(sheet, r1, c1, r2, c2);
    let mut cells = Vec::new();
    let mut append = |delta: &sheetcore::undo::CellDelta| {
        let old_hidden = sheet_protected && styles.get(delta.before_style).hidden;
        let new_hidden = sheet_protected && styles.get(delta.after_style).hidden;
        let mut old = raw_cell_visible(&delta.before, old_hidden);
        let mut new = raw_cell_visible(&delta.after, new_hidden);
        if delta.before_style != delta.after_style {
            old.push_str(" [样式变化]");
            new.push_str(" [样式变化]");
        }
        cells.push((delta.row, delta.col, old, new));
    };
    if op == "deduplicate" {
        let pictures = book.map(|b| data_tools::RowPictures::read(b, idx, rect, &[])).unwrap_or_default();
        let plan = data_tools::plan_remove_duplicates_with_pictures(sheet, idx, rect, &[], header, &pictures);
        plan.deltas.iter().take(DIFF_SAMPLE).for_each(&mut append);
    } else {
        let region = (r1 + u32::from(header), c1, r2, c2);
        let asc = op == "sort_asc";
        if let Some(sort) = data_tools::CompactSort::plan(sheet, idx, region, key, asc, false)? {
            sort.deltas()
                .take(DIFF_SAMPLE)
                .for_each(|delta| append(&delta));
        } else {
            let plan = sort_filter::plan_sort_axis(sheet, idx, region, key, asc, false)?;
            plan.deltas.iter().take(DIFF_SAMPLE).for_each(&mut append);
        }
    }
    Ok(AiPendingPreview {
        sheet_idx: idx,
        rects: vec![rect],
        cells,
    })
}

pub(super) struct BackgroundDiff {
    pub rx: mpsc::Receiver<Result<AiPendingPreview, String>>,
    pub revision: (u64, u64, u64),
}

pub(super) fn ai_sort_key(args: &JsonValue, c1: u32, c2: u32) -> Result<u32, String> {
    let Some(value) = args.get("key_column") else {
        return Ok(c1);
    };
    let label = value.as_str().unwrap_or("").trim();
    if !label.is_empty()
        && label.len() <= 3
        && label.bytes().all(|b| b.is_ascii_alphabetic())
        && let Some((_, col)) = checked_address(&format!("{label}1"))
        && (c1..=c2).contains(&col)
    {
        return Ok(col);
    }
    Err("key_column 需要是排序范围内的工作表列字母".into())
}

/// Returns `true` if a Python sandbox script may write external files to `/output`.
pub(crate) fn python_code_may_export_disk(code: &str) -> bool {
    const EXPORT_HINTS: &[&str] = &[
        "export_new_xlsx",
        "reconcile_ledgers",
        "combine_tables",
        "export_filtered_xlsx",
        "export_sheet_image",
        "/output",
    ];
    EXPORT_HINTS.iter().any(|hint| code.contains(hint))
}

/// Resolve implicit targets when this call reaches the front of the tool queue.
/// The selection can move while the approval card is open.
impl SheetApp {
    /// Determines whether a validated tool call requires explicit user confirmation
    /// under `mode` (`Confirm` / `Auto` / `Turbo`).
    ///
    /// Note: callers still validate and normalize arguments even when this returns `false`.
    #[cfg(test)]
    pub(crate) fn ai_call_requires_confirmation_in_mode(
        &self,
        call: &ToolCallSpec,
        mode: AiExecutionMode,
    ) -> bool {
        if call.name == "run_python" && call.arguments.get("repeat").is_some() {
            return true;
        }
        match mode {
            AiExecutionMode::Turbo => false,
            AiExecutionMode::Confirm => true,
            AiExecutionMode::Auto => match call.name.as_str() {
                "run_python" => {
                    self.effective_ai_output_dir().is_some()
                        && call
                            .arguments
                            .get("code")
                            .and_then(JsonValue::as_str)
                            .is_some_and(python_code_may_export_disk)
                }
                "set_cells" | "fill_formula_range" => self.ai_call_bulk_overwrites_existing(call),
                "data_operation" => matches!(
                    call.arguments.get("op").and_then(JsonValue::as_str),
                    Some("clear_contents" | "deduplicate")
                ),
                "manage_comments" => self.ai_comment_call_deletes_existing(call),
                "manage_chart" | "manage_pivot" => {
                    call.arguments.get("operation").and_then(JsonValue::as_str) == Some("delete")
                }
                "edit_structure" => {
                    matches!(
                        call.arguments.get("operation").and_then(JsonValue::as_str),
                        Some("delete_rows" | "delete_columns")
                    ) || self.ai_edit_structure_needs_native_consent()
                }
                _ => false,
            },
        }
    }

    #[cfg(test)]
    fn ai_call_bulk_overwrites_existing(&self, call: &ToolCallSpec) -> bool {
        let requested_sheet = call.arguments.get("sheet").and_then(JsonValue::as_str);
        let Some(index) = self.resolve_sheet_index(requested_sheet) else {
            return false;
        };
        let sheet = self.wb.sheet(index);
        match call.name.as_str() {
            "set_cells" => {
                let Some(edits) = call.arguments.get("edits").and_then(JsonValue::as_array) else {
                    return false;
                };
                if edits.len() < AUTO_BULK_OVERWRITE_THRESHOLD {
                    return false;
                }
                let mut overwritten = BTreeSet::new();
                for edit in edits {
                    let Ok(parsed) = ParsedEdit::parse(edit) else {
                        continue;
                    };
                    if parsed.cell.is_some()
                        && sheet
                            .get(parsed.row, parsed.col)
                            .is_some_and(|cell| !cell.is_blank())
                    {
                        overwritten.insert((parsed.row, parsed.col));
                        if overwritten.len() >= AUTO_BULK_OVERWRITE_THRESHOLD {
                            return true;
                        }
                    }
                }
                false
            }
            "fill_formula_range" => {
                let Some(range) = call.arguments.get("range").and_then(JsonValue::as_str) else {
                    return false;
                };
                let Some(rect) = checked_ai_range(range) else {
                    return false;
                };
                let mut count = 0usize;
                for (_, cell) in sheetcore::sync::iter_sheet_rect(sheet, rect) {
                    if !cell.is_blank() {
                        count += 1;
                        if count >= AUTO_BULK_OVERWRITE_THRESHOLD {
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// Returns `true` when the currently pending AI confirmation represents a high-risk action
    /// (Python disk export, clearing sheet contents, deleting rows/columns/objects/comments, or
    /// bulk destructive overwrites of existing data).
    pub(crate) fn pending_confirmation_is_high_risk(&self) -> bool {
        if let Some(req) = self.ai.pending_approval.as_ref() {
            let bulk_or_private = req.preview.as_ref().is_some_and(|p| {
                p.overwritten_non_blank_cells >= AUTO_BULK_OVERWRITE_THRESHOLD
                    || p.requires_private_parts_consent
            });
            return req.risk >= crate::ai_runtime::protocol::RiskLevel::DestructiveOrExternal
                || bulk_or_private;
        }
        if let Some(py) = self.ai.pending_python.as_ref() {
            return self.effective_ai_output_dir().is_some()
                && python_code_may_export_disk(&py.code);
        }
        let bulk_overwrite = self.ai.pending_preview.as_ref().is_some_and(|p| {
            p.cells
                .iter()
                .filter(|(_, _, old, _)| !old.is_empty())
                .count()
                >= AUTO_BULK_OVERWRITE_THRESHOLD
        });
        if bulk_overwrite {
            return true;
        }
        self.ai.confirmation_label.as_deref().is_some_and(|lbl| {
            lbl.starts_with("清空内容") || lbl.starts_with("删除")
        })
    }

    #[cfg(test)]
    fn ai_comment_call_deletes_existing(&self, call: &ToolCallSpec) -> bool {
        let Some(ops) = call.arguments.get("ops").and_then(JsonValue::as_array) else {
            return false;
        };
        let requested_sheet = call.arguments.get("sheet").and_then(JsonValue::as_str);
        let Some(index) = self.resolve_sheet_index(requested_sheet) else {
            return false;
        };
        let sheet = self.wb.sheet(index);
        for op in ops {
            if op.get("action").and_then(JsonValue::as_str) != Some("delete") {
                continue;
            }
            let Some(addr) = op.get("cell").and_then(JsonValue::as_str) else {
                continue;
            };
            let Some((r, c)) = checked_address(addr) else {
                continue;
            };
            let (nr, nc) = sheet
                .merge_at(r, c)
                .map(|(mr1, mc1, _, _)| (mr1, mc1))
                .unwrap_or((r, c));
            let key = sheetcore::model::CellRef::new(nr, nc);
            if sheet.notes.contains_key(&key) || sheet.threads.contains_key(&key) {
                return true;
            }
        }
        false
    }
    pub(super) fn start_reorder_diff(
        &self,
        call: &ToolCallSpec,
        _label: &str,
        ctx: &egui::Context,
    ) -> Option<BackgroundDiff> {
        let args = &call.arguments;
        let op = args["op"].as_str()?;
        if call.name != "data_operation" || !matches!(op, "sort_asc" | "sort_desc" | "deduplicate")
        {
            return None;
        }
        let idx = self.resolve_sheet_index(args["sheet"].as_str())?;
        let sheet = self.wb.sheet(idx);
        let rect = data_bounds(sheet, checked_ai_data_range(args)?, op);
        if u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1) <= 20_000 {
            return None;
        }
        let key = ai_sort_key(args, rect.1, rect.3).ok()?;
        let snapshot = sheet.reorder_snapshot();
        let book = (op == "deduplicate" && sheetcore::data_tools::RowPictures::possible(&self.wb, idx))
            .then(|| self.wb.clone());
        let styles = self.wb.styles.clone();
        let op = op.to_owned();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let failed = tx.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("ai-reorder-preview".into())
            .spawn(move || {
                let _ = tx.send(reorder_preview(book.as_ref(), &snapshot, &styles, idx, rect, &op, key));
                wake.request_repaint();
            })
        {
            let _ = failed.send(Err(format!("无法启动排序预览：{error}")));
        }
        Some(BackgroundDiff {
            rx,
            revision: self.ai_calc_revision(),
        })
    }
    #[cfg(test)]
    pub(crate) fn stage_ai_confirmation(
        &self,
        call: &mut ToolCallSpec,
    ) -> Result<Option<String>, String> {
        let mode = self.ai.cfg.execution_mode;
        if call.name == "run_python" {
            let code = call
                .arguments
                .get("code")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "run_python 缺少非空 code 参数".to_string())?;
            if code.len() > 256 * 1024 {
                return Err("run_python 脚本超出 256 KiB 长度上限".into());
            }
            if !self.ai_call_requires_confirmation_in_mode(call, mode) {
                return Ok(None);
            }
            let summary = call
                .arguments
                .get("summary")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("执行 Python 沙箱脚本");
            return Ok(Some(summary.to_owned()));
        }
        if workbook_commands::TOOLS.contains(&call.name.as_str()) {
            let (label, _) = self.stage_ai_workbook_command(call)?;
            if !self.ai_call_requires_confirmation_in_mode(call, mode) {
                return Ok(None);
            }
            return Ok(Some(label));
        }
        if call.name == "manage_sheet" {
            let args = &call.arguments;
            let name = args["name"].as_str().unwrap_or("");
            if !self.ai_call_requires_confirmation_in_mode(call, mode) {
                return Ok(None);
            }
            return match args["op"].as_str() {
                Some("create") => Ok(Some(format!("新建工作表「{name}」"))),
                Some("rename") => Ok(Some(format!(
                    "重命名工作表「{name}」为「{}」",
                    args["new_name"].as_str().unwrap_or("")
                ))),
                _ => Ok(None),
            };
        }
        if !matches!(
            call.name.as_str(),
            "data_operation"
                | "set_cells"
                | "fill_formula_range"
                | "manage_comments"
                | "style_range"
        ) {
            return Ok(None);
        }
        let args = &mut call.arguments;
        let requested_sheet = args
            .get("sheet")
            .map(|value| value.as_str().ok_or_else(|| "工作表名称无效".to_string()))
            .transpose()?;
        let index = self
            .resolve_sheet_index(requested_sheet)
            .ok_or("未找到指定工作表")?;
        let sheet = self.wb.sheet(index);
        args["sheet"] = json!(sheet.name);
        let label = match call.name.as_str() {
            "set_cells" => {
                let edits = args
                    .get("edits")
                    .and_then(JsonValue::as_array)
                    .ok_or("缺少 edits 数组")?;
                if edits.is_empty() || edits.len() > 2000 {
                    return Err("单次 edits 数量需在 1..=2000 之间".into());
                }
                let mut overwritten = BTreeSet::new();
                let mut has_style_or_rich = false;
                for edit in edits {
                    let parsed = ParsedEdit::parse(edit)?;
                    if parsed.has_style() || parsed.rich_runs.is_some() {
                        has_style_or_rich = true;
                    }
                    let (r, c) = (parsed.row, parsed.col);
                    if parsed.cell.is_some() && sheet.get(r, c).is_some_and(|cell| !cell.is_blank())
                    {
                        overwritten.insert((r, c));
                    }
                }
                if overwritten.is_empty() {
                    let pure_entries = !has_style_or_rich;
                    if mode != AiExecutionMode::Confirm
                        || (!self.ai.cfg.confirm_blank_writes && pure_entries)
                    {
                        return Ok(None);
                    }
                    return Ok(Some(format!(
                        "写入或设置样式 · {}（{} 条编辑）",
                        sheet.name,
                        edits.len()
                    )));
                }
                let cells = overwritten
                    .iter()
                    .take(12)
                    .map(|&(r, c)| cell_name(r, c))
                    .collect::<Vec<_>>()
                    .join("、");
                format!(
                    "覆盖「{}」中已有内容的 {} 个单元格：{}{}",
                    sheet.name,
                    overwritten.len(),
                    cells,
                    if overwritten.len() > 12 { "…" } else { "" }
                )
            }
            "manage_comments" => {
                let ops = args
                    .get("ops")
                    .and_then(JsonValue::as_array)
                    .ok_or("缺少 ops 数组")?;
                if ops.is_empty() || ops.len() > 500 {
                    return Err("单次 ops 数量需在 1..=500 之间".into());
                }
                let mut deleting = BTreeSet::new();
                for op in ops {
                    if op.get("action").and_then(JsonValue::as_str) != Some("delete") {
                        continue;
                    }
                    let addr = op
                        .get("cell")
                        .and_then(JsonValue::as_str)
                        .ok_or("缺少单元格地址")?;
                    let (r, c) = checked_address(addr).ok_or("单元格地址无效")?;
                    let (nr, nc) = sheet
                        .merge_at(r, c)
                        .map(|(mr1, mc1, _, _)| (mr1, mc1))
                        .unwrap_or((r, c));
                    let key = sheetcore::model::CellRef::new(nr, nc);
                    if sheet.notes.contains_key(&key) || sheet.threads.contains_key(&key) {
                        deleting.insert((nr, nc));
                    }
                }
                if deleting.is_empty() {
                    if mode != AiExecutionMode::Confirm {
                        return Ok(None);
                    }
                    return Ok(Some(format!(
                        "修改批注 · {}（{} 项）",
                        sheet.name,
                        ops.len()
                    )));
                }
                let cells = deleting
                    .iter()
                    .take(12)
                    .map(|&(r, c)| cell_name(r, c))
                    .collect::<Vec<_>>()
                    .join("、");
                format!(
                    "删除「{}」中已有的 {} 条批注：{}{}",
                    sheet.name,
                    deleting.len(),
                    cells,
                    if deleting.len() > 12 { "…" } else { "" }
                )
            }
            name => {
                let action = if name == "style_range" {
                    "设置样式"
                } else if name == "fill_formula_range" {
                    "填充公式"
                } else {
                    match args.get("op").and_then(JsonValue::as_str) {
                        Some("clear_contents") => "清空内容",
                        Some("deduplicate") => "删除重复行",
                        Some("merge_same") => "合并相同单元格",
                        Some("sort_asc") => "升序排序",
                        Some("sort_desc") => "降序排序",
                        Some("highlight_duplicates") => "添加重复值条件格式",
                        _ => return Ok(None),
                    }
                };
                let (r1, c1, r2, c2) = match args.get("range") {
                    Some(value) => {
                        let range = value.as_str().ok_or("区域格式无效")?;
                        match name {
                            "style_range" => checked_ai_style_range(range),
                            "data_operation" => checked_ai_data_range(args),
                            _ => checked_ai_range(range),
                        }
                        .ok_or("区域地址无效")?
                    }
                    None if name == "data_operation" => self.sel_rect(),
                    None if name == "style_range" => return Err("设置样式需要指定区域".into()),
                    None => return Err("填充公式需要指定区域".into()),
                };
                let (r1, c1, r2, c2) = if name == "data_operation" {
                    data_bounds(sheet, (r1, c1, r2, c2), args["op"].as_str().unwrap_or(""))
                } else {
                    (r1, c1, r2, c2)
                };
                let range = range_label((r1, c1), (r2, c2));
                if matches!(args["op"].as_str(), Some("sort_asc" | "sort_desc")) {
                    ai_sort_key(args, c1, c2)?;
                }
                if name == "fill_formula_range" {
                    if u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1) > 50_000 {
                        return Err("公式填充区域超过 50000 格".into());
                    }
                    if !self.ai.cfg.confirm_blank_writes
                        && args.get("format").is_none()
                        && !sheetcore::sync::iter_sheet_rect(sheet, (r1, c1, r2, c2))
                            .any(|(_, v)| !v.is_blank())
                    {
                        return Ok(None);
                    }
                }
                if name == "style_range" {
                    let _ = ai_style_modifier(args, (r1, c1, r2, c2)).map_err(|(_, err)| {
                        err["error"].as_str().unwrap_or("无效的样式").to_owned()
                    })?;
                }
                args["range"] = json!(range);
                format!("{action} · {}!{range}", sheet.name)
            }
        };
        if !self.ai_call_requires_confirmation_in_mode(call, mode) {
            return Ok(None);
        }
        Ok(Some(label))
    }

    pub(super) fn merge_same_preview(
        &self,
        idx: usize,
        rect: CellRect,
    ) -> Result<(AiPendingPreview, usize), &'static str> {
        let sheet = self.wb.sheet(idx);
        let mut rects = Vec::new();
        let mut cells = Vec::new();
        let mut removed = 0usize;
        self.visit_same_cell_runs(idx, rect, |(first, col, last, _)| {
            removed += (last - first) as usize;
            if rects.len() < MAX_PREVIEW_RECTS {
                rects.push((first, col, last, col));
            }
            for row in (first + 1..=last).take(DIFF_SAMPLE - cells.len()) {
                let before = sheet
                    .get(row, col)
                    .map(|v| raw_cell_visible(&v, self.wb.is_formula_hidden(idx, row, col)))
                    .unwrap_or_default();
                cells.push((
                    row,
                    col,
                    before,
                    format!("合并至 {}", cell_name(first, col)),
                ));
            }
        })?;
        Ok((
            AiPendingPreview {
                sheet_idx: idx,
                rects,
                cells,
            },
            removed,
        ))
    }

    pub(super) fn preview_cells_in(
        wb: &sheetcore::Workbook,
        idx: usize,
        args: &JsonValue,
    ) -> Option<AiPendingPreview> {
        let sheet = wb.sheet(idx);
        let mut rects = Vec::new();
        let mut cells = Vec::new();
        let before = |r, c| {
            sheet
                .get(r, c)
                .map(|cell| raw_cell_visible(&cell, wb.is_formula_hidden(idx, r, c)))
                .unwrap_or_default()
        };
        let mut updates = std::collections::BTreeMap::new();
        for edit in args["edits"].as_array()? {
            let edit = ParsedEdit::parse(edit).ok()?;
            let (r, c) = (edit.row, edit.col);
            let (cell, style, rich_runs) = updates.entry((r, c)).or_insert_with(|| {
                (
                    before(r, c),
                    wb.styles.get(sheet.style_of(r, c)).clone(),
                    sheet.rich.get(&(r, c)).cloned(),
                )
            });
            if let Some(value) = &edit.cell {
                *cell = raw_cell(value);
                *rich_runs = edit.rich_runs.clone();
            }
            edit.apply_style(style);
        }
        for ((r, c), (mut new, mut style, after_rich)) in updates {
            style.fill_pattern = normalize_pattern(style.fill_pattern);
            let mut old = before(r, c);
            let before_rich = sheet.rich.get(&(r, c));
            if before_rich != after_rich.as_ref() {
                let same_len_both = before_rich.is_some()
                    && after_rich.is_some()
                    && before_rich.map(Vec::len) == after_rich.as_ref().map(Vec::len)
                    && old == new;
                if let Some(runs) = before_rich {
                    if same_len_both {
                        old.push_str(&format!(" [原富文本 {} 段]", runs.len()));
                    } else {
                        old.push_str(&format!(" [富文本 {} 段]", runs.len()));
                    }
                }
                if let Some(runs) = after_rich.as_ref() {
                    new.push_str(&format!(" [富文本 {} 段]", runs.len()));
                }
            } else if let Some(runs) = after_rich.as_ref()
                && old != new
            {
                new.push_str(&format!(" [富文本 {} 段]", runs.len()));
            }
            let initial = wb.styles.get(sheet.style_of(r, c));
            describe_style_change(initial, &style, &mut old, &mut new);
            if old != new {
                rects.push((r, c, r, c));
                if cells.len() < DIFF_SAMPLE {
                    cells.push((r, c, old, new));
                }
            }
        }
        Some(AiPendingPreview {
            sheet_idx: idx,
            rects: cap_preview_rects(rects),
            cells,
        })
    }

    /// 构建待确认 AI 工具调用的网格可视化预览（高亮受影响区域与修改前后值对比）。
    pub(crate) fn build_ai_pending_preview(&self, call: &ToolCallSpec) -> Option<AiPendingPreview> {
        if workbook_commands::TOOLS.contains(&call.name.as_str()) {
            return self
                .stage_ai_workbook_command(call)
                .ok()
                .map(|(_, preview)| preview);
        }
        let args = &call.arguments;
        if call.name == "manage_sheet" {
            let name = args["name"].as_str()?;
            let (before, after) = match args["op"].as_str()? {
                "create" => (String::new(), name.to_owned()),
                "rename" => (name.to_owned(), args["new_name"].as_str()?.to_owned()),
                _ => return None,
            };
            return Some(AiPendingPreview {
                sheet_idx: self.sheet_idx,
                rects: vec![],
                cells: vec![(0, 0, before, after)],
            });
        }
        let idx = self.resolve_sheet_index(args["sheet"].as_str())?;
        let sheet = self.wb.sheet(idx);
        let mut rects = Vec::new();
        let mut cells = Vec::new();
        let before = |r, c| {
            sheet
                .get(r, c)
                .map(|cell| raw_cell_visible(&cell, self.wb.is_formula_hidden(idx, r, c)))
                .unwrap_or_default()
        };
        match call.name.as_str() {
            "style_range" => {
                let rect = checked_ai_style_range(args["range"].as_str()?)?;
                let (r1, c1, r2, c2) = rect;
                let modify = ai_style_modifier(args, rect).ok()?;
                let mut sampled = 0;
                let mut rects_overflow = false;
                for (lo, hi) in crate::visible_row_intervals_in_range(&sheet.hidden_rows, r1, r2) {
                    if rects.len() < MAX_PREVIEW_RECTS {
                        rects.push((lo, c1, hi, c2));
                    } else {
                        rects_overflow = true;
                    }
                    if sampled == DIFF_SAMPLE {
                        if rects_overflow {
                            break;
                        }
                        continue;
                    }
                    'bands: for r in lo..=hi {
                        for c in c1..=c2 {
                            let old = self.wb.styles.get(sheet.style_of(r, c));
                            let mut new = old.clone();
                            modify(&mut new, r, c);
                            new.fill_pattern = normalize_pattern(new.fill_pattern);
                            if old != &new {
                                let (mut initial, mut changed) = (String::new(), String::new());
                                describe_style_change(old, &new, &mut initial, &mut changed);
                                cells.push((r, c, initial, changed));
                            }
                            sampled += 1;
                            if sampled == DIFF_SAMPLE {
                                break 'bands;
                            }
                        }
                    }
                }
                if rects_overflow {
                    rects = vec![(r1, c1, r2, c2)];
                }
            }
            "set_cells" => return Self::preview_cells_in(&self.wb, idx, args),
            "manage_comments" => return comment_plan::preview(self, idx, args),
            "fill_formula_range" => {
                let rect = checked_ai_range(args["range"].as_str()?)?;
                let body = args["top_left_formula"].as_str()?.trim();
                let body = body.strip_prefix('=').unwrap_or(body);
                let mut formulas = refs::FillFormulas::default();
                rects.push(rect);
                let mut inspected = 0usize;
                'rows: for r in rect.0..=rect.2 {
                    for c in rect.1..=rect.3 {
                        if inspected >= FILL_FORMULA_PREVIEW_INSPECT_CAP {
                            break 'rows;
                        }
                        inspected += 1;
                        let mut old = before(r, c);
                        let mut after = format!(
                            "={}",
                            formulas.translate(body, i64::from(r - rect.0), i64::from(c - rect.1))
                        );
                        if let Some(fmt) = args["format"].as_str() {
                            let prev = &self.wb.styles.get(sheet.style_of(r, c)).format;
                            if fmt != prev {
                                let prev_lbl = if prev.is_empty() {
                                    "常规格式".to_string()
                                } else {
                                    format!("数字格式 {prev}")
                                };
                                let next_lbl = if fmt.is_empty() {
                                    "常规格式".to_string()
                                } else {
                                    format!("数字格式 {fmt}")
                                };
                                old.push_str(&format!(" [{prev_lbl}]"));
                                after.push_str(&format!(" [{next_lbl}]"));
                            }
                        }
                        if old != after {
                            cells.push((r, c, old, after));
                        }
                        if cells.len() == DIFF_SAMPLE {
                            break 'rows;
                        }
                    }
                }
            }
            "data_operation" => {
                let op = args["op"].as_str()?;
                let rect = data_bounds(sheet, checked_ai_data_range(args)?, op);
                let (r1, c1, r2, c2) = rect;
                match op {
                    "highlight_duplicates" => {
                        rects.push(rect);
                        let count: usize = sheet.cf.blocks.iter().map(|b| b.rules.len()).sum();
                        cells.push((
                            r1,
                            c1,
                            format!("工作表有 {count} 条规则"),
                            format!("共 {} 条规则；追加重复值规则（浅红底、深红字）", count + 1),
                        ));
                    }
                    "sort_asc" | "sort_desc" | "deduplicate" => {
                        return reorder_preview(
                            Some(&self.wb),
                            sheet,
                            &self.wb.styles,
                            idx,
                            rect,
                            op,
                            ai_sort_key(args, c1, c2).ok()?,
                        )
                        .ok();
                    }
                    "clear_contents" => {
                        let mut rects_overflow = false;
                        for (lo, hi) in
                            crate::visible_row_intervals_in_range(&sheet.hidden_rows, r1, r2)
                        {
                            if rects.len() < MAX_PREVIEW_RECTS {
                                rects.push((lo, c1, hi, c2));
                            } else {
                                rects_overflow = true;
                            }
                            if cells.len() == DIFF_SAMPLE {
                                if rects_overflow {
                                    break;
                                }
                                continue;
                            }
                            for (k, cell) in sheet
                                .iter_rect((lo, c1, hi, c2))
                                .filter(|(_, c)| !c.is_blank())
                                .take(DIFF_SAMPLE - cells.len())
                            {
                                cells.push((
                                    k.row,
                                    k.col,
                                    raw_cell_visible(
                                        &cell,
                                        self.wb.is_formula_hidden(idx, k.row, k.col),
                                    ),
                                    String::new(),
                                ));
                            }
                        }
                        if rects_overflow {
                            rects = vec![(r1, c1, r2, c2)];
                        }
                    }
                    "merge_same" => return self.merge_same_preview(idx, rect).ok().map(|x| x.0),
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(AiPendingPreview {
            sheet_idx: idx,
            rects: cap_preview_rects(rects),
            cells,
        })
    }
}

#[cfg(test)]
mod perf_tests {
    use super::*;

    #[test]
    fn cap_preview_rects_coalesces_strips_and_bounds_fragmented_rects() {
        // Adjacent vertical rows in same column coalesce into 1 rect.
        let contiguous: Vec<CellRect> = (0..500).map(|r| (r, 0, r, 3)).collect();
        let coalesced = cap_preview_rects(contiguous);
        assert_eq!(coalesced, vec![(0, 0, 499, 3)]);

        // 600 non-adjacent alternating rows (e.g. filtered sheet) cap <= MAX_PREVIEW_RECTS.
        let fragmented: Vec<CellRect> = (0..600).map(|i| (i * 2, 0, i * 2, 2)).collect();
        let capped = cap_preview_rects(fragmented);
        assert!(
            capped.len() <= MAX_PREVIEW_RECTS,
            "capped rects len {} exceeded {}",
            capped.len(),
            MAX_PREVIEW_RECTS
        );
        assert_eq!(capped.last().copied().unwrap().2, 1198);
    }

    #[test]
    fn h9_ai_confirmation_preview_redacts_hidden_formulas() {
        let _env = crate::test_env::TestEnv::new("h9-ai-confirm-preview");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let hidden_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            hidden: true,
            locked: false,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(20.0), formula: Some("=SECRET_ROW1*2".into()) });
            sh.set_style(0, 0, hidden_sid);
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: Some("=VISIBLE_ROW2+1".into()) });
            sh.protection = Some(sheetcore::protection::SheetProtection::default());
        }

        let assert_no_secret = |label: &str, preview: AiPendingPreview| {
            let dump = format!("{:?}", preview.cells);
            assert!(
                !dump.contains("SECRET_ROW1"),
                "{label} leaked hidden formula: {dump}"
            );
        };

        // 1) set_cells preview
        let p_set = app
            .build_ai_pending_preview(&ToolCallSpec {
                name: "set_cells".into(),
                arguments: json!({"edits": [{"cell": "A1", "value": "99"}]}),
            })
            .expect("set_cells preview");
        assert_no_secret("set_cells", p_set);

        // 2) fill_formula_range preview
        let p_fill = app
            .build_ai_pending_preview(&ToolCallSpec {
                name: "fill_formula_range".into(),
                arguments: json!({"range": "A1:A2", "top_left_formula": "=1+1"}),
            })
            .expect("fill_formula_range preview");
        assert_no_secret("fill_formula_range", p_fill);

        // 3) clear_contents preview
        let p_clear = app
            .build_ai_pending_preview(&ToolCallSpec {
                name: "data_operation".into(),
                arguments: json!({"op": "clear_contents", "range": "A1:A2"}),
            })
            .expect("clear_contents preview");
        assert_no_secret("clear_contents", p_clear);

        // 4) sort_asc (reorder_preview) redacts both old and moved hidden formulas
        let p_sort = app
            .build_ai_pending_preview(&ToolCallSpec {
                name: "data_operation".into(),
                arguments: json!({"op": "sort_asc", "range": "A1:A2", "sort_col": "A"}),
            })
            .expect("sort_asc preview");
        assert_no_secret("sort_asc", p_sort);
    }
}
