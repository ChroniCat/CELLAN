//! 共用的只读规划。自动、手选源列与拖拽提供相同的目标保护和逐行反馈。
use super::*;
use crate::{
    layout::HiddenIndices,
    sync::{MAX_COLS, MAX_ROWS},
};

#[derive(Default)]
pub struct FlashFillOptions<'a> {
    /// 离散选区写入白名单。连续选区不展开成逐行集合。
    pub allowed_rows: Option<&'a HashSet<u32>>,
    /// 两遍扫描的已处理工作量和总工作量，返回 false 取消整份计划。
    pub progress: Option<&'a dyn Fn(u32, u32) -> bool>,
    pub candidate_index: usize,
}

impl FlashFillOptions<'_> {
    fn poll(&self, done: u32, total: u32) -> Result<(), String> {
        if (done % 256 == 0 || done == total) && self.progress.is_some_and(|f| !f(done, total)) {
            return Err("已取消智能填充".into());
        }
        Ok(())
    }

    fn includes(&self, row: u32) -> bool {
        self.allowed_rows.is_none_or(|rows| rows.contains(&row))
    }
}

/// 后台规划只捕获读取的数据和区域元信息。列存储与样式共享已有写时复制数据。
pub fn flash_fill_snapshot(sheet: &Sheet) -> Sheet {
    let mut snapshot = sheet.search_snapshot();
    snapshot.merges = sheet.merges.clone();
    snapshot.arrays = sheet.arrays.clone();
    snapshot.spilled = sheet.spilled.clone();
    snapshot.hidden_rows = sheet.hidden_rows.clone();
    snapshot.hidden_rows_user = sheet.hidden_rows_user.clone();
    snapshot.tables = sheet
        .tables
        .iter()
        .map(|t| crate::table::Table {
            range: t.range,
            header_row: t.header_row,
            totals_row: t.totals_row,
            ..Default::default()
        })
        .collect();
    snapshot
}

pub fn plan_flash_fill_in_workbook(
    wb: &Workbook,
    sheet_idx: usize,
    src_col: u32,
    dst_col: u32,
    r1: u32,
    r2: u32,
    aux_col: Option<u32>,
) -> Result<FlashFillPlan, String> {
    plan_flash_fill_in_workbook_with_options(
        wb,
        sheet_idx,
        src_col,
        dst_col,
        r1,
        r2,
        aux_col,
        None,
        None,
        Default::default(),
    )
}

pub fn plan_flash_fill_in_workbook_with_options(
    wb: &Workbook,
    sheet_idx: usize,
    src_col: u32,
    dst_col: u32,
    r1: u32,
    r2: u32,
    aux_col: Option<u32>,
    refined_examples: Option<&[u32]>,
    overwrite_rows: Option<&HashSet<u32>>,
    options: FlashFillOptions<'_>,
) -> Result<FlashFillPlan, String> {
    if sheet_idx >= wb.sheets.len() {
        return Err("工作表已不存在".into());
    }
    plan_explicit_flash_fill(
        &DisplayCtx::from_workbook(wb, sheet_idx),
        src_col,
        dst_col,
        r1,
        r2,
        aux_col,
        refined_examples,
        overwrite_rows,
        options,
    )
}

pub(super) fn plan_explicit_flash_fill(
    ctx: &DisplayCtx<'_>,
    src_col: u32,
    dst_col: u32,
    r1: u32,
    r2: u32,
    aux_col: Option<u32>,
    refined_examples: Option<&[u32]>,
    overwrite_rows: Option<&HashSet<u32>>,
    options: FlashFillOptions<'_>,
) -> Result<FlashFillPlan, String> {
    if src_col == dst_col || aux_col == Some(dst_col) {
        return Err("源列、辅助列不能与目标列相同".into());
    }
    if src_col >= MAX_COLS
        || dst_col >= MAX_COLS
        || aux_col.is_some_and(|c| c >= MAX_COLS)
        || r1 > r2
        || r2 >= MAX_ROWS
    {
        return Err("智能填充区域超出工作表范围".into());
    }
    let mut cols = vec![src_col];
    if let Some(aux) = aux_col.filter(|&c| c != src_col) {
        cols.push(aux);
    }
    let r2 = r2.min(
        ctx.sheet
            .used_bounds()
            .map_or(r1, |bounds| bounds.2.max(r1)),
    );
    plan_rows(
        ctx,
        dst_col,
        r1,
        r2,
        &[src_col],
        &cols,
        refined_examples,
        overwrite_rows,
        options,
    )
}

pub fn plan_auto_flash_fill_in_workbook(
    wb: &Workbook,
    sheet_idx: usize,
    sel_rect: (u32, u32, u32, u32),
    anchor: (u32, u32),
    refined_examples: Option<&[u32]>,
    overwrite_rows: Option<&HashSet<u32>>,
) -> Result<FlashFillPlan, String> {
    plan_auto_flash_fill_with_options(
        wb,
        sheet_idx,
        sel_rect,
        anchor,
        refined_examples,
        overwrite_rows,
        Default::default(),
    )
}

pub fn plan_auto_flash_fill_with_options(
    wb: &Workbook,
    sheet_idx: usize,
    sel_rect: (u32, u32, u32, u32),
    anchor: (u32, u32),
    refined_examples: Option<&[u32]>,
    overwrite_rows: Option<&HashSet<u32>>,
    options: FlashFillOptions<'_>,
) -> Result<FlashFillPlan, String> {
    if sheet_idx >= wb.sheets.len() {
        return Err("工作表已不存在".into());
    }
    plan_auto_flash_fill_ctx(
        &DisplayCtx::from_workbook(wb, sheet_idx),
        sel_rect,
        anchor,
        refined_examples,
        overwrite_rows,
        options,
    )
}

fn hidden(sheet: &Sheet, r: u32) -> bool {
    sheet.hidden_rows.contains(&r) || sheet.hidden_rows_user.contains(&r)
}

// 以当前矩形内实际有内容的可见行为分母。顶部空行、隐藏行和旁列的远端内容
// 都不应让完整的源列看起来像只填过几个示例的目标列。
fn target_column(
    ctx: &DisplayCtx<'_>,
    rect: (u32, u32, u32, u32),
    anchor_col: u32,
    options: &FlashFillOptions<'_>,
) -> Result<u32, String> {
    let (r1, c1, _, c2) = rect;
    if c1 == c2 {
        return Ok(c1);
    }
    let mut counts = vec![0u32; (c2 - c1 + 1) as usize];
    let mut data_rows = 0;
    let mut previous_row = None;
    for (i, (key, _)) in ctx.sheet.iter_rect_views(rect).enumerate() {
        if i % 1024 == 0 {
            options.poll(0, 1)?;
        }
        if hidden(ctx.sheet, key.row) || !ctx.is_non_empty(key.row, key.col) {
            continue;
        }
        if previous_row != Some(key.row) {
            data_rows += 1;
            previous_row = Some(key.row);
        }
        counts[(key.col - c1) as usize] += 1;
    }
    if data_rows == 0 {
        return Err("选区内没有可用于智能填充的可见数据".into());
    }
    let candidates = std::iter::once(anchor_col)
        .chain((c1..=c2).rev())
        .filter(|c| (c1..=c2).contains(c));
    let count = |c: u32| counts[(c - c1) as usize];
    if let Some(c) = candidates
        .clone()
        .find(|&c| count(c) > 0 && count(c) < data_rows)
    {
        return Ok(c);
    }
    if r1 > 0 && !hidden(ctx.sheet, r1 - 1) {
        if let Some(c) = candidates
            .clone()
            .find(|&c| count(c) == 0 && ctx.is_non_empty(r1 - 1, c))
        {
            return Ok(c);
        }
    }
    Ok(if (c1..=c2).contains(&anchor_col) {
        anchor_col
    } else {
        c2
    })
}

pub(super) fn plan_auto_flash_fill_ctx(
    ctx: &DisplayCtx<'_>,
    sel_rect: (u32, u32, u32, u32),
    anchor: (u32, u32),
    refined_examples: Option<&[u32]>,
    overwrite_rows: Option<&HashSet<u32>>,
    options: FlashFillOptions<'_>,
) -> Result<FlashFillPlan, String> {
    let (sr1, sc1, sr2, sc2) = sel_rect;
    if sr1 > sr2
        || sc1 > sc2
        || sr2 >= MAX_ROWS
        || sc2 >= MAX_COLS
        || anchor.0 >= MAX_ROWS
        || anchor.1 >= MAX_COLS
    {
        return Err("智能填充区域超出工作表范围".into());
    }
    options.poll(0, 1)?;
    let Some((_, _, last_row, last_col)) = ctx.sheet.used_bounds() else {
        return Err("相邻列没有可用于智能填充的源数据".into());
    };
    let explicit = sr2 > sr1 || sc1 != sc2 || options.allowed_rows.is_some();
    let end = sr2.min(last_row.max(sr1));
    let dst_col = if refined_examples.is_some() {
        anchor.1
    } else {
        target_column(ctx, (sr1, sc1, end, sc2), anchor.1, &options)?
    };
    // 多行选区按范围查找已有值，单格按光标上下文。用户明确框选的非相邻列也加入候选。
    let top = if explicit {
        sr1.saturating_sub(1)
    } else {
        anchor.0.saturating_sub(1)
    };
    let bottom = if explicit {
        end
    } else {
        (anchor.0 + 1).min(MAX_ROWS - 1)
    };
    let populated = |c| {
        c <= last_col
            && ctx
                .sheet
                .iter_rect_views((top, c, bottom, c))
                .any(|(key, _)| !hidden(ctx.sheet, key.row) && ctx.is_non_empty(key.row, c))
    };
    let mut cols = Vec::new();
    if sc1 != sc2 {
        for c in sc1..=sc2.min(last_col) {
            if c != dst_col && populated(c) {
                cols.push(c);
            }
        }
    }
    if sc1 == sc2 {
        for (step, max) in [(-1i32, 16), (1, 8)] {
            let mut found = false;
            for dist in 1..=max {
                let Some(c) = dst_col
                    .checked_add_signed(step * dist)
                    .filter(|&c| c < MAX_COLS)
                else {
                    break;
                };
                if populated(c) {
                    cols.push(c);
                    found = true;
                } else if found {
                    break;
                }
            }
        }
    }
    if cols.is_empty() {
        return Err("相邻列没有可用于智能填充的源数据".into());
    }
    cols.sort_unstable();
    let mut ordered = cols.clone();
    ordered.sort_unstable_by_key(|&col| (col.abs_diff(dst_col), col > dst_col));
    let (r1, r2) = if explicit {
        (sr1, end)
    } else {
        let has_src = |r| cols.iter().any(|&c| ctx.is_non_empty(r, c));
        let (mut lo, mut hi) = (anchor.0, anchor.0);
        while lo > 0 && has_src(lo - 1) {
            lo -= 1;
            if (anchor.0 - lo) % 256 == 0 {
                options.poll(0, 1)?;
            }
        }
        while hi < last_row && has_src(hi + 1) {
            hi += 1;
            if (hi - lo) % 256 == 0 {
                options.poll(0, 1)?;
            }
        }
        if lo == hi {
            return Err("连续数据不足两行，无法执行智能填充".into());
        }
        (lo, hi)
    };
    plan_rows(
        ctx,
        dst_col,
        r1,
        r2,
        &ordered,
        &cols,
        refined_examples,
        overwrite_rows,
        options,
    )
}

fn is_summary_label(text: &str) -> bool {
    let label = text.trim().trim_end_matches(['：', ':']).trim();
    matches!(
        label,
        "合计" | "总计" | "小计" | "汇总" | "本页合计" | "本月合计" | "本年累计"
    ) || ["total", "subtotal", "grand total"]
        .iter()
        .any(|s| label.eq_ignore_ascii_case(s))
}

fn looks_like_heading(
    ctx: &DisplayCtx<'_>,
    row: u32,
    data_row: u32,
    col: u32,
    blank_target: bool,
) -> bool {
    if row >= data_row {
        return false;
    }
    if let Some(styles) = ctx.styles {
        let head = styles.get(ctx.sheet.style_of(row, col));
        let data = styles.get(ctx.sheet.style_of(data_row, col));
        if (head.bold && !data.bold) || (head.fill.is_some() && data.fill.is_none()) {
            return true;
        }
    }
    let head = ctx.text(row, col);
    let sample = ctx.text(data_row, col);
    if head.is_empty() || sample.is_empty() {
        return false;
    }
    if matches!(
        head.trim(),
        "姓名"
            | "名称"
            | "部门"
            | "地址"
            | "电话"
            | "手机"
            | "手机号"
            | "手机号码"
            | "身份证号"
            | "身份证号码"
            | "邮箱"
            | "电子邮箱"
            | "日期"
            | "金额"
            | "编号"
            | "项目"
            | "备注"
            | "原始数据"
            | "原文"
            | "姓名-部门"
    ) {
        return true;
    }
    if !blank_target {
        return false;
    }
    let has_digits = |s: &str| s.chars().any(|c| c.is_ascii_digit());
    let has_separator = |s: &str| s.chars().any(is_punct_delim);
    (has_digits(&sample) && !has_digits(&head)) || (has_separator(&sample) && !has_separator(&head))
}

struct TargetGuard<'a> {
    sheet: &'a Sheet,
    dst: u32,
    arrays: HiddenIndices,
    table_boundaries: HashSet<u32>,
}

impl<'a> TargetGuard<'a> {
    fn new(sheet: &'a Sheet, dst: u32, sources: &[u32]) -> Self {
        let arrays = HiddenIndices::from_intervals(sheet.arrays.iter().filter_map(
            |&(_, (top, left, bottom, right))| {
                (left <= dst && dst <= right).then_some((top, bottom))
            },
        ));
        let mut table_boundaries = HashSet::new();
        for table in &sheet.tables {
            let (top, left, bottom, right) = table.range;
            let in_table = |c: u32| left <= c && c <= right;
            if in_table(dst) || sources.iter().any(|&c| in_table(c)) {
                if table.header_row {
                    table_boundaries.insert(top);
                }
                if table.totals_row {
                    table_boundaries.insert(bottom);
                }
            }
        }
        Self {
            sheet,
            dst,
            arrays,
            table_boundaries,
        }
    }

    fn protected(&self, r: u32) -> bool {
        let input = self.sheet.input_state(r, self.dst);
        input.is_formula()
            || input.is_spill_tail()
            || self.arrays.contains(&r)
            || self.sheet.merge_at(r, self.dst).is_some()
    }

    fn empty(&self, ctx: &DisplayCtx<'_>, row: u32) -> bool {
        let input = self.sheet.input_state(row, self.dst);
        // 无工作簿的旧 API 以空文本作为空位。真实工作簿中保留所有已有输入。
        input.is_empty()
            || (ctx.styles.is_none()
                && input.is_literal()
                && input
                    .input
                    .is_some_and(|cell| matches!(&cell.value, Value::Text(t) if t.is_empty())))
    }

    fn example(
        &self,
        ctx: &DisplayCtx<'_>,
        r: u32,
        primary: u32,
        sources: &[u32],
    ) -> Option<(u32, String, String)> {
        if r >= MAX_ROWS
            || hidden(self.sheet, r)
            || self.table_boundaries.contains(&r)
            || self.protected(r)
            || !self.sheet.input_state(r, self.dst).is_literal()
        {
            return None;
        }
        let dst = ctx.text(r, self.dst);
        if dst.trim().is_empty()
            || !sources.iter().any(|&c| ctx.is_non_empty(r, c))
            || sources.iter().any(|&c| is_summary_label(&ctx.text(r, c)))
        {
            return None;
        }
        Some((r, ctx.text(r, primary), dst))
    }
}

fn plan_rows(
    ctx: &DisplayCtx<'_>,
    dst_col: u32,
    r1: u32,
    r2: u32,
    ordered: &[u32],
    cols: &[u32],
    refined: Option<&[u32]>,
    overwrite: Option<&HashSet<u32>>,
    options: FlashFillOptions<'_>,
) -> Result<FlashFillPlan, String> {
    let count = r2 - r1 + 1;
    let primary = ordered[0];
    let guard = TargetGuard::new(ctx.sheet, dst_col, cols);
    let mut examples = Vec::new();
    let mut sample_rows = Vec::with_capacity(24);
    let mut seen = 0u64;
    let mut first_src = None;
    let has_src = |r| cols.iter().any(|&c| ctx.is_non_empty(r, c));
    let can_overwrite = |r| overwrite.is_some_and(|rows| rows.contains(&r));
    let summary = |r| {
        guard.table_boundaries.contains(&r)
            || cols.iter().any(|&c| is_summary_label(&ctx.text(r, c)))
    };
    if let Some(rows) = refined {
        for (i, &r) in rows.iter().enumerate() {
            if i % 256 == 0 {
                options.poll(0, 1)?;
            }
            if let Some(example) = guard.example(ctx, r, primary, cols) {
                examples.push(example);
            }
        }
    }
    for r in r1..=r2 {
        options.poll(r - r1, 2 * count)?;
        if !options.includes(r) || hidden(ctx.sheet, r) || guard.table_boundaries.contains(&r) {
            continue;
        }
        if first_src.is_none() && has_src(r) {
            first_src = Some(r);
        }
        let empty = guard.empty(ctx, r);
        if refined.is_none() && !empty && !can_overwrite(r) {
            if let Some(example) = guard.example(ctx, r, primary, cols) {
                examples.push(example);
            }
        } else if (empty || can_overwrite(r)) && !guard.protected(r) && has_src(r) && !summary(r) {
            // 固定种子蓄水池抽样，避免前 24 行模板相同掩盖后面的变化。
            seen += 1;
            if sample_rows.len() < 24 {
                sample_rows.push(r);
            } else {
                let slot = (seen.wrapping_mul(0x9e3779b97f4a7c15) >> 32) % seen;
                if slot < 24 {
                    sample_rows[slot as usize] = r;
                }
            }
        }
    }
    if refined.is_none() && examples.is_empty() && r1 > 0 {
        if let Some(example) = guard.example(ctx, r1 - 1, primary, cols) {
            examples.push(example);
        }
    }
    if examples.is_empty() {
        return Err("请先在目标列输入至少 1 个示例，再按 Ctrl+E".into());
    }
    // 仅在首行有表头证据时排除，保留互相矛盾的真实示例，避免按最后一条误填整列。
    let mut header = None;
    if let Some(top) = first_src {
        let data = examples.iter().find(|e| e.0 > top);
        if let Some((row, _, _)) = data {
            if (refined.is_none() || !examples.iter().any(|e| e.0 == top))
                && (looks_like_heading(ctx, top, *row, primary, guard.empty(ctx, top))
                    || (examples.first().is_some_and(|e| e.0 == top)
                        && looks_like_heading(ctx, top, *row, dst_col, false)))
            {
                header = Some(top);
                examples.retain(|e| e.0 != top);
                sample_rows.retain(|&r| r != top);
            }
        }
    }
    if options.progress.is_some_and(|f| !f(count, 2 * count)) {
        return Err("已取消智能填充".into());
    }
    let ranked = infer_ranked_candidates(
        ctx,
        &examples,
        ordered,
        cols,
        primary,
        dst_col,
        &sample_rows,
    );
    if ranked.is_empty() {
        return Err("从已有示例推不出一致的规则，请检查示例或再补一行后按 Ctrl+E".into());
    }
    let candidates = ranked
        .iter()
        .map(|(col, rule)| {
            if cols.len() > 1 && !rule.uses_multiple_cols() {
                format!("{} 列 · {}", crate::model::col_label(*col), rule.label())
            } else {
                rule.label()
            }
        })
        .collect();
    let Some((source, rule)) = ranked.into_iter().nth(options.candidate_index) else {
        return Err("所选规则已失效，请重新执行智能填充".into());
    };
    let mut example_rows: Vec<_> = examples.iter().map(|e| e.0).collect();
    example_rows.sort_unstable();
    example_rows.dedup();
    let (numeric, date_fmt) = inspect_example_typing(ctx, dst_col, &example_rows);
    let mut plan = FlashFillPlan {
        rule,
        dst_col,
        r1,
        r2,
        example_rows,
        writes: Vec::new(),
        candidates,
        candidate_index: options.candidate_index,
        skipped_hidden: 0,
        skipped_protected: 0,
        skipped_summary: 0,
        unmatched: 0,
        first_unmatched: None,
        unmatched_rows: Vec::new(),
    };
    let multi = plan.rule.uses_multiple_cols();
    for r in r1..=r2 {
        options.poll(count + (r - r1), 2 * count)?;
        if !options.includes(r) {
            continue;
        }
        if hidden(ctx.sheet, r) {
            plan.skipped_hidden += 1;
            continue;
        }
        if Some(r) == header || guard.table_boundaries.contains(&r) {
            plan.skipped_summary += 1;
            continue;
        }
        if guard.protected(r) {
            plan.skipped_protected += 1;
            continue;
        }
        let replace = can_overwrite(r);
        if !replace && !guard.empty(ctx, r) {
            if !ctx.is_non_empty(r, dst_col) {
                plan.skipped_protected += 1;
            }
            continue;
        }
        if replace && plan.example_rows.binary_search(&r).is_ok() {
            continue;
        }
        let src = ctx.text(r, source);
        if src.trim().is_empty() && !has_src(r) {
            continue;
        }
        if summary(r) {
            plan.skipped_summary += 1;
            continue;
        }
        let out = if !multi && src.trim().is_empty() {
            String::new()
        } else {
            plan.rule.apply_ctx(&src, ctx, r)
        };
        if out.trim().is_empty() {
            plan.unmatched += 1;
            plan.unmatched_rows.push(r);
            plan.first_unmatched.get_or_insert(r);
            continue;
        }
        if out.encode_utf16().count() > 32_767 {
            return Err(format!(
                "第 {} 行的智能填充结果超过单元格长度限制，未写入任何内容",
                r + 1
            ));
        }
        let (cell, auto_format) =
            build_typed_cell(&out, ctx, dst_col, r, numeric, date_fmt.as_deref());
        if replace
            && ctx.sheet.authored_input(r, dst_col).as_deref() == Some(&cell)
            && auto_format.as_ref().is_none_or(|fmt| {
                ctx.styles
                    .is_some_and(|styles| styles.get(ctx.sheet.style_of(r, dst_col)).format == *fmt)
            })
        {
            continue;
        }
        plan.writes.push(FlashFillWrite {
            row: r,
            col: dst_col,
            text: out,
            cell,
            auto_format,
        });
    }
    options.poll(2 * count, 2 * count)?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CellRef;

    fn literal(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }

    fn workbook(rows: &[&str], dst: u32) -> Workbook {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for (idx, s) in rows.iter().enumerate() {
            sh.set(idx as u32, 0, literal(s));
        }
        sh.set(0, dst, literal("研发"));
        wb
    }

    #[test]
    fn flash_fill_disconnected_columns_empty_selection_and_full_column() {
        let mut wb = Workbook::new_blank();
        let rect = (0, 0, 2, 2);
        assert!(plan_auto_flash_fill_in_workbook(&wb, 0, rect, (0, 0), None, None).is_err());
        wb.sheet_mut(0).set(8, 5, literal("远处"));
        assert!(plan_auto_flash_fill_in_workbook(&wb, 0, rect, (0, 0), None, None).is_err());
        let mut wb = workbook(&["张三-研发", "王五-采购", "李四-财务"], 2);
        for (rect, anchor) in [
            ((0, 0, 2, 2), (0, 0)),
            ((0, 2, MAX_ROWS - 1, 2), (0, 2)),
            ((1, 2, 1, 2), (1, 2)),
        ] {
            let plan = plan_auto_flash_fill_in_workbook(&wb, 0, rect, anchor, None, None).unwrap();
            assert_eq!((plan.dst_col, plan.r2), (2, 2));
            assert_eq!(
                plan.writes
                    .iter()
                    .map(|w| w.text.as_str())
                    .collect::<Vec<_>>(),
                ["采购", "财务"]
            );
        }
        wb.sheet_mut(0).hidden_rows.insert(1);
        let plan = plan_auto_flash_fill_in_workbook(&wb, 0, rect, (0, 0), None, None).unwrap();
        assert_eq!(plan.dst_col, 2);
        assert_eq!(plan.writes.len(), 1);
        assert_eq!(plan.writes[0].row, 2);
    }

    #[test]
    fn flash_fill_protects_hidden_formulas_arrays_spills_merges_and_summaries() {
        let mut wb = workbook(
            &[
                "张三-研发",
                "李四-财务",
                "工号-丙",
                "工号-丁",
                "工号-戊",
                "工号-己",
                "工号-庚",
                "工号-辛",
                "工号-壬",
                "合计",
                "缺少分隔符",
                "小计",
            ],
            1,
        );
        let sheet = wb.sheet_mut(0);
        sheet.hidden_rows.insert(2);
        sheet.hidden_rows_user.insert(3);
        sheet.set(
            4,
            1,
            Cell {
                value: Value::Text("".into()),
                formula: Some("=\"\"".into()),
            },
        );
        sheet.set(
            5,
            1,
            Cell {
                value: Value::Text("别的结果".into()),
                formula: Some("=A6".into()),
            },
        );
        sheet.spilled.insert(CellRef::new(6, 1));
        sheet.merge_range(7, 1, 7, 2);
        sheet.arrays.push((CellRef::new(8, 1), (8, 1, 8, 2)));
        let mut snapshot = Workbook::new_blank();
        snapshot.sheets[0] = flash_fill_snapshot(wb.sheet(0));
        for source in [&wb, &snapshot] {
            let auto =
                plan_auto_flash_fill_in_workbook(source, 0, (1, 1, 1, 1), (1, 1), None, None)
                    .unwrap();
            let explicit = plan_flash_fill_in_workbook(source, 0, 0, 1, 0, 11, None).unwrap();
            let refine = plan_auto_flash_fill_in_workbook(
                source,
                0,
                (0, 1, 11, 1),
                (0, 1),
                Some(&[0]),
                Some(&(1..=11).collect()),
            )
            .unwrap();
            for plan in [auto, explicit, refine] {
                assert_eq!(plan.example_rows, [0]);
                assert_eq!(plan.writes.len(), 1);
                assert_eq!(
                    (plan.writes[0].row, plan.writes[0].text.as_str()),
                    (1, "财务")
                );
                assert_eq!(
                    (
                        plan.skipped_hidden,
                        plan.skipped_protected,
                        plan.skipped_summary
                    ),
                    (2, 5, 2)
                );
                assert_eq!((plan.unmatched, plan.first_unmatched), (1, Some(10)));
                assert_eq!(plan.unmatched_rows, [10]);
            }
        }
    }

    #[test]
    fn flash_fill_header_and_discrete_rows_borrow_only_real_examples() {
        let mut wb = workbook(
            &[
                "姓名-部门",
                "张三-研发",
                "李四-采购",
                "陈五-测试",
                "赵六-仓库",
            ],
            1,
        );
        wb.sheet_mut(0).set(0, 1, literal("部门"));
        wb.sheet_mut(0).set(1, 1, literal("研发"));
        let plan =
            plan_auto_flash_fill_in_workbook(&wb, 0, (0, 1, 4, 1), (0, 1), None, None).unwrap();
        assert_eq!(plan.example_rows, [1]);
        assert_eq!(plan.skipped_summary, 1);
        assert_eq!(plan.writes.len(), 3);
        let allowed = HashSet::from([2, 4]);
        for refined in [None, Some(&[1][..])] {
            let plan = plan_auto_flash_fill_with_options(
                &wb,
                0,
                (2, 1, 4, 1),
                (2, 1),
                refined,
                None,
                FlashFillOptions {
                    allowed_rows: Some(&allowed),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(plan.example_rows, [1]);
            assert_eq!(
                plan.writes.iter().map(|w| w.row).collect::<Vec<_>>(),
                [2, 4]
            );
        }
    }

    #[test]
    fn flash_fill_single_row_multiple_columns_and_retry_stay_in_bounds() {
        let mut wb = Workbook::new_blank();
        let sheet = wb.sheet_mut(0);
        sheet.set(3, 0, literal("姓名-部门"));
        sheet.set(4, 0, literal("张三-研发"));
        sheet.set(5, 0, literal("李四-财务"));
        sheet.set(6, 0, literal("王五-采购"));
        sheet.set(4, 2, literal("研发"));
        let row =
            plan_auto_flash_fill_in_workbook(&wb, 0, (5, 0, 5, 2), (5, 0), None, None).unwrap();
        assert_eq!(
            (row.r1, row.r2, row.dst_col, row.writes.len()),
            (5, 5, 2, 1)
        );
        let full =
            plan_auto_flash_fill_in_workbook(&wb, 0, (0, 0, 20, 2), (0, 0), None, None).unwrap();
        assert_eq!(
            (full.dst_col, full.skipped_summary, full.writes.len()),
            (2, 1, 2)
        );
        for w in &full.writes {
            wb.sheet_mut(0).set(w.row, w.col, w.cell.clone());
        }
        let retry = plan_auto_flash_fill_in_workbook(
            &wb,
            0,
            (0, 0, 20, 2),
            (4, 2),
            Some(&[4]),
            Some(&HashSet::from([5, 6])),
        )
        .unwrap();
        assert_eq!(retry.dst_col, 2);
        assert_eq!(retry.skipped_summary, 1);
        assert!(retry.writes.is_empty());
    }

    #[test]
    fn flash_fill_retry_compares_unrounded_underlying_value() {
        let mut wb = Workbook::new_blank();
        let sid = wb.styles.intern(crate::style::CellStyle {
            format: "0".into(),
            ..Default::default()
        }) as u16;
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, literal("金额100元"));
        sh.set(1, 0, literal("金额99元"));
        sh.set(
            0,
            1,
            Cell {
                value: Value::Number(100.0),
                formula: None,
            },
        );
        sh.set(
            1,
            1,
            Cell {
                value: Value::Number(99.49),
                formula: None,
            },
        );
        sh.set_style(1, 1, sid);
        assert_eq!(DisplayCtx::from_workbook(&wb, 0).text(1, 1), "99");
        let plan = plan_flash_fill_in_workbook_with_options(
            &wb,
            0,
            0,
            1,
            0,
            1,
            None,
            Some(&[0]),
            Some(&HashSet::from([1])),
            Default::default(),
        )
        .unwrap();
        assert_eq!(plan.writes.len(), 1);
        assert_eq!(plan.writes[0].cell.value, Value::Number(99.0));
    }

    #[test]
    fn flash_fill_does_not_truncate_long_ranges_and_cancels_before_commit() {
        let mut wb = workbook(&["张三-研发"], 1);
        for r in [49_999, 50_000, 50_001, 200_001] {
            wb.sheet_mut(0).set(r, 0, literal("李四-财务"));
        }
        let rect = (0, 1, MAX_ROWS - 1, 1);
        let plan = plan_auto_flash_fill_in_workbook(&wb, 0, rect, (0, 1), None, None).unwrap();
        assert_eq!(
            plan.writes.iter().map(|w| w.row).collect::<Vec<_>>(),
            [49_999, 50_000, 50_001, 200_001]
        );
        let result = plan_auto_flash_fill_with_options(
            &wb,
            0,
            rect,
            (0, 1),
            None,
            None,
            FlashFillOptions {
                progress: Some(&|done, total| done <= total / 2),
                ..Default::default()
            },
        );
        assert!(result.unwrap_err().contains("取消"));
        assert!(wb.sheet(0).input_state(50_001, 1).is_empty());
    }
}
