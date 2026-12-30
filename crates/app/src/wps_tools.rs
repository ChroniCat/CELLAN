//! WPS 高频效率工具与核心交互实现：
//! - 4 向智能填充（公式 `$` 保持、日期、中文星期/月份/季度、`第N组`/`A-001`）+ 自动填充选项切换
//! - 单元格/行/列自适应、按值筛选、聚光灯模式、拆分窗格
//! - 数据工具：高亮重复项、拒绝录入重复项、合并相同单元格
//! - 快捷填充日期/时间 (`Ctrl+;` / `Ctrl+Shift+;`) 与粘贴选项即时切换

use eframe::egui;
use sheetcore::cell_name;
use sheetcore::model::{Cell, Value};

use crate::fill_seq::{self, FillMode};
use crate::{LastFillState, LastPasteState, SheetApp};

pub(crate) mod drag_flash;

/// Restore saved inputs without materializing or clearing a formula's spill cache.
fn restore_option_cells(
    sh: &mut sheetcore::Sheet,
    cells: &[(u32, u32, Option<Cell>, u16)],
    declarations: &sheetcore::model::CellSet<sheetcore::model::CellRef>,
) {
    for &(r, c, ref input, sid) in cells {
        if let Some(cell) = input {
            let declared = declarations.contains(&sheetcore::model::CellRef::new(r, c));
            sh.set_with_dynamic_declaration(r, c, cell.clone(), declared);
        } else if sh.authored_input(r, c).is_some() {
            sh.remove(r, c);
        }
        sh.set_style(r, c, sid);
    }
}

fn is_date_style_format(fmt: &str) -> bool {
    let lower = fmt.to_ascii_lowercase();
    lower.contains("yy") || lower.contains("dd") || (lower.contains('m') && (lower.contains('/') || lower.contains('-') || fmt.contains('月')))
}

fn col_name_abs(c: u32) -> String {
    format!("${}", sheetcore::col_label(c))
}

fn cell_anchor_in_sheet(sh: &sheetcore::Sheet, r: u32, c: u32) -> (u32, u32) {
    for &(mr1, mc1, mr2, mc2) in &sh.merges {
        if r >= mr1 && r <= mr2 && c >= mc1 && c <= mc2 {
            return (mr1, mc1);
        }
    }
    (r, c)
}

fn auto_func_subtotal_code(func: &str) -> Option<u8> {
    match func.to_ascii_uppercase().as_str() {
        "AVERAGE" => Some(1),
        "COUNT" => Some(2),
        "MAX" => Some(4),
        "MIN" => Some(5),
        "SUM" => Some(9),
        _ => None,
    }
}

fn format_auto_func_formula(
    func: &str,
    range: (u32, u32, u32, u32),
    subtotal_code: Option<u8>,
) -> (String, (usize, usize)) {
    let (r1, c1, r2, c2) = range;
    let ref_str = format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2));
    let prefix = if let Some(code) = subtotal_code {
        format!("=SUBTOTAL({code},")
    } else {
        format!("={func}(")
    };
    let ref_start = prefix.chars().count();
    let ref_end = ref_start + ref_str.chars().count();
    (format!("{prefix}{ref_str})"), (ref_start, ref_end))
}

fn sheet_filter_is_active(sh: &sheetcore::Sheet, f: &sheetcore::sort_filter::Filter) -> bool {
    f.has_any_active()
        || (f.range.0 < f.range.2
            && !sh.hidden_rows.is_empty()
            && sh.hidden_rows.intersects_range(f.range.0 + 1, f.range.2))
}

fn sheet_has_active_filter(sh: &sheetcore::Sheet) -> bool {
    !sh.hidden_rows.is_empty() || sh.filters().any(|f| f.has_any_active())
}

fn col_has_non_blank(sh: &sheetcore::Sheet, r1: u32, r2: u32, col: u32) -> bool {
    r1 <= r2 && sh.iter_rect_views((r1, col, r2, col)).any(|(_, v)| !v.is_blank())
}

/// Find the closest active filter strictly above `r` covering `col` whose data rows
/// contain at least one non-blank cell, returning `(data_top, data_bot)` with `data_bot < r`.
fn active_filter_data_range_above(
    sh: &sheetcore::Sheet,
    r: u32,
    col: u32,
) -> Option<(u32, u32)> {
    if r == 0 {
        return None;
    }
    let ur2 = sh.used_bounds().map(|(_, _, ur2, _)| ur2);
    let mut best: Option<(u32, u32)> = None;
    for f in sh.filters() {
        if !sheet_filter_is_active(sh, f)
            || !(f.range.1..=f.range.3).contains(&col)
            || f.range.0 >= r
        {
            continue;
        }
        let data_top = f.range.0.saturating_add(1);
        if data_top >= r {
            continue;
        }
        let bot = if f.range.0 < f.range.2 && f.range.2 < r {
            if !col_has_non_blank(sh, data_top, f.range.2, col) {
                continue;
            }
            f.range.2
        } else {
            // Whole-column filter (e.g. A1:D1048576) or single-row header filter (A5:D5):
            // never include `r` itself; stop at the last non-blank cell in `col` above `r`
            // plus any immediately trailing filter-hidden rows before `r`.
            let scan_hi = ur2.map_or(r - 1, |u| u.min(r - 1));
            let Some(last) = (data_top <= scan_hi)
                .then(|| {
                    sh.iter_rect_views((data_top, col, scan_hi, col))
                        .filter(|(_, v)| !v.is_blank())
                        .map(|(cr, _)| cr.row)
                        .max()
                })
                .flatten()
            else {
                continue;
            };
            let after = last + 1;
            if after < r && sh.hidden_rows.contains(&after) {
                hidden_interval_containing(&sh.hidden_rows, after)
                    .map(|(_, hi)| hi.min(r - 1))
                    .unwrap_or(last)
            } else {
                last
            }
        };
        if best.is_none_or(|(_, prev_bot)| bot > prev_bot) {
            best = Some((data_top, bot));
        }
    }
    best
}

fn vertical_range_uses_subtotal(sh: &sheetcore::Sheet, r1: u32, r2: u32, col: u32) -> bool {
    if !sh.hidden_rows.is_empty() && sh.hidden_rows.intersects_range(r1, r2) {
        return true;
    }
    sh.filters().any(|f| {
        f.has_any_active()
            && (f.range.1..=f.range.3).contains(&col)
            && (f.range.0 == f.range.2 || r1 <= f.range.2)
            && r2 >= f.range.0.saturating_add(1)
    })
}

fn auto_func_vertical_subtotal_code(
    sh: &sheetcore::Sheet,
    target_r: u32,
    col: u32,
    r1: u32,
    r2: u32,
    func: &str,
) -> Option<u8> {
    let base = auto_func_subtotal_code(func)?;
    if sh.tables.iter().any(|t| {
        t.totals_row
            && target_r == t.range.2
            && (t.range.1..=t.range.3).contains(&col)
            && r2 < target_r
            && r1 >= t.range.0 + u32::from(t.header_row)
    }) {
        return Some(base + 100);
    }
    vertical_range_uses_subtotal(sh, r1, r2, col).then_some(base)
}

fn next_unfiltered_row(hidden: &sheetcore::layout::HiddenIndices, row: u32) -> Option<u32> {
    let intervals = hidden.intervals();
    let pos = intervals.partition_point(|&(lo, _)| lo <= row);
    let candidate = if pos > 0 && row <= intervals[pos - 1].1 {
        intervals[pos - 1].1.checked_add(1)?
    } else {
        row
    };
    (candidate < sheetcore::sync::MAX_ROWS).then_some(candidate)
}

fn hidden_interval_containing(
    hidden: &sheetcore::layout::HiddenIndices,
    row: u32,
) -> Option<(u32, u32)> {
    let intervals = hidden.intervals();
    let pos = intervals.partition_point(|&(lo, _)| lo <= row);
    (pos > 0 && row <= intervals[pos - 1].1).then(|| intervals[pos - 1])
}

#[inline]
fn value_is_numeric_candidate(val: &Value, has_formula: bool) -> bool {
    matches!(val, Value::Number(_) | Value::Error(_))
        || (has_formula && matches!(val, Value::Empty))
}

#[inline]
fn cell_is_numeric_candidate(cell: &Cell) -> bool {
    value_is_numeric_candidate(&cell.value, cell.formula.is_some())
}

fn is_table_or_filter_header_for_col(
    sh: &sheetcore::Sheet,
    row: u32,
    col: u32,
    data_bot: u32,
) -> bool {
    data_bot > row
        && (sh
            .filters()
            .any(|f| f.range.0 == row && (f.range.1..=f.range.3).contains(&col))
            || sh.tables.iter().any(|t| {
                t.header_row && t.range.0 == row && (t.range.1..=t.range.3).contains(&col)
            }))
}

fn col_has_numeric_candidate(sh: &sheetcore::Sheet, r1: u32, r2: u32, col: u32) -> bool {
    r1 <= r2
        && sh
            .iter_rect_views((r1, col, r2, col))
            .any(|(_, v)| value_is_numeric_candidate(v.value().as_ref(), v.formula().is_some()))
}

fn scan_vertical_top(sh: &sheetcore::Sheet, start: u32, col: u32, data_bot: u32) -> u32 {
    if let Some(f) = sh.filters().find(|f| {
        sheet_filter_is_active(sh, f)
            && (f.range.1..=f.range.3).contains(&col)
            && f.range.0 < start
            && start <= f.range.2
    }) {
        return f.range.0 + 1;
    }
    let mut top = start;
    while top > 0 {
        let prev = top - 1;
        if is_table_or_filter_header_for_col(sh, prev, col, data_bot) {
            break;
        }
        if sh.get(prev, col).as_deref().is_some_and(cell_is_numeric_candidate) {
            top = prev;
            continue;
        }
        // Skip over blank filter-hidden gaps (e.g. in-place Advanced Filter) only when
        // another numeric data cell sits above the hidden gap without crossing a header.
        if sh.hidden_rows.contains(&prev) && sh.get(prev, col).is_none_or(|x| x.is_blank()) {
            let mut peek = prev;
            let mut found = None;
            while let Some((lo, _)) = hidden_interval_containing(&sh.hidden_rows, peek) {
                if let Some(r_hit) = sh
                    .iter_rect_views((lo, col, peek, col))
                    .filter(|(_, v)| !v.is_blank())
                    .map(|(cr, _)| cr.row)
                    .max()
                {
                    found = Some(r_hit);
                    break;
                }
                let Some(above) = lo.checked_sub(1) else {
                    break;
                };
                peek = above;
                if !sh.hidden_rows.contains(&peek) {
                    found = Some(peek);
                    break;
                }
            }
            if let Some(r_hit) = found
                && !is_table_or_filter_header_for_col(sh, r_hit, col, data_bot)
                && sh.get(r_hit, col).as_deref().is_some_and(cell_is_numeric_candidate)
            {
                top = r_hit;
                continue;
            }
        }
        break;
    }
    top
}

fn probe_auto_func_vertical_immediate(
    sh: &sheetcore::Sheet,
    r: u32,
    c: u32,
) -> Option<(u32, u32, u32, u32)> {
    if r == 0 {
        return None;
    }
    // 1) Inside an Excel Table's Totals Row: cover all data rows of the table column.
    if let Some(t) = sh.tables.iter().find(|t| {
        t.totals_row && r == t.range.2 && (t.range.1..=t.range.3).contains(&c)
    }) {
        let data_top = t.range.0 + u32::from(t.header_row);
        let data_bot = t.range.2.saturating_sub(1);
        if data_top <= data_bot && col_has_numeric_candidate(sh, data_top, data_bot, c) {
            return Some((data_top, c, data_bot, c));
        }
    }
    // 2) Immediately below an active AutoFilter / Table filter: cover full filter data rows
    // even when trailing filtered-out rows are blank or all rows are currently filtered out.
    if let Some(f) = sh.filters().find(|f| {
        sheet_filter_is_active(sh, f)
            && (f.range.1..=f.range.3).contains(&c)
            && f.range.0 < f.range.2
            && r == f.range.2 + 1
    }) && col_has_numeric_candidate(sh, f.range.0 + 1, f.range.2, c)
    {
        return Some((f.range.0 + 1, c, f.range.2, c));
    }
    // 3) Immediately above (skipping contiguous blank filter-hidden rows directly above `r`).
    let probe_bot = r - 1;
    let mut scan = probe_bot;
    while sh.hidden_rows.contains(&scan) && sh.get(scan, c).is_none_or(|x| x.is_blank()) {
        let Some((lo, _)) = hidden_interval_containing(&sh.hidden_rows, scan) else {
            break;
        };
        if let Some(r_hit) = sh
            .iter_rect_views((lo, c, scan, c))
            .filter(|(_, v)| !v.is_blank())
            .map(|(cr, _)| cr.row)
            .max()
        {
            scan = r_hit;
            break;
        }
        let Some(above) = lo.checked_sub(1) else {
            return None;
        };
        scan = above;
    }
    if !is_table_or_filter_header_for_col(sh, scan, c, probe_bot + 1)
        && sh.get(scan, c).as_deref().is_some_and(cell_is_numeric_candidate)
    {
        let top = scan_vertical_top(sh, scan, c, probe_bot);
        return Some((top, c, probe_bot, c));
    }
    None
}

fn probe_auto_func_left(sh: &sheetcore::Sheet, r: u32, c: u32) -> Option<(u32, u32, u32, u32)> {
    if c == 0 || !sh.get(r, c - 1).as_deref().is_some_and(cell_is_numeric_candidate) {
        return None;
    }
    let mut left = c - 1;
    while left > 0 && sh.get(r, left - 1).as_deref().is_some_and(cell_is_numeric_candidate) {
        left -= 1;
    }
    Some((r, left, r, c - 1))
}

fn probe_auto_func_vertical_skip_blank(
    sh: &sheetcore::Sheet,
    r: u32,
    c: u32,
) -> Option<(u32, u32, u32, u32)> {
    if r == 0 {
        return None;
    }
    // Table Totals Row fallback even if the table column currently holds non-numeric values.
    if let Some(t) = sh.tables.iter().find(|t| {
        t.totals_row && r == t.range.2 && (t.range.1..=t.range.3).contains(&c)
    }) {
        let data_top = t.range.0 + u32::from(t.header_row);
        let data_bot = t.range.2.saturating_sub(1);
        if data_top <= data_bot && col_has_non_blank(sh, data_top, data_bot, c) {
            return Some((data_top, c, data_bot, c));
        }
    }
    let filter_above = active_filter_data_range_above(sh, r, c);
    let found_num = sh.used_bounds().and_then(|(ur1, _, ur2, _)| {
        let hi = (r - 1).min(ur2);
        (ur1 <= hi)
            .then(|| {
                sh.iter_rect_views((ur1, c, hi, c))
                    .filter(|(cr, v)| {
                        value_is_numeric_candidate(v.value().as_ref(), v.formula().is_some())
                            && !is_table_or_filter_header_for_col(sh, cr.row, c, r)
                    })
                    .map(|(cr, _)| cr.row)
                    .max()
            })
            .flatten()
    });
    match (filter_above, found_num) {
        // Active filter sits below any unrelated numbers above the table (or column has only
        // text / text-stored numbers like "240×160"): select the active filter's data span.
        (Some((ft, fb)), Some(nb)) if nb <= fb => Some((ft, c, fb, c)),
        (Some((ft, fb)), None) => Some((ft, c, fb, c)),
        // Numeric block sits closer to `r` than any active filter above (or no filter above).
        (_, Some(found_bot)) => {
            let top = scan_vertical_top(sh, found_bot, c, found_bot);
            Some((top, c, found_bot, c))
        }
        // In-place Advanced Filter (no `Filter` struct, only `hidden_rows` above `r`) on a
        // column containing non-blank text / text-stored numbers.
        (None, None) if !sh.hidden_rows.is_empty() && sh.hidden_rows.intersects_range(0, r - 1) => {
            let (ur1, _, ur2, _) = sh.used_bounds()?;
            let hi = (r - 1).min(ur2);
            if ur1 > hi {
                return None;
            }
            let found_bot = sh
                .iter_rect_views((ur1, c, hi, c))
                .filter(|(cr, v)| {
                    !v.is_blank() && !is_table_or_filter_header_for_col(sh, cr.row, c, r)
                })
                .map(|(cr, _)| cr.row)
                .max()?;
            let bot = {
                let after = found_bot + 1;
                if after < r && sh.hidden_rows.contains(&after) {
                    hidden_interval_containing(&sh.hidden_rows, after)
                        .map(|(_, hi_h)| hi_h.min(r - 1))
                        .unwrap_or(found_bot)
                } else {
                    found_bot
                }
            };
            if !sh.hidden_rows.intersects_range(ur1, bot) {
                return None;
            }
            let mut top = found_bot;
            while top > ur1 {
                let prev = top - 1;
                if is_table_or_filter_header_for_col(sh, prev, c, bot) {
                    break;
                }
                if sh.get(prev, c).is_some_and(|x| !x.is_blank()) {
                    top = prev;
                    continue;
                }
                if sh.hidden_rows.contains(&prev) {
                    let Some((lo, _)) = hidden_interval_containing(&sh.hidden_rows, prev) else {
                        break;
                    };
                    if let Some(hit) = sh
                        .iter_rect_views((lo, c, prev, c))
                        .filter(|(_, v)| !v.is_blank())
                        .map(|(cr, _)| cr.row)
                        .max()
                    {
                        top = hit;
                        continue;
                    }
                    if let Some(above) = lo.checked_sub(1)
                        && above >= ur1
                        && !is_table_or_filter_header_for_col(sh, above, c, bot)
                        && sh.get(above, c).is_some_and(|x| !x.is_blank())
                    {
                        top = above;
                        continue;
                    }
                }
                break;
            }
            Some((top, c, bot, c))
        }
        (None, None) => None,
    }
}

fn probe_auto_func_single(
    sh: &sheetcore::Sheet,
    r: u32,
    c: u32,
) -> Option<((u32, u32, u32, u32), bool)> {
    if let Some(rect) = probe_auto_func_vertical_immediate(sh, r, c) {
        return Some((rect, true));
    }
    if let Some(rect) = probe_auto_func_left(sh, r, c) {
        return Some((rect, false));
    }
    probe_auto_func_vertical_skip_blank(sh, r, c).map(|rect| (rect, true))
}

impl SheetApp {
    /// 记录最近颜色（去重，最多保留 8 个）
    pub(crate) fn push_recent_color(&mut self, rgb: [u8; 3]) {
        self.clipboard.recent_colors.retain(|x| *x != rgb);
        self.clipboard.recent_colors.insert(0, rgb);
        self.clipboard.recent_colors.truncate(8);
    }

    /// 立即套用填充颜色并记忆
    pub(crate) fn apply_fill_color(&mut self, rgb: Option<[u8; 3]>) {
        if let Some(c) = rgb {
            self.clipboard.last_fill_color = c;
            self.push_recent_color(c);
        }
        self.apply_style(move |s| {
            s.fill = rgb;
            s.fill_pattern = Some(sheetcore::style_ext::SimpleFillPattern::CLEAR);
        });
        self.set_repeat_action(crate::RepeatAction::FillColor(rgb));
    }

    /// 立即套用字体颜色并记忆（格内/编辑栏编辑中时仅作用于所选文字或待输入样式，不统一整格）
    pub(crate) fn apply_font_color(&mut self, rgb: [u8; 3]) {
        if self.apply_inline_font_color(rgb) {
            return;
        }
        self.clipboard.last_font_color = rgb;
        self.push_recent_color(rgb);
        self.apply_style(move |s| s.color = rgb);
        self.set_repeat_action(crate::RepeatAction::FontColor(rgb));
    }

    /// 聚光灯（阅读模式）开关，持久化到 UiPrefs
    pub(crate) fn toggle_spotlight(&mut self) {
        self.app.prefs.spotlight = !self.app.prefs.spotlight;
        self.app.prefs.save();
        self.status = if self.app.prefs.spotlight {
            "已开启聚光灯（阅读模式）".into()
        } else {
            "已关闭聚光灯".into()
        };
    }

    /// 切换聚光灯高亮方式（行和列 / 仅高亮行 / 仅高亮列）并自动开启，持久化到 UiPrefs
    pub(crate) fn set_spotlight_mode(&mut self, mode: crate::spotlight::SpotlightMode) {
        self.app.prefs.spotlight_mode = mode as u8;
        self.app.prefs.spotlight = true;
        self.app.prefs.save();
        self.status = format!("聚光灯已切换为：{}", mode.label());
    }

    /// 拆分窗格开关：与冻结窗格互斥
    pub(crate) fn toggle_split_panes(&mut self) {
        self.workspace.split_grids.remove(&(self.doc_uid, self.wb.sheet(self.sheet_idx).identity));
        if self.doc.view.split_panes.is_some() {
            self.doc.view.split_panes = None;
            self.doc.view.split_scroll = egui::Vec2::ZERO;
            self.status = "已取消拆分窗格".into();
        } else {
            let (mut r, mut c) = self.sel;
            if r == 0 && c == 0 {
                r = 8;
                c = 4;
            }
            if self.wb.sheet(self.sheet_idx).freeze.is_some()
                && self
                    .commit_peer_eq_meta(
                        self.sheet_idx,
                        "取消冻结窗格",
                        sheetcore::sync::SheetMetaKind::Freeze(None),
                    )
                    .is_err()
            {
                return;
            }
            self.doc.view.split_panes = Some((r, c));
            self.doc.view.split_scroll = egui::Vec2::ZERO;
            self.status = format!("已在 {} 拆分窗格（可拖动分隔条调整）", cell_name(r, c));
        }
    }

    /// Ctrl+; 插入当前日期；Ctrl+Shift+; 插入当前时间（编辑态在光标处插入，空闲态写入单元格合并主格并按工作簿日期体系编码）
    pub(crate) fn insert_current_datetime(&mut self, is_time: bool) {
        self.insert_datetime_value(LocalDateTime::now(), is_time, None);
    }

    /// 编辑态中按 Ctrl+; / Ctrl+Shift+; 在光标处插入当前日期或时间，并同步 TextEdit 光标。
    pub(crate) fn insert_current_datetime_in_edit(&mut self, is_time: bool, ctx: &egui::Context) {
        self.insert_datetime_value(LocalDateTime::now(), is_time, Some(ctx));
    }

    /// 按给定本地日期时间执行插入（便于单测确定性验证 1900/1904 日期体系、合并锚点与编辑态光标插入）。
    pub(crate) fn insert_datetime_value(
        &mut self,
        now: LocalDateTime,
        is_time: bool,
        ctx: Option<&egui::Context>,
    ) {
        if self.edit_blocked() {
            return;
        }
        if self.editing.is_some() {
            self.insert_datetime_into_active_edit(now, is_time, ctx);
            return;
        }
        let si = self.sheet_idx;
        let (r, c) = self.merge_anchor_at(self.sel.0, self.sel.1);
        if self.cell_in_any_pivot(si, r, c) {
            self.status = "不能直接修改数据透视表的局部内容（请通过右侧字段列表或更改数据源调整）".into();
            return;
        }
        let label = if is_time { "插入当前时间" } else { "插入当前日期" };
        if !self.write_preflight_on(si, &[(r, c)], label) {
            return;
        }
        let serial = if is_time {
            now.time_serial()
        } else {
            now.date_serial(self.wb.date_system)
        };
        let sid = self.wb.sheet(si).style_of(r, c);
        let cur_quote = self.wb.styles.quote_of(sid);
        let mut st = self.wb.styles.get(sid).clone();
        let new_sid = if st.format.is_empty() || cur_quote {
            if st.format.is_empty() {
                st.format = if is_time { "hh:mm" } else { "yyyy-mm-dd" }.into();
            }
            Some(self.wb.styles.intern_with_quote(st, false))
        } else {
            None
        };
        let cell = Cell {
            value: Value::Number(serial),
            formula: None,
        };
        let write = match new_sid {
            Some(nsid) => sheetcore::tx::CellWrite::cell_and_style(r, c, cell, nsid),
            None => sheetcore::tx::CellWrite::cell(r, c, cell),
        };
        let intent = sheetcore::tx::CellBatchIntent::new(si, vec![write]);
        if self
            .execute_cell_batch_tx_opts(intent, Some(label.into()), (si, r, c), false, true)
            .is_ok()
        {
            self.status = if is_time { "已插入当前时间" } else { "已插入当前日期" }.into();
        }
    }

    fn insert_datetime_into_active_edit(
        &mut self,
        now: LocalDateTime,
        is_time: bool,
        ctx: Option<&egui::Context>,
    ) {
        let Some(ed) = self.editing.as_mut() else { return };
        let stamp = now.format_for_edit(is_time);
        let len = ed.buf.chars().count();
        let edit_id = match ed.spot {
            crate::EditSpot::Grid => egui::Id::new("grid_edit"),
            crate::EditSpot::FormulaBar => egui::Id::new("fx_edit"),
        };
        let (start, end) = if let Some(pos) = ed.caret_override {
            let p = pos.min(len);
            (p, p)
        } else if let Some((a, b)) = ed.selection_override {
            let a = a.min(len);
            let b = b.min(len);
            (a.min(b), a.max(b))
        } else {
            ctx.and_then(|c| egui::TextEdit::load_state(c, edit_id))
                .and_then(|s| s.cursor.char_range())
                .map(|r| {
                    let a = r.primary.index.min(len);
                    let b = r.secondary.index.min(len);
                    (a.min(b), a.max(b))
                })
                .or_else(|| {
                    ed.active_char_selection()
                        .map(|r| (r.start.min(len), r.end.min(len)))
                })
                .unwrap_or_else(|| {
                    let pos = ed.caret.min(len);
                    (pos, pos)
                })
        };
        {
            use egui::TextBuffer as _;
            let mut rbuf = crate::rich_edit::RunBuffer::new(&mut ed.buf, &ed.rich);
            if start < end {
                rbuf.delete_char_range(start..end);
            }
            rbuf.insert_text(&stamp, start);
        }
        let new_caret = start + stamp.chars().count();
        ed.caret = new_caret;
        ed.text_selection = None;
        ed.selection_override = None;
        ed.caret_override = Some(new_caret);
        ed.focus_requested = true;
        ed.invalidate_rich_caches();
        ed.clear_prediction();
        if let Some(c) = ctx {
            crate::sync_text_edit_cursor(c, edit_id, (new_caret, new_caret));
            c.request_repaint();
        }
        self.status = if is_time { "已插入当前时间" } else { "已插入当前日期" }.into();
    }

    /// 右键筛选以当前单元格所属表格为准。下拉已关闭时，一次撤销也应恢复关闭状态。
    fn apply_cell_filter(
        &mut self,
        label: &str,
        apply: impl FnOnce(&mut sheetcore::sort_filter::Filter, u32),
    ) -> Option<crate::grid::CellRect> {
        let si = self.sheet_idx;
        let (r, c) = self.sel;
        let sh = self.wb.sheet(si);
        let table = sh.tables.iter().find(|t| crate::grid::rect_contains_cell(t.range, (r, c)));
        let range = if let Some(table) = table {
            let Some(range) = table.filter_range() else {
                self.status = "表格需要标题行和数据行才能筛选".into();
                return None;
            };
            if r > range.2 {
                self.status = "请在表格的数据区域内选择要筛选的单元格".into();
                return None;
            }
            range
        } else if let Some(ord) = sh.ordinary_filter() {
            let expanded = self.wb.expanded_ordinary_autofilter_range(si, ord.range);
            if crate::grid::rect_contains_cell(expanded, (r, c)) {
                expanded
            } else {
                self.status = "当前单元格不在筛选区域内".into();
                return None;
            }
        } else if let Some(filter) = sh.filter_at(r, c) {
            filter.range
        } else {
            let Some(range) = sheetcore::sort_filter::infer_autofilter_range(sh, (r, c), (r, c)) else {
                self.status = format!("数据区域太小，无法{label}");
                return None;
            };
            if !crate::grid::rect_contains_cell(range, (r, c)) {
                self.status = "当前单元格不在筛选区域内".into();
                return None;
            }
            if sh.tables.iter().any(|t| {
                let (top, left, bottom, right) = t.range;
                top <= range.2 && bottom >= range.0 && left <= range.3 && right >= range.1
            }) {
                self.status = "普通筛选区域不能与已有表格重叠".into();
                return None;
            }
            if self.rect_overlaps_any_pivot(si, range) {
                self.status = "数据透视表自带表内筛选箭头".into();
                return None;
            }
            range
        };
        let table_name = table.map(|t| t.name.clone());
        if self.block_unsynced_filter_edit(range, label) { return None; }
        let (anchor_r, _) = cell_anchor_in_sheet(self.wb.sheet(si), r, c);
        let anchor = crate::structural_ops::capture_cell_filter_anchor(self, anchor_r, Some(range));
        let before_filter_dirty = self.wb.sheet(si).filter_dirty;
        let was_adv = self.wb.has_in_place_advanced_filter(si);
        let Some((before_filter, before_hidden, _)) = self.wb.apply_cell_filter_for_range(
            si,
            range,
            table_name.as_deref(),
            c,
            |filter| apply(filter, c),
        ) else {
            return None;
        };
        self.clear_notice_tag("filter_err");
        if !self.record_filter_undo_for_range(
            label,
            before_filter,
            before_hidden,
            before_filter_dirty,
            was_adv,
            range,
        ) {
            return None;
        }
        crate::structural_ops::position_viewport_after_cell_filter(self, anchor, range);
        Some(range)
    }

    /// WPS：按所选单元格的值筛选
    pub(crate) fn filter_by_cell_value(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        if self.edit_blocked_non_lock() {
            return;
        }
        if self.prot_denied(sheetcore::protection::ProtOp::AutoFilter, "使用自动筛选") {
            return;
        }
        let (sr1, sc1, sr2, sc2) = self.sel_rect();
        let whole_axis = (sr1 == 0 && sr2 >= sheetcore::sync::MAX_ROWS - 1)
            || (sc1 == 0 && sc2 >= sheetcore::sync::MAX_COLS - 1);
        if whole_axis {
            self.set_notice(crate::NoticeBanner {
                level: crate::NoticeLevel::Warn,
                title: "无法按所选单元格的值筛选".into(),
                detail: "请先选中数据区里的某一个单元格，或直接点击「筛选」按钮".into(),
                actions: Vec::new(),
                tag: Some("filter_err"),
                target_doc_uid: Some(self.doc_uid),
            });
            return;
        }
        let (r, c) = self.sel;
        let (val_text, disp_text) = {
            let sh = self.wb.sheet(self.sheet_idx);
            let (ar, ac) = cell_anchor_in_sheet(sh, r, c);
            let cell = sh.get(ar, ac);
            match cell {
                Some(cell) => {
                    let sid = sh.style_of(ar, ac);
                    let raw = sheetcore::sort_filter::cell_filter_display_key(
                        &cell.value,
                        sid,
                        &self.wb.styles,
                        self.wb.date_system,
                    );
                    let st = self.wb.styles.get(sid);
                    let disp = sheetcore::style::format_value_in(
                        self.wb.date_system,
                        &cell.value,
                        &st.format,
                    );
                    (raw, disp)
                }
                None => (String::new(), String::new()),
            }
        };
        if self.apply_cell_filter("按单元格值筛选", |f, col| {
            f.allows.insert(col, [val_text].into_iter().collect());
        }).is_none() {
            return;
        }
        let disp = if disp_text.is_empty() {
            "(空白)"
        } else {
            disp_text.as_str()
        };
        self.status = format!("已按所选值 \"{disp}\" 筛选");
    }

    /// WPS：按所选单元格的填充色筛选
    pub(crate) fn filter_by_cell_fill_color(&mut self) {
        self.filter_by_cell_color(false);
    }

    /// WPS：按所选单元格的字体色筛选
    pub(crate) fn filter_by_cell_font_color(&mut self) {
        self.filter_by_cell_color(true);
    }

    fn filter_by_cell_color(&mut self, by_font: bool) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        if self.edit_blocked_non_lock() {
            return;
        }
        if self.prot_denied(sheetcore::protection::ProtOp::AutoFilter, "使用自动筛选") {
            return;
        }
        let (sr1, sc1, sr2, sc2) = self.sel_rect();
        let whole_axis = (sr1 == 0 && sr2 >= sheetcore::sync::MAX_ROWS - 1)
            || (sc1 == 0 && sc2 >= sheetcore::sync::MAX_COLS - 1);
        if whole_axis {
            self.set_notice(crate::NoticeBanner {
                level: crate::NoticeLevel::Warn,
                title: if by_font {
                    "无法按所选单元格的字体色筛选"
                } else {
                    "无法按所选单元格的填充色筛选"
                }
                .into(),
                detail: "请先选中数据区里的某一个单元格，或直接点击「筛选」按钮".into(),
                actions: Vec::new(),
                tag: Some("filter_err"),
                target_doc_uid: Some(self.doc_uid),
            });
            return;
        }
        let (r, c) = self.sel;
        let (cf, color_desc) = {
            let (ar, ac) = cell_anchor_in_sheet(self.wb.sheet(self.sheet_idx), r, c);
            let (eff_fill, eff_font) = sheetcore::sort_filter::effective_cell_colors_in_workbook(
                &self.wb,
                self.sheet_idx,
                ar,
                ac,
            );
            if by_font {
                let fc = eff_font;
                (
                    sheetcore::sort_filter::ColorFilter::Font(fc),
                    format!("字体色 #{:02X}{:02X}{:02X}", fc[0], fc[1], fc[2]),
                )
            } else {
                let desc = match eff_fill {
                    Some([rr, gg, bb]) => format!("填充色 #{rr:02X}{gg:02X}{bb:02X}"),
                    None => "无填充".into(),
                };
                (sheetcore::sort_filter::ColorFilter::Fill(eff_fill), desc)
            }
        };
        let label = if by_font { "按字体色筛选" } else { "按填充色筛选" };
        let Some(range) = self.apply_cell_filter(label, |f, col| f.set_col_colors(col, vec![cf])) else {
            return;
        };
        self.status = match self.filter_match_summary_for_range(range) {
            Some(summary) => format!("已按所选{color_desc}筛选（{summary}）"),
            None => format!("已按所选{color_desc}筛选"),
        };
    }

    /// 稀疏页感知的「当前区域」探测：直接委托底层 `Store` 页级 `row_mask` / `col_nonempty` 位图实现，
    /// 无需逐格探测或遍历非空单元格即可在微秒级跳过百万空行。
    #[inline]
    pub(crate) fn current_region_fast(
        sheet: &sheetcore::Sheet,
        r: u32,
        c: u32,
    ) -> (u32, u32, u32, u32) {
        sheetcore::sort_filter::current_region(sheet, r, c)
    }

    /// WPS：高亮重复项（条件格式）
    pub(crate) fn highlight_duplicates(&mut self) {
        if self.edit_blocked() {
            return;
        }
        if !self.finish_pending_edit() {
            return;
        }
        let ranges = crate::data_dialogs_ui::coalesce_cf_ranges(&self.sel_rects());
        if ranges.is_empty() {
            return;
        }
        let range_label = crate::data_dialogs_ui::format_cf_union_ranges(&ranges);
        let want = sheetcore::cf::Dxf {
            bold: false,
            italic: false,
            color: Some([156, 0, 6]),
            fill: Some([255, 199, 206]),
            font: None,
            num_fmt: None,
            border: None,
        };
        if self.mutate_cf("高亮重复值", |cf| {
            let dxf_idx = crate::wps_menus::ensure_cf_dxf(cf, want);
            let next_prio = cf
                .blocks
                .iter()
                .flat_map(|b| b.rules.iter().map(|r| r.priority))
                .max()
                .unwrap_or(0)
                + 1;
            cf.blocks.push(sheetcore::cf::CfBlock {
                ranges: ranges.clone(),
                rules: vec![sheetcore::cf::CfRule {
                    kind: sheetcore::cf::CfKind::Dup {
                        unique: false,
                        dxf: dxf_idx,
                    },
                    stop: false,
                    priority: next_prio,
                }],
                pivot: false,
            });
            true
        }) && self.net.is_none()
        {
            self.status = format!("已高亮 {range_label} 中的重复值");
        }
    }

    /// WPS：拒绝录入重复项（=COUNTIF($A$1:$A$100,A1)<=1 或整列 =COUNTIF($A:$A,A1)<=1 数据验证）
    pub(crate) fn reject_duplicates(&mut self) {
        if self.edit_blocked() || !self.can_paste_validations(true) {
            return;
        }
        if !self.finish_pending_edit() {
            return;
        }
        let (r1, c1, r2, c2) = self.sel_rect();
        if r1 == r2 && c1 == c2 {
            self.status = "请先选中包含多个单元格的区域或整列，再设置拒绝录入重复项".into();
            return;
        }
        const MAX_ROW: u32 = sheetcore::sync::MAX_ROWS - 1;
        const MAX_COL: u32 = sheetcore::sync::MAX_COLS - 1;
        let full_cols = r1 == 0 && r2 == MAX_ROW;
        let full_rows = c1 == 0 && c2 == MAX_COL;
        let (abs_range, range_label) = if full_cols && !full_rows {
            (
                format!("{}:{}", col_name_abs(c1), col_name_abs(c2)),
                format!("{}:{}", sheetcore::col_label(c1), sheetcore::col_label(c2)),
            )
        } else if full_rows && !full_cols {
            (
                format!("${}:${}", r1 + 1, r2 + 1),
                format!("{}:{}", r1 + 1, r2 + 1),
            )
        } else if full_cols && full_rows {
            (
                format!("{}:{}", col_name_abs(c1), col_name_abs(c2)),
                "整张工作表".to_string(),
            )
        } else {
            (
                format!(
                    "{}${}:{}${}",
                    col_name_abs(c1),
                    r1 + 1,
                    col_name_abs(c2),
                    r2 + 1
                ),
                format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2)),
            )
        };
        let top_left = cell_name(r1, c1);
        let formula = format!("=COUNTIF({abs_range},{top_left})<=1");
        let rule = sheetcore::dv::DataValidation {
            ranges: vec![(r1, c1, r2, c2)],
            kind: sheetcore::dv::DvKind::Custom,
            op: sheetcore::dv::DvOp::Equal,
            f1: formula,
            f2: String::new(),
            allow_blank: true,
            show_dropdown: false,
            multi_select: false,
            error_style: sheetcore::dv::DvStyle::Stop,
            show_error: true,
            show_prompt: false,
            error_title: "输入重复".into(),
            error_msg: "当前区域已启用「拒绝录入重复项」，该值已存在。".into(),
            prompt_title: String::new(),
            prompt_msg: String::new(),
            pill_style: false,
            option_colors: Vec::new(),
            cascade_clear: false,
        };
        if self.replace_validation_rule_labeled((r1, c1, r2, c2), Some(rule), "拒绝录入重复项") {
            self.status = format!("已设置 {range_label} 拒绝录入重复值");
        }
    }

    /// Groups cells that show and hold the same, for the edit and its preview. Invoke once per
    /// run. Returns how many neighbours only look alike: merging those would drop an amount, a
    /// formula or character formats.
    pub(crate) fn visit_same_cell_runs(
        &self,
        si: usize,
        (r1, c1, r2, c2): (u32, u32, u32, u32),
        mut visit: impl FnMut((u32, u32, u32, u32)),
    ) -> Result<usize, &'static str> {
        if r2 <= r1 || c2 < c1 || r2 - r1 > 10_000 || c2 - c1 > 200 {
            return Err("请先选定包含两行以上的连续数据区域");
        }
        let sh = self.wb.sheet(si);
        let vis_intervals = crate::visible_row_intervals_in_range(&sh.hidden_rows, r1, r2);
        if vis_intervals.is_empty() {
            return Err("选区内没有可见单元格（筛选隐藏行已保留）");
        }
        // One format over the whole text is like a cell style. Only differing parts are content.
        let parts = |r: u32, c: u32| {
            sh.rich.get(&(r, c)).filter(|runs| {
                runs.windows(2).any(|pair| {
                    let mut other = pair[0].clone();
                    other.text = pair[1].text.clone();
                    other != pair[1]
                })
            })
        };
        let same_content = |c: u32, a: u32, b: u32| {
            // The stored error value says nothing about the native picture attached to it.
            // Merging would discard the second binding even if both pictures look identical.
            if !sh.rich_vm.is_empty()
                && [a, b].iter().any(|&r| sh.rich_vm.contains_key(&sheetcore::model::CellRef::new(r, c)))
            {
                return false;
            }
            let input = match (sh.authored_input(a, c), sh.authored_input(b, c)) {
                (Some(a), Some(b)) => a.same_input(&b),
                (a, b) => a.is_none() && b.is_none(),
            };
            input && parts(a, c) == parts(b, c)
        };
        let mut look_alikes = 0;
        for c in c1..=c2 {
            for &(vr1, vr2) in &vis_intervals {
                let mut r = vr1;
                while r <= vr2 {
                    let disp = sh
                        .get(r, c)
                        .map(|cell| {
                            let st = self.wb.styles.get(sh.style_of(r, c));
                            sheetcore::style::format_value_in(
                                self.wb.date_system,
                                &cell.value,
                                &st.format,
                            )
                        })
                        .unwrap_or_default();
                    if disp.trim().is_empty() {
                        r += 1;
                        continue;
                    }
                    let mut end = r;
                    while end + 1 <= vr2 {
                        let next_disp = sh
                            .get(end + 1, c)
                            .map(|cell| {
                                let st = self.wb.styles.get(sh.style_of(end + 1, c));
                                sheetcore::style::format_value_in(
                                    self.wb.date_system,
                                    &cell.value,
                                    &st.format,
                                )
                            })
                            .unwrap_or_default();
                        if next_disp != disp {
                            break;
                        }
                        if !same_content(c, r, end + 1) {
                            look_alikes += 1;
                            break;
                        }
                        end += 1;
                    }
                    if end > r {
                        let crosses_hidden_merge = sh
                            .merges
                            .overlapping_rect(r, c, end, c)
                            .into_iter()
                            .any(|(mr1, _, mr2, _)| sh.hidden_rows.intersects_range(mr1, mr2));
                        if !crosses_hidden_merge {
                            visit((r, c, end, c));
                        }
                    }
                    r = end + 1;
                }
            }
        }
        Ok(look_alikes)
    }

    /// WPS：合并相同单元格（按列纵向下扫，显示与内容都相同的连续非空格才合并）
    pub(crate) fn merge_same_cells(&mut self) {
        if self.edit_blocked_non_lock() {
            return;
        }
        let (r1, c1, r2, c2) = self.sel_rect();
        let mut to_merge: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut keys: Vec<(u32, u32)> = Vec::new();
        let look_alikes = match self.visit_same_cell_runs(self.sheet_idx, (r1, c1, r2, c2), |rect| {
            to_merge.push(rect);
            keys.extend((rect.0 + 1..=rect.2).map(|r| (r, rect.1)));
        }) {
            Ok(n) => n,
            Err(msg) => {
                self.status = msg.into();
                return;
            }
        };
        if to_merge.is_empty() {
            self.status = if look_alikes > 0 {
                format!("有 {look_alikes} 处单元格显示相同但内容不同，未合并")
            } else {
                "选区中没有可合并的连续相同单元格".into()
            };
            return;
        }
        let si = self.sheet_idx;
        let previous = &self.wb.sheet(si).merges;
        // New runs are sorted by (column, row). Only replaced merges need permission checks
        // outside the selection, and they must be removed on peers before adding new runs.
        let removed: Vec<_> = previous.iter().copied().filter(|&(top, left, bottom, right)| {
            (left.max(c1)..=right.min(c2)).any(|col| {
                let i = to_merge.partition_point(|m| (m.1, m.2) < (col, top));
                to_merge.get(i).is_some_and(|m| m.1 == col && m.0 <= bottom)
            })
        }).collect();
        // Reject any overlap with CSE arrays (including full coverage) and pivots before preflight.
        {
            let sh = self.wb.sheet(si);
            for &rect in to_merge.iter().chain(&removed) {
                if sh.arrays.iter().any(|&(_, (ar1, ac1, ar2, ac2))| {
                    ar1 <= rect.2 && ar2 >= rect.0 && ac1 <= rect.3 && ac2 >= rect.1
                }) {
                    self.status = "包含数组公式的区域不能合并单元格".into();
                    return;
                }
            }
        }
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si).with_format_cells();
        for &rect in to_merge.iter().chain(&removed) {
            req = req.with_content_rect(rect);
        }
        if self.preflight_access(&req, "合并相同单元格").is_err() {
            return;
        }
        let txn = self.txn_begin(&keys);
        let merges = sheetcore::undo::MergeEdit::between(si, &removed, &to_merge);
        let removed_set: std::collections::HashSet<_> = removed.iter().copied().collect();
        let mut rich_edits = Vec::new();
        let sh = self.wb.sheet_mut(si);
        sh.merges.retain(|rect| !removed_set.contains(rect));
        sh.merges.extend_from_slice(&to_merge);
        sh.merges_dirty = true;
        for &(rr, cc) in &keys {
            if let Some(before_runs) = sh.rich.remove(&(rr, cc)) {
                sh.rich_dirty = true;
                rich_edits.push((si, (rr, cc), Some(before_runs), None));
            }
            sh.remove(rr, cc);
        }
        if !rich_edits.is_empty() {
            sh.bump_display_style_revision();
        }
        let deltas = sheetcore::undo::finish(txn, sh);
        if self.net.is_some() || self.doc.collab.room_lost {
            let new_set: std::collections::HashSet<_> = to_merge.iter().copied().collect();
            for &rect in removed.iter().filter(|rect| !new_set.contains(*rect)) {
                self.queue_or_broadcast_merge(si, rect, false);
            }
            for &rect in to_merge.iter().filter(|rect| !removed_set.contains(*rect)) {
                self.queue_or_broadcast_merge(si, rect, true);
            }
        }
        let _delegated_scope = crate::collab_session::scoped_delegated_post_commit_sync();
        if !rich_edits.is_empty() {
            self.commit_fill_notes_tx(
                sheetcore::undo::Action {
                    label: "合并相同单元格".into(),
                    merges,
                    deltas,
                    focus: (self.sheet_idx, self.sel.0, self.sel.1),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    pictures: None,
                    shapes: None,
                    refresh_sizes: None,
                },
                Some(sheetcore::undo::NoteUndoEdit {
                    rich: rich_edits,
                    ..Default::default()
                }),
                true,
                sheetcore::tx::RecalcScope::None,
                false,
                &[],
                false,
            );
        } else {
            self.record_deltas_and_merges("合并相同单元格", deltas, merges);
        }
        let touched: Vec<_> = keys.into_iter().map(|(r, c)| (self.sheet_idx, r, c)).collect();
        self.recalc_and_broadcast(&touched);
        self.status = format!("已合并 {} 组相同单元格", to_merge.len());
        if look_alikes > 0 {
            self.status += &format!("，另有 {look_alikes} 处显示相同但内容不同，未合并");
        }
    }

    fn check_summary_destinations(
        &mut self,
        si: usize,
        writes: &[sheetcore::tx::CellWrite],
    ) -> bool {
        let sheet = self.wb.sheet(si);
        if let Some(hit) = writes.iter().find(|w| {
            sheet.occupied_for_summary(w.row, w.col)
                || sheet
                    .merges
                    .at(w.row, w.col)
                    .is_some_and(|m| (m.0, m.1) != (w.row, w.col))
        }) {
            self.status = format!(
                "汇总目标 {} 已有数据或属于合并区域，请先移开数据或选择空白区域",
                sheetcore::cell_name(hit.row, hit.col),
            );
            return false;
        }
        true
    }

    /// WPS：自动求和 / 常用汇总函数（先上探，空则左探；筛选态自动生成 SUBTOTAL，单格进预览编辑模式，多格直填总计）
    pub(crate) fn auto_func_wps(&mut self, func: &str) {
        use sheetcore::tx::{CellBatchIntent, CellWrite};

        // 仅拦文档级非锁定门禁：源数据选区锁定但目标汇总格未锁定时允许自动求和，
        // 精确的目标格锁定校验交由 `execute_cell_batch_edit` / `begin_edit` 统一执行。
        if self.edit_blocked_non_lock() {
            return;
        }
        // A second click on a single-cell preview is handled below. Never
        // replace a draft from another sheet with a new preview in this one.
        let local_preview = self.editing.is_some()
            && self.is_on_edit_origin()
            && matches!(self.sel_rect(), (r, c, rr, cc) if r == rr && c == cc);
        if !local_preview && !self.finish_edit_for_selection_command() {
            return;
        }
        let (sr1, sc1, mut sr2, mut sc2) = self.sel_rect();
        // 多格选中：有数据时汇总到下方（或尾行/尾列留空时直接写入该空位）；
        // 全空单行/单列选区按 Excel/WPS 习惯为每格批量填充对应列/行汇总。
        if sr2 > sr1 || sc2 > sc1 {
            let si = self.sheet_idx;
            let orig_cells = (sr2 - sr1 + 1) as u64 * (sc2 - sc1 + 1) as u64;
            let (has_data, clamped_giant) = {
                let sh = self.wb.sheet(si);
                if orig_cells > 200_000 {
                    if let Some((_, _, ur2, uc2)) = sh.used_bounds() {
                        if ur2 >= sr1 && uc2 >= sc1 {
                            sr2 = sr2.min(ur2);
                            sc2 = sc2.min(uc2);
                            let non_blank = sh
                                .iter_rect_views((sr1, sc1, sr2, sc2))
                                .any(|(_, v)| !v.is_blank());
                            (non_blank, true)
                        } else {
                            (false, true)
                        }
                    } else {
                        (false, true)
                    }
                } else {
                    let non_blank = sh
                        .iter_rect_views((sr1, sc1, sr2, sc2))
                        .any(|(_, v)| !v.is_blank());
                    (non_blank, false)
                }
            };
            let all_filtered_hidden = {
                let sh = self.wb.sheet(si);
                !sh.hidden_rows.is_empty()
                    && next_unfiltered_row(&sh.hidden_rows, sr1).is_none_or(|r| r > sr2)
            };
            if all_filtered_hidden {
                self.status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
                return;
            }
            if has_data && (sr2 > sr1 || sc2 > sc1) {
                if sr2 > sr1 {
                    if (sc2 - sc1 + 1) > 1_024 {
                        self.status = "选区贴到底部边界或列数过多，无法在下方插入汇总行".into();
                        return;
                    }
                    let (target_r, writes) = {
                        let sh = self.wb.sheet(si);
                        let bottom_blank_visible = !clamped_giant
                            && !sh.hidden_rows.contains(&sr2)
                            && sh
                                .iter_rect_views((sr2, sc1, sr2, sc2))
                                .all(|(_, v)| v.is_blank())
                            && sh
                                .iter_rect_views((sr1, sc1, sr2 - 1, sc2))
                                .any(|(_, v)| !v.is_blank());
                        let (sum_r2, target_r) = if bottom_blank_visible {
                            (sr2 - 1, sr2)
                        } else {
                            let Some(next_r) = sr2
                                .checked_add(1)
                                .and_then(|r| next_unfiltered_row(&sh.hidden_rows, r))
                            else {
                                self.status =
                                    "选区贴到底部边界或列数过多，无法在下方插入汇总行".into();
                                return;
                            };
                            let ext_r2 = if next_r > sr2 + 1
                                && sh.filters().any(|f| {
                                    sheet_filter_is_active(sh, f)
                                        && f.range.2 == next_r - 1
                                        && f.range.0 < sr2
                                        && sc1 <= f.range.3
                                        && sc2 >= f.range.1
                                }) {
                                next_r - 1
                            } else {
                                sr2
                            };
                            (ext_r2, next_r)
                        };
                        let mut writes = Vec::with_capacity((sc2 - sc1 + 1) as usize);
                        for c in sc1..=sc2 {
                            let col_r1 = if sr1 < sum_r2
                                && is_table_or_filter_header_for_col(sh, sr1, c, sum_r2)
                            {
                                sr1 + 1
                            } else {
                                sr1
                            };
                            let code = auto_func_vertical_subtotal_code(
                                sh, target_r, c, col_r1, sum_r2, func,
                            );
                            let (formula, _) =
                                format_auto_func_formula(func, (col_r1, c, sum_r2, c), code);
                            writes.push(CellWrite::cell(
                                target_r,
                                c,
                                Cell {
                                    value: Value::Empty,
                                    formula: Some(formula.into()),
                                },
                            ));
                        }
                        (target_r, writes)
                    };
                    if !self.check_summary_destinations(si, &writes) {
                        return;
                    }
                    match self.execute_cell_batch_edit(
                        CellBatchIntent { sheet: si, writes },
                        func,
                        (si, target_r, sc1),
                    ) {
                        Ok(_) => {
                            self.sel = (target_r, sc1);
                            self.sel_end = (target_r, sc2);
                            self.doc.view.extra_sel.clear();
                        }
                        Err(err) => {
                            if self.status.is_empty() {
                                self.status = err.message().into();
                            }
                        }
                    }
                    return;
                } else {
                    // 单行多列：填到右侧格（横向汇总始终用普通函数，不改 SUBTOTAL）
                    let (target_c, formula) = {
                        let sh = self.wb.sheet(si);
                        let right_blank = !clamped_giant
                            && sh.get(sr1, sc2).is_none_or(|x| x.is_blank())
                            && sh
                                .iter_rect_views((sr1, sc1, sr1, sc2 - 1))
                                .any(|(_, v)| !v.is_blank());
                        let (sum_c2, target_c) = if right_blank {
                            (sc2 - 1, sc2)
                        } else {
                            if sc2 >= sheetcore::sync::MAX_COLS - 1 {
                                self.status = "已到达最后一列边界，无法在右侧生成汇总".into();
                                return;
                            }
                            (sc2, sc2 + 1)
                        };
                        let (formula, _) =
                            format_auto_func_formula(func, (sr1, sc1, sr1, sum_c2), None);
                        (target_c, formula)
                    };
                    let writes = vec![CellWrite::cell(
                        sr1,
                        target_c,
                        Cell {
                            value: Value::Empty,
                            formula: Some(formula.into()),
                        },
                    )];
                    if !self.check_summary_destinations(si, &writes) {
                        return;
                    }
                    match self.execute_cell_batch_edit(
                        CellBatchIntent { sheet: si, writes },
                        func,
                        (si, sr1, target_c),
                    ) {
                        Ok(_) => {
                            self.sel = (sr1, target_c);
                            self.sel_end = (sr1, target_c);
                            self.doc.view.extra_sel.clear();
                        }
                        Err(err) => {
                            if self.status.is_empty() {
                                self.status = err.message().into();
                            }
                        }
                    }
                    return;
                }
            } else if !has_data && !clamped_giant && orig_cells <= 1_024 {
                let writes = {
                    let sh = self.wb.sheet(si);
                    let mut out = Vec::new();
                    if sr1 == sr2 && sc2 > sc1 {
                        if !sh.hidden_rows.contains(&sr1) {
                            for c in sc1..=sc2 {
                                if let Some((r1, _, r2, _)) =
                                    probe_auto_func_vertical_immediate(sh, sr1, c)
                                        .or_else(|| probe_auto_func_vertical_skip_blank(sh, sr1, c))
                                {
                                    let code = auto_func_vertical_subtotal_code(
                                        sh, sr1, c, r1, r2, func,
                                    );
                                    let (formula, _) =
                                        format_auto_func_formula(func, (r1, c, r2, c), code);
                                    out.push(CellWrite::cell(
                                        sr1,
                                        c,
                                        Cell {
                                            value: Value::Empty,
                                            formula: Some(formula.into()),
                                        },
                                    ));
                                }
                            }
                        }
                    } else if sc1 == sc2 && sr2 > sr1 {
                        for r in sr1..=sr2 {
                            if sh.hidden_rows.contains(&r) {
                                continue;
                            }
                            if let Some(rect) = probe_auto_func_left(sh, r, sc1) {
                                let (formula, _) = format_auto_func_formula(func, rect, None);
                                out.push(CellWrite::cell(
                                    r,
                                    sc1,
                                    Cell {
                                        value: Value::Empty,
                                        formula: Some(formula.into()),
                                    },
                                ));
                            }
                        }
                    }
                    out
                };
                if !writes.is_empty() {
                    let focus = (si, writes[0].row, writes[0].col);
                    if let Err(err) = self.execute_cell_batch_edit(
                        CellBatchIntent { sheet: si, writes },
                        func,
                        focus,
                    ) && self.status.is_empty()
                    {
                        self.status = err.message().into();
                    }
                    return;
                }
            }
        }

        // 单格：先向上探连续数值/筛选数据区，空则向左探，再空则越过空行上探
        let (r, c) = self.merge_anchor_at(self.sel.0, self.sel.1);
        if self.wb.sheet(self.sheet_idx).hidden_rows.contains(&r) {
            self.status = "当前单元格位于筛选隐藏行，无法编辑（筛选隐藏行已保留）".into();
            return;
        }
        let (formula, preview, empty_is_subtotal) = {
            let sheet = self.wb.sheet(self.sheet_idx);
            if let Some((rect, is_vertical)) = probe_auto_func_single(sheet, r, c) {
                let code = if is_vertical {
                    auto_func_vertical_subtotal_code(sheet, r, c, rect.0, rect.2, func)
                } else {
                    None
                };
                let (f, ref_span) = format_auto_func_formula(func, rect, code);
                (f, Some((rect, ref_span)), false)
            } else if let Some(code) = sheet_has_active_filter(sheet)
                .then(|| auto_func_subtotal_code(func))
                .flatten()
            {
                (format!("=SUBTOTAL({code},)"), None, true)
            } else {
                (format!("={func}()"), None, false)
            }
        };
        // 再次点击同一汇总命令直接确认提交（与 Excel / WPS 连续点击自动求和一致）
        if preview.is_some()
            && self.editor.edit_doc_uid == Some(self.doc_uid)
            && self.editor.edit_sheet == Some(self.sheet_idx)
            && self.editor.edit_sel == Some((r, c))
            && self
                .editing
                .as_ref()
                .is_some_and(|ed| ed.buf.eq_ignore_ascii_case(&formula))
        {
            self.finish_edit_for_sheet_command();
            return;
        }
        if self.editing.is_some() {
            self.status = "请先完成当前输入，再插入汇总公式".into();
            return;
        }
        let empty_caret = formula.chars().count().saturating_sub(1);
        self.begin_edit(Some(formula));
        if let Some(ed) = self.editing.as_mut() {
            if let Some(((pr1, pc1, pr2, pc2), (ref_start, ref_end))) = preview {
                ed.caret = ref_end;
                ed.text_selection = Some((ref_start, ref_end));
                ed.caret_override = None;
                ed.selection_override = Some((ref_start, ref_end));
                ed.mode = crate::EditMode::Point;
                self.editor.pick_rect = Some((pr1, pc1, pr2, pc2));
                self.editor.pick_span = Some((ref_start, ref_end));
                self.editor.pick_anchor = Some((pr1, pc1));
                self.status = format!(
                    "确认汇总区域 {}:{}（按 Enter 提交，或拖动修改区域）",
                    cell_name(pr1, pc1),
                    cell_name(pr2, pc2)
                );
            } else {
                ed.caret = empty_caret;
                ed.caret_override = Some(empty_caret);
                ed.mode = crate::EditMode::Point;
                self.editor.pick_rect = None;
                self.status = format!(
                    "请输入 {} 参数区域并按 Enter",
                    if empty_is_subtotal { "SUBTOTAL" } else { func }
                );
            }
        }
    }

    /// 行号 / 列标右键菜单「行统计 / 列统计」一键生成汇总公式（求和 / 平均值 / 计数 / 最大值 / 最小值）。
    /// - `AppendRowSummaryRight` / `AppendColSummaryBelow`：在数据右侧/底部空白列/行通过 `execute_cell_batch_edit` 写入（离线与协作通用）；
    /// - `InsertSummaryRowBelow` / `InsertSummaryColRight`：离线原子插入新汇总行/列并写入公式（单步 `commit_structure_tx` 撤销）。
    pub(crate) fn apply_head_stat_formula(
        &mut self,
        target: crate::ctx_menu_ops::HeadStatTarget,
        func: crate::ctx_menu_ops::HeadStatFunc,
    ) {
        use crate::ctx_menu_ops::{HeadStatTarget, selected_axis_intervals};
        use sheetcore::model::col_label;
        use sheetcore::style::{Border, BorderSide};
        use sheetcore::sync::{MAX_COLS, MAX_ROWS};
        use sheetcore::tx::{CellBatchIntent, CellWrite, StyledCellWrite, TxIntent};

        const MAX_SUMMARY_FORMULAS: usize = 50_000;
        const MAX_EXCEL_ARGS: usize = 255;

        if self.edit_blocked() {
            return;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
        if !self.finish_pending_edit() {
            return;
        }
        let is_col_mode = matches!(
            target,
            HeadStatTarget::InsertSummaryColRight | HeadStatTarget::AppendColSummaryBelow
        );
        let is_insert_mode = matches!(
            target,
            HeadStatTarget::InsertSummaryRowBelow | HeadStatTarget::InsertSummaryColRight
        );
        if is_insert_mode {
            let (perm, what) = if is_col_mode {
                (sheetcore::protection::ProtOp::InsertColumns, "插入汇总列")
            } else {
                (sheetcore::protection::ProtOp::InsertRows, "插入汇总行")
            };
            if self.prot_denied(perm, what) {
                return;
            }
            if self.net.is_some() || self.doc.collab.room_lost {
                self.status = if is_col_mode {
                    "当前协作会话暂不支持原子插入并写入汇总列，请改用「底部添加列汇总」或先插入空列".into()
                } else {
                    "当前协作会话暂不支持原子插入并写入汇总行，请改用「右侧添加行汇总」或先插入空行".into()
                };
                return;
            }
        }
        let rects = self.sel_rects();
        let intervals = selected_axis_intervals(&rects, is_col_mode);
        if intervals.is_empty() {
            return;
        }
        if intervals.len() > MAX_EXCEL_ARGS {
            self.status = "离散选区过多（超过公式参数上限 255 段），请缩小选区".into();
            return;
        }
        let axis_limit = if is_col_mode { MAX_COLS } else { MAX_ROWS };
        let total_sel: u64 = intervals.iter().map(|&(a, b)| u64::from(b - a) + 1).sum();
        if total_sel >= u64::from(axis_limit) {
            self.status = "不能对整张工作表直接插入汇总，请先选中数据所在的行或列".into();
            return;
        }
        let si = self.sheet_idx;
        let Some((ur1, uc1, ur2, uc2)) = self.wb.sheet(si).used_bounds() else {
            self.status = "当前工作表没有可统计的数据".into();
            return;
        };

        let summary_label = if crate::i18n::is_en() {
            func.en_label()
        } else {
            func.zh_label()
        };
        let build_bold_style = |base: &sheetcore::style::CellStyle, add_top_border: bool| -> sheetcore::style::CellStyle {
            let mut st = base.clone();
            st.bold = true;
            if add_top_border && st.border[BorderSide::Top.idx()].is_none() {
                st.border[BorderSide::Top.idx()] = Border {
                    style: 1,
                    color: [0, 0, 0],
                };
            }
            st
        };
        let make_bold_style = |styles: &mut sheetcore::style::StyleTable, base_sid: u16, add_top_border: bool| -> u16 {
            let st = build_bold_style(styles.get(base_sid), add_top_border);
            styles.intern(st)
        };
        let format_col_args = |col: u32, ivs: &[(u32, u32)]| -> String {
            ivs.iter()
                .map(|&(a, b)| {
                    if a == b {
                        cell_name(a, col)
                    } else {
                        format!("{}:{}", cell_name(a, col), cell_name(b, col))
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        let format_row_args = |row: u32, ivs: &[(u32, u32)]| -> String {
            ivs.iter()
                .map(|&(a, b)| {
                    if a == b {
                        cell_name(row, a)
                    } else {
                        format!("{}:{}", cell_name(row, a), cell_name(row, b))
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        };

        match target {
            HeadStatTarget::InsertSummaryRowBelow => {
                let last_r = intervals.last().unwrap().1;
                let Some(target_r) = last_r.checked_add(1).filter(|&v| v < MAX_ROWS) else {
                    self.status = "已到达工作表底部边界，无法在下方插入汇总行".into();
                    return;
                };
                // 稀疏扫描所选行内的数据列
                let (min_used_col, col_styles, use_subtotal): (
                    Option<u32>,
                    std::collections::BTreeMap<u32, u16>,
                    bool,
                ) = {
                    let sh = self.wb.sheet(si);
                    let mut min_c: Option<u32> = None;
                    let mut num_cols: std::collections::BTreeMap<u32, u16> =
                        std::collections::BTreeMap::new();
                    let use_subtotal = intervals.len() == 1
                        && !sh.hidden_rows.is_empty()
                        && sh.hidden_rows.intersects_range(intervals[0].0, intervals[0].1);
                    for &(lo, hi) in &intervals {
                        let r_lo = lo.max(ur1);
                        let r_hi = hi.min(ur2);
                        if r_lo > r_hi {
                            continue;
                        }
                        for (cr, view) in sh.iter_rect_views((r_lo, uc1, r_hi, uc2)) {
                            if sh.hidden_rows.contains(&cr.row)
                                || sh.hidden_rows_user.contains(&cr.row)
                            {
                                continue;
                            }
                            if matches!(view.value().as_ref(), Value::Empty)
                                && view.formula().is_none()
                            {
                                continue;
                            }
                            min_c = Some(min_c.map_or(cr.col, |m| m.min(cr.col)));
                            if matches!(view.value().as_ref(), Value::Number(_)) {
                                num_cols.insert(cr.col, sh.style_of(cr.row, cr.col));
                            }
                        }
                    }
                    (min_c, num_cols, use_subtotal)
                };
                if col_styles.is_empty() {
                    self.status = "所选行中没有可统计的数值列".into();
                    return;
                }
                if col_styles.len() > MAX_SUMMARY_FORMULAS {
                    self.status = "待生成汇总公式过多，请缩小选区范围".into();
                    return;
                }
                let op = sheetcore::structural::Structural::InsertRows {
                    at: target_r,
                    n: 1,
                };
                if self.structural_partially_slices_pivot(si, &op) {
                    self.status = "不能更改数据透视表的该部分（请整体移动或删除透视表）".into();
                    return;
                }
                {
                    let sh = self.wb.sheet(si);
                    if sh.merges.iter().any(|&(mr1, _, mr2, _)| mr1 < target_r && mr2 >= target_r) {
                        self.status = "目标位置跨越合并单元格，无法在此插入汇总行".into();
                        return;
                    }
                    if sh.arrays.iter().any(|&(_, (ar1, _, ar2, _))| ar1 < target_r && ar2 >= target_r) {
                        self.status = "目标位置跨越数组公式，无法在此插入汇总行".into();
                        return;
                    }
                }
                let label = format!("插入汇总行（{}）", func.zh_label());
                let mut writes = Vec::with_capacity(col_styles.len() + 1);
                let first_num_col = *col_styles.keys().next().unwrap();
                let last_num_col = *col_styles.keys().next_back().unwrap();
                let mut sel_c1 = first_num_col;
                if let Some(mc) = min_used_col
                    && mc < first_num_col
                {
                    let label_st = build_bold_style(self.wb.styles.get(0), true);
                    writes.push(StyledCellWrite {
                        row: target_r,
                        col: mc,
                        cell: Some(Cell {
                            value: Value::Text(summary_label.into()),
                            formula: None,
                        }),
                        style: Some(label_st),
                    });
                    sel_c1 = mc;
                }
                for (c, base_sid) in col_styles {
                    let formula = if use_subtotal {
                        let (r1, r2) = intervals[0];
                        format!(
                            "=SUBTOTAL({},{}:{})",
                            func.subtotal_code(),
                            cell_name(r1, c),
                            cell_name(r2, c)
                        )
                    } else {
                        format!("={}({})", func.excel_name(), format_col_args(c, &intervals))
                    };
                    let st = build_bold_style(self.wb.styles.get(base_sid), true);
                    writes.push(StyledCellWrite {
                        row: target_r,
                        col: c,
                        cell: Some(Cell {
                            value: Value::Empty,
                            formula: Some(formula.into()),
                        }),
                        style: Some(st),
                    });
                }
                let focus = (si, target_r, sel_c1);
                if let Err(err) = self.execute_local_tx(
                    TxIntent::StructuralWithCells {
                        sheet: si,
                        op,
                        writes,
                    },
                    Some(label.clone()),
                    focus,
                ) {
                    self.status = err.message().into();
                    return;
                }
                self.sel = (target_r, sel_c1);
                self.sel_end = (target_r, last_num_col);
                self.doc.view.extra_sel.clear();
                self.status = format!("已在第 {} 行{label}（可 Ctrl+Z 撤销）", target_r + 1);
            }

            HeadStatTarget::AppendRowSummaryRight => {
                let (max_used_col, row_spans, header_row): (
                    Option<u32>,
                    std::collections::BTreeMap<u32, (u32, u32, u16)>,
                    Option<u32>,
                ) = {
                    let sh = self.wb.sheet(si);
                    let mut max_c: Option<u32> = None;
                    let mut spans: std::collections::BTreeMap<u32, (u32, u32, u16)> =
                        std::collections::BTreeMap::new();
                    let mut text_only_first: Option<u32> = None;
                    let first_sel_row = intervals[0].0;
                    for &(lo, hi) in &intervals {
                        let r_lo = lo.max(ur1);
                        let r_hi = hi.min(ur2);
                        if r_lo > r_hi {
                            continue;
                        }
                        for (cr, view) in sh.iter_rect_views((r_lo, uc1, r_hi, uc2)) {
                            if sh.hidden_rows.contains(&cr.row)
                                || sh.hidden_rows_user.contains(&cr.row)
                                || sh.hidden_cols.contains(&cr.col)
                            {
                                continue;
                            }
                            if matches!(view.value().as_ref(), Value::Empty)
                                && view.formula().is_none()
                            {
                                continue;
                            }
                            max_c = Some(max_c.map_or(cr.col, |m| m.max(cr.col)));
                            if matches!(view.value().as_ref(), Value::Number(_)) {
                                let st = sh.style_of(cr.row, cr.col);
                                spans
                                    .entry(cr.row)
                                    .and_modify(|(lo_c, hi_c, last_st)| {
                                        *lo_c = (*lo_c).min(cr.col);
                                        *hi_c = (*hi_c).max(cr.col);
                                        *last_st = st;
                                    })
                                    .or_insert((cr.col, cr.col, st));
                            } else if cr.row == first_sel_row {
                                text_only_first = Some(cr.row);
                            }
                        }
                    }
                    let hdr = if let Some(r0) = text_only_first
                        && !spans.contains_key(&r0)
                    {
                        Some(r0)
                    } else if let Some(&first_num_r) = spans.keys().next()
                        && first_num_r > 0
                    {
                        let prev = first_num_r - 1;
                        let has_prev_text = sh
                            .iter_rect_views((prev, uc1, prev, uc2))
                            .any(|(_, v)| matches!(v.value().as_ref(), Value::Text(t) if !t.trim().is_empty()));
                        has_prev_text.then_some(prev)
                    } else {
                        None
                    };
                    (max_c, spans, hdr)
                };
                if row_spans.is_empty() {
                    self.status = "所选行中没有可统计的数值单元格".into();
                    return;
                }
                if row_spans.len() > MAX_SUMMARY_FORMULAS {
                    self.status = "待生成汇总公式过多（上限 50,000 行），请缩小选区".into();
                    return;
                }
                let Some(mut target_c) = max_used_col.and_then(|c| c.checked_add(1)).filter(|&v| v < MAX_COLS) else {
                    self.status = "已到达工作表右侧边界，无法在右侧添加行汇总".into();
                    return;
                };
                let first_r = *row_spans.keys().next().unwrap();
                let last_r = *row_spans.keys().next_back().unwrap();
                let header_row = header_row.filter(|hr| !self.wb.sheet(si).hidden_rows.contains(hr));
                let write_r_lo = header_row.map_or(first_r, |hr| hr.min(first_r));
                {
                    let sh = self.wb.sheet(si);
                    loop {
                        let hit_merge_right = sh
                            .merges
                            .overlapping_rect(write_r_lo, target_c, last_r, target_c)
                            .into_iter()
                            .filter(|&(mr1, _, mr2, _)| {
                                header_row.is_some_and(|hr| hr >= mr1 && hr <= mr2)
                                    || row_spans.range(mr1..=mr2).next().is_some()
                            })
                            .map(|(_, _, _, mc2)| mc2)
                            .max();
                        if let Some(mc2) = hit_merge_right {
                            let Some(next_c) = mc2.checked_add(1).filter(|&v| v < MAX_COLS) else {
                                self.status = "已到达工作表右侧边界，无法在右侧添加行汇总".into();
                                return;
                            };
                            target_c = next_c;
                        } else {
                            break;
                        }
                    }
                    if sh.arrays.iter().any(|&(_, (ar1, ac1, ar2, ac2))| {
                        ac1 <= target_c
                            && ac2 >= target_c
                            && (header_row.is_some_and(|hr| hr >= ar1 && hr <= ar2)
                                || row_spans.range(ar1..=ar2).next().is_some())
                    }) {
                        self.status = "目标位置包含数组公式，无法在右侧添加行汇总".into();
                        return;
                    }
                }
                let styles_before = self.wb.styles.clone();
                let mut writes = Vec::with_capacity(row_spans.len() + 1);
                let mut sel_r1 = first_r;
                if let Some(hr) = header_row
                    && self.wb.sheet(si).get(hr, target_c).is_none_or(|c| c.is_blank())
                {
                    let label_sid = make_bold_style(&mut self.wb.styles, 0, false);
                    writes.push(CellWrite::cell_and_style(
                        hr,
                        target_c,
                        Cell {
                            value: Value::Text(summary_label.into()),
                            formula: None,
                        },
                        label_sid,
                    ));
                    sel_r1 = sel_r1.min(hr);
                }
                for (r, (c_lo, c_hi, base_sid)) in row_spans {
                    let formula = format!(
                        "={}({}:{})",
                        func.excel_name(),
                        cell_name(r, c_lo),
                        cell_name(r, c_hi)
                    );
                    let sid = make_bold_style(&mut self.wb.styles, base_sid, false);
                    writes.push(CellWrite::cell_and_style(
                        r,
                        target_c,
                        Cell {
                            value: Value::Empty,
                            formula: Some(formula.into()),
                        },
                        sid,
                    ));
                }
                if !self.check_summary_destinations(si, &writes) {
                    self.wb.styles = styles_before;
                    return;
                }
                let label = format!("右侧添加行汇总（{}）", func.zh_label());
                let focus = (si, sel_r1, target_c);
                match self.execute_cell_batch_edit(CellBatchIntent { sheet: si, writes }, &label, focus) {
                    Ok(_) => {
                        self.sel = (sel_r1, target_c);
                        self.sel_end = (last_r, target_c);
                        self.doc.view.extra_sel.clear();
                        self.status = format!("已在 {} 列{label}", col_label(target_c));
                    }
                    Err(err) => {
                        self.wb.styles = styles_before;
                        if self.status.is_empty() {
                            self.status = err.message().into();
                        }
                    }
                }
            }

            HeadStatTarget::InsertSummaryColRight => {
                let last_c = intervals.last().unwrap().1;
                let Some(target_c) = last_c.checked_add(1).filter(|&v| v < MAX_COLS) else {
                    self.status = "已到达工作表右侧边界，无法在右侧插入汇总列".into();
                    return;
                };
                let (row_styles, header_row): (
                    std::collections::BTreeMap<u32, u16>,
                    Option<u32>,
                ) = {
                    let sh = self.wb.sheet(si);
                    let mut num_rows: std::collections::BTreeMap<u32, u16> =
                        std::collections::BTreeMap::new();
                    for &(lo, hi) in &intervals {
                        let c_lo = lo.max(uc1);
                        let c_hi = hi.min(uc2);
                        if c_lo > c_hi {
                            continue;
                        }
                        for (cr, view) in sh.iter_rect_views((ur1, c_lo, ur2, c_hi)) {
                            if sh.hidden_cols.contains(&cr.col)
                                || sh.hidden_rows.contains(&cr.row)
                                || sh.hidden_rows_user.contains(&cr.row)
                            {
                                continue;
                            }
                            if matches!(view.value().as_ref(), Value::Number(_)) {
                                num_rows.insert(cr.row, sh.style_of(cr.row, cr.col));
                            }
                        }
                    }
                    let hdr = num_rows.keys().next().copied().and_then(|first_r| {
                        if first_r == 0 {
                            return None;
                        }
                        let prev = first_r - 1;
                        let has_hdr = intervals.iter().any(|&(lo, hi)| {
                            let c_lo = lo.max(uc1);
                            let c_hi = hi.min(uc2);
                            c_lo <= c_hi
                                && sh.iter_rect_views((prev, c_lo, prev, c_hi)).any(|(_, v)| {
                                    matches!(v.value().as_ref(), Value::Text(t) if !t.trim().is_empty())
                                })
                        });
                        has_hdr.then_some(prev)
                    });
                    (num_rows, hdr)
                };
                if row_styles.is_empty() {
                    self.status = "所选列中没有可统计的数值行".into();
                    return;
                }
                if row_styles.len() > MAX_SUMMARY_FORMULAS {
                    self.status = "待生成汇总公式过多（上限 50,000 行），请缩小选区".into();
                    return;
                }
                let op = sheetcore::structural::Structural::InsertCols {
                    at: target_c,
                    n: 1,
                };
                if self.structural_partially_slices_pivot(si, &op) {
                    self.status = "不能更改数据透视表的该部分（请整体移动或删除透视表）".into();
                    return;
                }
                {
                    let sh = self.wb.sheet(si);
                    if sh.merges.iter().any(|&(_, mc1, _, mc2)| mc1 < target_c && mc2 >= target_c) {
                        self.status = "目标位置跨越合并单元格，无法在此插入汇总列".into();
                        return;
                    }
                    if sh.arrays.iter().any(|&(_, (_, ac1, _, ac2))| ac1 < target_c && ac2 >= target_c) {
                        self.status = "目标位置跨越数组公式，无法在此插入汇总列".into();
                        return;
                    }
                }
                let label = format!("插入汇总列（{}）", func.zh_label());
                let mut writes = Vec::with_capacity(row_styles.len() + 1);
                let first_r = *row_styles.keys().next().unwrap();
                let last_r = *row_styles.keys().next_back().unwrap();
                let mut sel_r1 = first_r;
                if let Some(hr) = header_row {
                    let label_st = build_bold_style(self.wb.styles.get(0), false);
                    writes.push(StyledCellWrite {
                        row: hr,
                        col: target_c,
                        cell: Some(Cell {
                            value: Value::Text(summary_label.into()),
                            formula: None,
                        }),
                        style: Some(label_st),
                    });
                    sel_r1 = sel_r1.min(hr);
                }
                for (r, base_sid) in row_styles {
                    let formula = format!("={}({})", func.excel_name(), format_row_args(r, &intervals));
                    let st = build_bold_style(self.wb.styles.get(base_sid), false);
                    writes.push(StyledCellWrite {
                        row: r,
                        col: target_c,
                        cell: Some(Cell {
                            value: Value::Empty,
                            formula: Some(formula.into()),
                        }),
                        style: Some(st),
                    });
                }
                let focus = (si, sel_r1, target_c);
                if let Err(err) = self.execute_local_tx(
                    TxIntent::StructuralWithCells {
                        sheet: si,
                        op,
                        writes,
                    },
                    Some(label.clone()),
                    focus,
                ) {
                    self.status = err.message().into();
                    return;
                }
                self.sel = (sel_r1, target_c);
                self.sel_end = (last_r, target_c);
                self.doc.view.extra_sel.clear();
                self.status = format!("已在 {} 列{label}（可 Ctrl+Z 撤销）", col_label(target_c));
            }

            HeadStatTarget::AppendColSummaryBelow => {
                let (max_used_row, col_spans, has_left_label_col): (
                    Option<u32>,
                    std::collections::BTreeMap<u32, (u32, u32, u16, bool)>,
                    bool,
                ) = {
                    let sh = self.wb.sheet(si);
                    let mut max_r: Option<u32> = None;
                    let mut spans: std::collections::BTreeMap<u32, (u32, u32, u16, bool)> =
                        std::collections::BTreeMap::new();
                    for &(lo, hi) in &intervals {
                        let c_lo = lo.max(uc1);
                        let c_hi = hi.min(uc2);
                        if c_lo > c_hi {
                            continue;
                        }
                        for (cr, view) in sh.iter_rect_views((ur1, c_lo, ur2, c_hi)) {
                            if sh.hidden_cols.contains(&cr.col)
                                || sh.hidden_rows.contains(&cr.row)
                                || sh.hidden_rows_user.contains(&cr.row)
                            {
                                continue;
                            }
                            if matches!(view.value().as_ref(), Value::Empty)
                                && view.formula().is_none()
                            {
                                continue;
                            }
                            max_r = Some(max_r.map_or(cr.row, |m| m.max(cr.row)));
                            if matches!(view.value().as_ref(), Value::Number(_)) {
                                let st = sh.style_of(cr.row, cr.col);
                                spans
                                    .entry(cr.col)
                                    .and_modify(|(lo_r, hi_r, last_st, _)| {
                                        *lo_r = (*lo_r).min(cr.row);
                                        *hi_r = (*hi_r).max(cr.row);
                                        *last_st = st;
                                    })
                                    .or_insert((cr.row, cr.row, st, false));
                            }
                        }
                    }
                    for (lo_r, hi_r, _, use_sub) in spans.values_mut() {
                        *use_sub = !sh.hidden_rows.is_empty()
                            && sh.hidden_rows.intersects_range(*lo_r, *hi_r);
                    }
                    let left_ok = spans.keys().next().copied().is_some_and(|first_c| {
                        first_c > 0
                            && max_r.is_some_and(|mr| {
                                sh.iter_rect_views((ur1, first_c - 1, mr, first_c - 1))
                                    .next()
                                    .is_some()
                            })
                    });
                    (max_r, spans, left_ok)
                };
                if col_spans.is_empty() {
                    self.status = "所选列中没有可统计的数值单元格".into();
                    return;
                }
                let Some(mut target_r) = max_used_row.and_then(|r| r.checked_add(1)).filter(|&v| v < MAX_ROWS) else {
                    self.status = "已到达工作表底部边界，无法在底部添加列汇总".into();
                    return;
                };
                let first_c = *col_spans.keys().next().unwrap();
                let last_c = *col_spans.keys().next_back().unwrap();
                let write_c_lo = if has_left_label_col { first_c - 1 } else { first_c };
                {
                    let sh = self.wb.sheet(si);
                    loop {
                        if sh.hidden_rows.contains(&target_r) {
                            let next_vis = sh
                                .hidden_rows
                                .complement_in(target_r, MAX_ROWS - 1)
                                .into_iter()
                                .next()
                                .map(|(lo, _)| lo);
                            let Some(next_r) = next_vis else {
                                self.status = "已到达工作表底部边界，无法在底部添加列汇总".into();
                                return;
                            };
                            target_r = next_r;
                            continue;
                        }
                        let hit_merge_bottom = sh
                            .merges
                            .overlapping_rect(target_r, write_c_lo, target_r, last_c)
                            .into_iter()
                            .filter(|&(_, mc1, _, mc2)| {
                                (has_left_label_col && first_c - 1 >= mc1 && first_c - 1 <= mc2)
                                    || col_spans.range(mc1..=mc2).next().is_some()
                            })
                            .map(|(_, _, mr2, _)| mr2)
                            .max();
                        if let Some(mr2) = hit_merge_bottom {
                            let Some(next_r) = mr2.checked_add(1).filter(|&v| v < MAX_ROWS) else {
                                self.status = "已到达工作表底部边界，无法在底部添加列汇总".into();
                                return;
                            };
                            target_r = next_r;
                            continue;
                        }
                        break;
                    }
                    if sh.arrays.iter().any(|&(_, (ar1, ac1, ar2, ac2))| {
                        ar1 <= target_r
                            && ar2 >= target_r
                            && ((has_left_label_col && first_c - 1 >= ac1 && first_c - 1 <= ac2)
                                || col_spans.range(ac1..=ac2).next().is_some())
                    }) {
                        self.status = "目标位置包含数组公式，无法在底部添加列汇总".into();
                        return;
                    }
                }
                let styles_before = self.wb.styles.clone();
                let mut writes = Vec::with_capacity(col_spans.len() + 1);
                let mut sel_c1 = first_c;
                if has_left_label_col
                    && self
                        .wb
                        .sheet(si)
                        .get(target_r, first_c - 1)
                        .is_none_or(|c| c.is_blank())
                {
                    let label_sid = make_bold_style(&mut self.wb.styles, 0, true);
                    writes.push(CellWrite::cell_and_style(
                        target_r,
                        first_c - 1,
                        Cell {
                            value: Value::Text(summary_label.into()),
                            formula: None,
                        },
                        label_sid,
                    ));
                    sel_c1 = first_c - 1;
                }
                for (c, (r_lo, r_hi, base_sid, use_sub)) in col_spans {
                    let formula = if use_sub {
                        format!(
                            "=SUBTOTAL({},{}:{})",
                            func.subtotal_code(),
                            cell_name(r_lo, c),
                            cell_name(r_hi, c)
                        )
                    } else {
                        format!(
                            "={}({}:{})",
                            func.excel_name(),
                            cell_name(r_lo, c),
                            cell_name(r_hi, c)
                        )
                    };
                    let sid = make_bold_style(&mut self.wb.styles, base_sid, true);
                    writes.push(CellWrite::cell_and_style(
                        target_r,
                        c,
                        Cell {
                            value: Value::Empty,
                            formula: Some(formula.into()),
                        },
                        sid,
                    ));
                }
                if !self.check_summary_destinations(si, &writes) {
                    self.wb.styles = styles_before;
                    return;
                }
                let label = format!("底部添加列汇总（{}）", func.zh_label());
                let focus = (si, target_r, sel_c1);
                match self.execute_cell_batch_edit(CellBatchIntent { sheet: si, writes }, &label, focus) {
                    Ok(_) => {
                        self.sel = (target_r, sel_c1);
                        self.sel_end = (target_r, last_c);
                        self.doc.view.extra_sel.clear();
                        self.status = format!("已在第 {} 行{label}", target_r + 1);
                    }
                    Err(err) => {
                        self.wb.styles = styles_before;
                        if self.status.is_empty() {
                            self.status = err.message().into();
                        }
                    }
                }
            }
        }
    }

    fn fill_source_available(&mut self, rect: (u32, u32, u32, u32)) -> bool {
        let (r1, c1, r2, c2) = rect;
        if self.wb.sheet(self.sheet_idx).protection.is_some() && self.rects_have_locked(&[rect]) {
            self.status = "工作表受保护：填充源含锁定单元格".into();
            return false;
        }
        let site = self.net.as_ref().map_or(0, |net| net.site);
        let conflict = self.net.as_ref().and_then(|net| net.host_lock_conflict_rect(self.sheet_idx, (r1, c1, r2, c2)))
            .map(|(_, name, r, c)| (name, r, c))
            .or_else(|| self.doc.collab.locks.conflicts_rect(self.sheet_idx, r1, c1, r2, c2, site, self.lock_now())
                .map(|((r, c), holder)| (holder.name.clone(), r, c)));
        if let Some((name, r, c)) = conflict {
            self.status = format!("{name} 正在编辑 {}，不能智能填充", super::cell_name(r, c));
            return false;
        }
        true
    }

    /// 4 向智能填充：支持向下 / 向上 / 向右 / 向左拖拽填充，保留 `$` 引用、样式、数据验证、日期及中文序列。
    pub(crate) fn smart_fill_to_mode(
        &mut self,
        target: u32,
        vertical: bool,
        mode: FillMode,
        record_last: bool,
    ) {
        self.smart_fill_to_mode_impl(target, vertical, mode, record_last, None);
    }

    pub(crate) fn smart_fill_to_mode_checked(
        &mut self,
        target: u32,
        vertical: bool,
        mode: FillMode,
        record_last: bool,
    ) -> bool {
        self.smart_fill_to_mode_impl(target, vertical, mode, record_last, None)
    }

    fn smart_fill_to_mode_impl(
        &mut self,
        target: u32,
        vertical: bool,
        mode: FillMode,
        record_last: bool,
        reapply: Option<&LastFillState>,
    ) -> bool {
        if self.edit_blocked() {
            return false;
        }
        let flash = mode == FillMode::FlashFill;
        if flash && !reapply.is_some_and(|last| last.mode == FillMode::FlashFill) {
            self.status = "请先纵向拖动单列示例，再从填充选项中选择智能填充".into();
            return false;
        }
        let (r1, c1, r2, c2) = reapply.map_or_else(|| self.sel_rect(), |last| last.src_rect);
        let fill_rect = if vertical {
            if target > r2 {
                (r2 + 1, c1, target, c2)
            } else if target < r1 {
                (target, c1, r1 - 1, c2)
            } else {
                return false;
            }
        } else if target > c2 {
            (r1, c2 + 1, r2, target)
        } else if target < c1 {
            (r1, target, r2, c1 - 1)
        } else {
            return false;
        };

        let (fr1, fc1, fr2, fc2) = fill_rect;
        if self.rect_overlaps_any_pivot(self.sheet_idx, fill_rect) {
            self.status = "不能在数据透视表区域内进行智能填充".into();
            return false;
        }
        if (fr2 - fr1 + 1) as u64 * (fc2 - fc1 + 1) as u64 > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            self.status = "填充区域超过 50 万格，请缩小拖拽范围".into();
            return false;
        }
        if !self.fill_source_available((r1, c1, r2, c2)) { return false; }
        let si = self.sheet_idx;
        let sh = self.wb.sheet(si);
        // A merged sample is not a rectangular series. In particular a drag
        // must never treat covered source cells as extra blank examples.
        if sh.any_merge_overlapping_rect(r1, c1, r2, c2) {
            self.status = "填充柄不支持复制合并布局，请选择未合并的示例".into();
            return false;
        }
        let has_merges = match crate::fill_ops::check_fill_merges(sh, fill_rect, vertical) {
            Ok(found) => found,
            Err(reason) => {
                self.status = reason.into();
                return false;
            }
        };
        let has_hidden = !sh.hidden_rows.is_empty();
        let mut keys = sheetcore::undo::rect_keys(fr1, fc1, fr2, fc2);
        if has_hidden || has_merges {
            keys.retain(|&(r, c)| !sh.hidden_rows.contains(&r)
                && (!has_merges || crate::fill_ops::fill_anchor(sh, r, c)));
        }
        if keys.is_empty() {
            self.status = "目标区域没有可填充的可见行（筛选隐藏行已保留）".into();
            return false;
        }
        let preflight_label = if reapply.is_some() { "填充选项" } else { "智能填充" };
        let sh = self.wb.sheet(si);
        if reapply.is_some_and(|last| {
            last.before.len() != keys.len()
                || last.before.iter().zip(&keys).any(|(&(r, c, _, _), &key)| (r, c) != key)
        }) {
            self.status = "填充区域的筛选或合并已改变，请重新填充".into();
            return false;
        }
        let writes_cells = mode != FillMode::FormatsOnly || reapply.is_some();
        let writes_styles = mode == FillMode::FormatsOnly
            || if mode == FillMode::ValuesOnly || flash {
                reapply.is_some_and(|last| last.before.iter().any(|&(r,c,_,sid)| sh.style_of(r,c) != sid))
            } else {
                crate::fill_ops::smart_fill_styles_change(
                    &self.wb.styles,
                    sh,
                    (r1, c1, r2, c2),
                    fill_rect,
                    target,
                    vertical,
                )
            };
        let intervals = crate::visible_row_intervals_in_range(&sh.hidden_rows, fr1, fr2);
        let req = crate::fill_ops::fill_access_requirements(
            si, &intervals, fc1, fc2, writes_cells, writes_styles,
        );
        if self.preflight_access(&req, preflight_label).is_err() {
            return false;
        }
        if mode != FillMode::FormatsOnly
            && !flash
            && self.wb.sheet(si).copy_reveals_hidden_formula(
                &self.wb.styles, (r1, c1, r2, c2), fill_rect,
            )
        {
            self.status = crate::fill_ops::HIDDEN_FORMULA_COPY_MSG.into();
            return false;
        }

        let dv_plan: Option<(crate::clipboard::CopiedValidations, (u32, u32), (u32, u32), Option<Vec<u32>>)> =
            if mode != FillMode::ValuesOnly && !flash {
                let sh = self.wb.sheet(si);
                if vertical {
                    let down = target > r2;
                    let win_r1 = if down && r2 - r1 >= 1024 { r2 - 1023 } else { r1 };
                    let win_r2 = if !down && r2 - r1 >= 1024 { r1 + 1023 } else { r2 };
                    let src_vis = has_hidden.then(|| {
                        (win_r1..=win_r2).filter(|r| !sh.hidden_rows.contains(r)).collect::<Vec<_>>()
                    });
                    let dst_vis = has_hidden.then(|| {
                        (fr1..=fr2).filter(|r| !sh.hidden_rows.contains(r)).collect::<Vec<_>>()
                    });
                    let src_h = src_vis.as_ref().map_or(win_r2 - win_r1 + 1, |v| v.len() as u32);
                    let dst_h = dst_vis.as_ref().map_or(fr2 - fr1 + 1, |v| v.len() as u32);
                    let w = c2 - c1 + 1;
                    if src_h > 0 && dst_h > 0 {
                        let captured = crate::clipboard::CopiedValidations::capture(
                            sh,
                            (win_r1, c1, win_r2, c2),
                            src_vis.as_deref(),
                            None,
                        );
                        let offset = if down || src_h <= 1 {
                            0
                        } else {
                            (src_h - (dst_h % src_h)) % src_h
                        };
                        Some((captured.rotate_rows(src_h, offset), (src_h, w), (dst_h, w), dst_vis))
                    } else {
                        None
                    }
                } else {
                    let right = target > c2;
                    let win_c1 = if right && c2 - c1 >= 1024 { c2 - 1023 } else { c1 };
                    let win_c2 = if !right && c2 - c1 >= 1024 { c1 + 1023 } else { c2 };
                    let vis_rows = has_hidden.then(|| {
                        (r1..=r2).filter(|r| !sh.hidden_rows.contains(r)).collect::<Vec<_>>()
                    });
                    let h = vis_rows.as_ref().map_or(r2 - r1 + 1, |v| v.len() as u32);
                    let src_w = win_c2 - win_c1 + 1;
                    let dst_w = fc2 - fc1 + 1;
                    if h > 0 && dst_w > 0 {
                        let captured = crate::clipboard::CopiedValidations::capture(
                            sh,
                            (r1, win_c1, r2, win_c2),
                            vis_rows.as_deref(),
                            None,
                        );
                        let offset = if right || src_w <= 1 {
                            0
                        } else {
                            (src_w - (dst_w % src_w)) % src_w
                        };
                        Some((captured.rotate_cols(src_w, offset), (h, src_w), (h, dst_w), vis_rows))
                    } else {
                        None
                    }
                }
            } else {
                None
            };
        let dv_mask = crate::fill_ops::fill_validation_mask(
            self.wb.sheet(si), fill_rect, (r1, c1, r2, c2), &intervals, vertical,
        );
        let restore_dv = reapply.and_then(|last| last.before_dv.as_deref().map(Vec::as_slice));
        let dv_restore_differs = restore_dv.is_some_and(|orig| orig != self.wb.sheet(si).dv.as_slice());
        let carry_dv = dv_restore_differs
            || dv_plan.as_ref().is_some_and(|(clip, tile, size, rows)| {
                clip.touches(
                    self.wb.sheet(si),
                    fc1,
                    *tile,
                    *size,
                    |i| rows.as_ref().map_or(fr1 + i, |v| v[i as usize]),
                    false,
                    dv_mask.as_deref(),
                )
            });
        if carry_dv && has_merges && (if vertical { r1 != r2 } else { c1 != c2 }) {
            self.status = "多格示例的数据验证无法对应合并区域，请改用单个示例".into();
            return false;
        }
        if !self.can_paste_validations(carry_dv) {
            return false;
        }
        let may_change_runs = writes_cells && (!self.wb.sheet(si).rich.is_empty()
            || reapply.is_some_and(|last| last.before_runs.has_runs()));
        // Series generation decides the final text. Keep a COW staging copy only if
        // character formatting must be checked against that generated result.
        let protected_before = (may_change_runs && self.needs_format_cells_permission(si, |_, _| true))
            .then(|| self.wb.sheet(si).clone());
        let room_original = self.room_paste_original(carry_dv || may_change_runs);
        let before_dv_undo = carry_dv.then(|| self.wb.sheet(si).dv.clone());
        let before_dv_snap = record_last.then(|| std::sync::Arc::new(self.wb.sheet(si).dv.clone()));

        let mut formulas = sheetcore::refs::FillFormulas::default();
        let txn = self.txn_begin(&keys);
        let mut before_runs = crate::clipboard::PasteRunHistory::capture(&self.wb, txn.iter());
        let before_declarations = self.wb.sheet(si).dynamic_formula_declarations().clone();
        let flash_original = (record_last && vertical && c1 == c2
            && drag_flash::supports(self.wb.sheet(si), fill_rect, &keys))
            .then(|| std::sync::Arc::new(sheetcore::flashfill::flash_fill_snapshot(self.wb.sheet(si))));
        let before_snap = if record_last {
            txn.iter().map(|d| (d.row, d.col, (!d.before.is_blank()).then(|| d.before.clone()), d.before_style)).collect()
        } else { Vec::new() };
        if let Some(last) = reapply {
            restore_option_cells(self.wb.sheet_mut(si), &last.before, &last.before_declarations);
            last.before_runs.restore(&mut self.wb);
            if let Some(orig_dv) = restore_dv {
                let sh = self.wb.sheet_mut(si);
                if sh.dv.as_slice() != orig_dv {
                    sh.dv = orig_dv.to_vec();
                    sh.dv_dirty = true;
                }
            }
        }
        let mut touched_cells = Vec::with_capacity(keys.len());

        let manual = self.doc.calc.manual_calc || self.wb.calc_manual;
        let mut apply_cell = |app: &mut SheetApp,
                              sr: u32,
                              sc: u32,
                              tr: u32,
                              tc: u32,
                              new_cell: Option<Cell>,
                              src_sid: u16| {
            let dr = tr as i64 - sr as i64;
            let dc = tc as i64 - sc as i64;
            if mode != FillMode::FormatsOnly {
                let sh = app.wb.sheet_mut(si);
                if let Some(mut nc) = new_cell {
                    if let Some(f) = &nc.formula {
                        let nf = formulas.translate(f, dr, dc);
                        nc.formula = Some(nf.into());
                        nc.value = Value::Empty;
                        crate::fill_ops::settle_fill(sh.authored_input(tr, tc).as_deref(), &mut nc, manual);
                    }
                    if !sh.is_redundant_spill_clear(tr, tc, &nc) {
                        sh.set(tr, tc, nc);
                    }
                } else if sh.authored_input(tr, tc).is_some() {
                    sh.remove(tr, tc);
                }
                crate::fill_ops::copy_fill_metadata(
                    sh, (sr, sc), (tr, tc), mode != FillMode::ValuesOnly,
                );
            }
            if mode != FillMode::ValuesOnly {
                let dst_sid = app.wb.sheet(si).style_of(tr, tc);
                let sid = app.paste_only_format_id_on(si, dst_sid, src_sid);
                app.wb.sheet_mut(si).set_style(tr, tc, sid);
            }
            touched_cells.push((app.sheet_idx, tr, tc));
        };

        if flash {
            // The staged option already contains the complete destination, including
            // untouched prior inputs, original formats and the inferred replacements.
            touched_cells.extend(keys.iter().map(|&(r, c)| (si, r, c)));
        } else if vertical {
            let down = target > r2;
            let dir_sign = if down { 1i64 } else { -1i64 };
            let win_r1 = if down && r2 - r1 >= 1024 { r2 - 1023 } else { r1 };
            let win_r2 = if !down && r2 - r1 >= 1024 { r1 + 1023 } else { r2 };
            let src_len = win_r2 - win_r1 + 1;
            for col in c1..=c2 {
                // 收集源列可见行样本与样式（最多采样靠近边缘的 1024 格，自动跳过筛选隐藏行）
                let mut src_cells: Vec<(u32, Option<Cell>, u16)> = Vec::with_capacity(src_len as usize);
                for sr in win_r1..=win_r2 {
                    let sh = self.wb.sheet(self.sheet_idx);
                    if has_hidden && sh.hidden_rows.contains(&sr) {
                        continue;
                    }
                    src_cells.push((sr, sh.authored_input(sr, col).map(|c| c.into_owned()), sh.style_of(sr, col)));
                }
                if src_cells.is_empty() {
                    continue;
                }
                let src_ordered: Vec<(u32, Option<Cell>, u16)> = if down {
                    src_cells.clone()
                } else {
                    src_cells.iter().rev().cloned().collect()
                };
                let step_rows: Vec<u32> = crate::fill_ops::smart_fill_steps(
                    self.wb.sheet(si), fill_rect, true, down, col,
                ).collect();
                let nums: Option<Vec<f64>> = src_ordered
                    .iter()
                    .map(|(_, c, _)| match c.as_ref().filter(|x| x.formula.is_none()) {
                        Some(Cell { value: Value::Number(n), .. }) => Some(*n),
                        _ => None,
                    })
                    .collect();
                let texts: Option<Vec<String>> = src_ordered
                    .iter()
                    .map(|(_, c, _)| match c.as_ref().filter(|x| x.formula.is_none()) {
                        Some(Cell { value: Value::Text(t), .. }) if !t.trim().is_empty() => {
                            Some(t.to_string())
                        }
                        _ => None,
                    })
                    .collect();
                let text_samples = texts.as_ref().map(|v| v.iter().map(String::as_str).collect::<Vec<_>>());
                let first_fmt = src_ordered
                    .last()
                    .map(|(_, _, sid)| self.wb.styles.get(*sid).format.clone())
                    .unwrap_or_default();
                let is_date = is_date_style_format(&first_fmt);

                for (idx, tr) in step_rows.into_iter().enumerate() {
                    let step_k = (idx + 1) as i64;
                    let src_idx = idx % src_ordered.len();
                    let (sr, ref scell, src_sid) = src_ordered[src_idx];

                    let gen_cell = if mode == FillMode::CopyCells {
                        scell.clone()
                    } else if let Some(ref nv) = nums {
                        let val = match mode {
                            FillMode::Weekdays | FillMode::Months | FillMode::Years => {
                                fill_seq::next_date_serial(
                                    *nv.last().unwrap(),
                                    mode,
                                    dir_sign,
                                    step_k,
                                    self.wb.date_system,
                                )
                            }
                            FillMode::LinearTrend => {
                                if nv.len() >= 2 {
                                    fill_seq::fit_linear_trend(nv, step_k)
                                } else {
                                    nv[0] + (dir_sign as f64) * (step_k as f64)
                                }
                            }
                            FillMode::GrowthTrend => {
                                fill_seq::fit_growth_trend(nv, step_k)
                                    .unwrap_or_else(|| fill_seq::fit_linear_trend(nv, step_k))
                            }
                            _ => {
                                if nv.len() >= 2 {
                                    fill_seq::fit_linear_trend(nv, step_k)
                                } else if mode == FillMode::FillSeries || is_date {
                                    nv[0] + (dir_sign as f64) * (step_k as f64)
                                } else {
                                    nv[0]
                                }
                            }
                        };
                        Some(Cell { value: Value::Number(val), formula: None })
                    } else if let Some(refs) = &text_samples {
                        if let Some(next_txt) = fill_seq::next_text_sequence(refs, dir_sign, step_k) {
                            Some(Cell { value: Value::Text(next_txt.into()), formula: None })
                        } else {
                            scell.clone()
                        }
                    } else {
                        scell.clone()
                    };

                    apply_cell(self, sr, col, tr, col, gen_cell, src_sid);
                }
            }
        } else {
            let right = target > c2;
            let dir_sign = if right { 1i64 } else { -1i64 };
            let win_c1 = if right && c2 - c1 >= 1024 { c2 - 1023 } else { c1 };
            let win_c2 = if !right && c2 - c1 >= 1024 { c1 + 1023 } else { c2 };
            let src_len = win_c2 - win_c1 + 1;
            for row in r1..=r2 {
                if has_hidden && self.wb.sheet(self.sheet_idx).hidden_rows.contains(&row) {
                    continue;
                }
                let mut src_cells: Vec<(u32, Option<Cell>, u16)> = Vec::with_capacity(src_len as usize);
                for sc in win_c1..=win_c2 {
                    let sh = self.wb.sheet(self.sheet_idx);
                    src_cells.push((sc, sh.authored_input(row, sc).map(|c| c.into_owned()), sh.style_of(row, sc)));
                }
                let src_ordered: Vec<(u32, Option<Cell>, u16)> = if right {
                    src_cells.clone()
                } else {
                    src_cells.iter().rev().cloned().collect()
                };
                let step_cols: Vec<u32> = crate::fill_ops::smart_fill_steps(
                    self.wb.sheet(si), fill_rect, false, right, row,
                ).collect();
                let nums: Option<Vec<f64>> = src_ordered
                    .iter()
                    .map(|(_, c, _)| match c.as_ref().filter(|x| x.formula.is_none()) {
                        Some(Cell { value: Value::Number(n), .. }) => Some(*n),
                        _ => None,
                    })
                    .collect();
                let texts: Option<Vec<String>> = src_ordered
                    .iter()
                    .map(|(_, c, _)| match c.as_ref().filter(|x| x.formula.is_none()) {
                        Some(Cell { value: Value::Text(t), .. }) if !t.trim().is_empty() => {
                            Some(t.to_string())
                        }
                        _ => None,
                    })
                    .collect();
                let text_samples = texts.as_ref().map(|v| v.iter().map(String::as_str).collect::<Vec<_>>());
                let first_fmt = src_ordered
                    .last()
                    .map(|(_, _, sid)| self.wb.styles.get(*sid).format.clone())
                    .unwrap_or_default();
                let is_date = is_date_style_format(&first_fmt);

                for (idx, tc) in step_cols.into_iter().enumerate() {
                    let step_k = (idx + 1) as i64;
                    let src_idx = idx % src_ordered.len();
                    let (sc, ref scell, src_sid) = src_ordered[src_idx];

                    let gen_cell = if mode == FillMode::CopyCells {
                        scell.clone()
                    } else if let Some(ref nv) = nums {
                        let val = match mode {
                            FillMode::Weekdays | FillMode::Months | FillMode::Years => {
                                fill_seq::next_date_serial(
                                    *nv.last().unwrap(),
                                    mode,
                                    dir_sign,
                                    step_k,
                                    self.wb.date_system,
                                )
                            }
                            FillMode::LinearTrend => {
                                if nv.len() >= 2 {
                                    fill_seq::fit_linear_trend(nv, step_k)
                                } else {
                                    nv[0] + (dir_sign as f64) * (step_k as f64)
                                }
                            }
                            FillMode::GrowthTrend => {
                                fill_seq::fit_growth_trend(nv, step_k)
                                    .unwrap_or_else(|| fill_seq::fit_linear_trend(nv, step_k))
                            }
                            _ => {
                                if nv.len() >= 2 {
                                    fill_seq::fit_linear_trend(nv, step_k)
                                } else if mode == FillMode::FillSeries || is_date {
                                    nv[0] + (dir_sign as f64) * (step_k as f64)
                                } else {
                                    nv[0]
                                }
                            }
                        };
                        Some(Cell { value: Value::Number(val), formula: None })
                    } else if let Some(refs) = &text_samples {
                        if let Some(next_txt) = fill_seq::next_text_sequence(refs, dir_sign, step_k) {
                            Some(Cell { value: Value::Text(next_txt.into()), formula: None })
                        } else {
                            scell.clone()
                        }
                    } else {
                        scell.clone()
                    };

                    apply_cell(self, row, sc, row, tc, gen_cell, src_sid);
                }
            }
        }

        if let Some(before) = protected_before
            && keys.iter().any(|key| before.rich.get(key) != self.wb.sheet(si).rich.get(key))
        {
            *self.wb.sheet_mut(si) = before;
            let req = crate::tx_exec::AccessRequirements::for_sheet(si).with_format_cells();
            return self.preflight_access(&req, preflight_label).is_ok();
        }
        if let Some((dv_clip, tile, size, rows)) = dv_plan {
            let sh = self.wb.sheet_mut(si);
            dv_clip.paste(
                sh,
                fc1,
                tile,
                size,
                |i| rows.as_ref().map_or(fr1 + i, |v| v[i as usize]),
                false,
                dv_mask.as_deref(),
            );
        }

        if let Some(original) = room_original {
            let submitted = self.submit_room_paste(original, false, false);
            if submitted {
                self.editor.last_fill = None;
            }
            return submitted;
        }

        // 扩选整个源+目标矩形
        self.sel = (r1.min(fr1), c1.min(fc1));
        self.sel_end = (r2.max(fr2), c2.max(fc2));

        before_runs.complete_deltas(&self.wb, txn.iter());
        let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
        let mut refs = sheetcore::undo::MoveReferences::default();
        before_runs.attach(&mut self.wb, &mut refs, Vec::new());
        let dv_changed =
            if let Some(old_dv) = before_dv_undo.filter(|old| *old != self.wb.sheet(si).dv) {
                refs.record_pasted_dv(self.wb.sheet(si), old_dv);
                true
            } else {
                false
            };
        let action = sheetcore::undo::Action {
            label: if flash { "智能填充 (Ctrl+E)" } else { "智能填充" }.into(),
            deltas,
            focus: (si, self.sel.0, self.sel.1),
            merges: None,
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: None,
            shapes: None,
            refresh_sizes: None,
        };
        let committed = self.commit_fill_move_references_tx(
            action,
            None,
            refs,
            true,
            sheetcore::tx::RecalcScope::Cells(touched_cells.clone()),
            dv_changed,
            &touched_cells,
            false,
        );
        if committed.is_some() && mode != FillMode::ValuesOnly {
            self.broadcast_cell_styles(&touched_cells);
        }
        if record_last {
            let after_dv = std::sync::Arc::new(self.wb.sheet(si).dv.clone());
            self.editor.last_fill = Some(LastFillState {
                src_rect: (r1, c1, r2, c2),
                fill_rect,
                target,
                vertical,
                mode,
                sheet_idx: si,
                before: before_snap,
                before_runs,
                before_declarations,
                before_dv: before_dv_snap,
                expected_dv: Some(after_dv),
                stamp: self.drag_flash_stamp(),
                flash_guard: flash_original.map(|original| drag_flash::DragFlashGuard { original }),
                popup_open: false,
            });
        }
        self.status = "已填充".into();
        true
    }

    pub(crate) fn drag_flash_stamp(&self) -> drag_flash::DragStamp {
        drag_flash::DragStamp::capture(self.wb.sheet(self.sheet_idx), self.doc_uid, self.doc_gen)
    }

    pub(crate) fn expire_drag_flash_snapshot(&mut self) {
        if let Some(last) = self.editor.last_fill.as_ref()
            && last.sheet_idx == self.sheet_idx
            && last.flash_guard.is_some()
            && last.stamp != self.drag_flash_stamp()
            && let Some(last) = self.editor.last_fill.as_mut()
        {
            last.flash_guard = None;
        }
    }

    fn current_drag_for_flash(&self) -> Result<&LastFillState, String> {
        let last = self.editor.last_fill.as_ref()
            .filter(|last| last.sheet_idx == self.sheet_idx && last.vertical && last.src_rect.1 == last.src_rect.3)
            .ok_or("请先在单列中纵向拖动填充柄")?;
        let sh = self.wb.sheet(self.sheet_idx);
        if last.flash_guard.is_none() || last.stamp != self.drag_flash_stamp()
            || last.expected_dv.as_deref() != Some(&sh.dv)
            || !self.doc.view.extra_sel.is_empty()
            || self.interaction.selected_sheets.len() > 1
            || self.editing.is_some()
            || self.sel != (last.src_rect.0.min(last.fill_rect.0), last.src_rect.1)
            || self.sel_end != (last.src_rect.2.max(last.fill_rect.2), last.src_rect.1)
        {
            return Err("数据、筛选或选区已改变，请重新拖动填充柄".into());
        }
        Ok(last)
    }

    pub(crate) fn drag_flash_snapshot(&self) -> Result<sheetcore::Workbook, String> {
        Ok(drag_flash::prepare(&self.wb, self.current_drag_for_flash()?)?.snapshot)
    }

    fn request_drag_flash_fill(&mut self) -> Result<(), String> {
        let last = self.current_drag_for_flash()?;
        let req = drag_flash::prepare(&self.wb, last)?;
        self.start_drag_flash_fill(req.snapshot, req.rect, req.anchor, req.examples, req.allowed)
    }

    pub(crate) fn commit_drag_flash_fill(&mut self, plan: &sheetcore::flashfill::FlashFillPlan) -> Result<(), String> {
        let last = self.current_drag_for_flash()?;
        let (staged, styles) = drag_flash::stage(&self.wb, last, plan)?;
        let previous_styles = std::mem::replace(&mut self.wb.styles, styles);
        if !self.smart_fill_to_mode_impl(staged.target, true, FillMode::FlashFill, false, Some(&staged)) {
            self.wb.styles = previous_styles;
            return Err(self.status.clone());
        }
        self.editor.last_fill = None;
        Ok(())
    }

    /// 切换「自动填充选项」并重算结果
    pub(crate) fn reapply_last_fill(&mut self, mode: FillMode) {
        self.expire_drag_flash_snapshot();
        if mode == FillMode::FlashFill {
            if let Some(last) = self.editor.last_fill.as_mut() {
                last.popup_open = false;
            }
            if let Err(reason) = self.request_drag_flash_fill() {
                self.status = reason;
            }
            return;
        }
        let Some(lf) = self.editor.last_fill.take() else {
            return;
        };
        if lf.sheet_idx != self.sheet_idx {
            return;
        }
        if !self.fill_source_available(lf.src_rect) {
            self.editor.last_fill = Some(lf);
            return;
        }
        let si = self.sheet_idx;
        if lf.expected_dv.as_ref().is_some_and(|exp| exp.as_ref() != &self.wb.sheet(si).dv) {
            self.status = "目标数据验证已更改，请重新填充".into();
            return;
        }
        if lf.stamp != self.drag_flash_stamp() || self.editing.is_some() || self.editor.dv_alert.is_some() {
            self.status = crate::i18n::pick(
                "数据或编辑状态已改变，请重新拖动填充柄",
                "Data or editing state changed. Drag the fill handle again.",
            ).into();
            return;
        }
        let prev_sel = (self.sel, self.sel_end);
        self.sel = (lf.src_rect.0, lf.src_rect.1);
        self.sel_end = (lf.src_rect.2, lf.src_rect.3);
        let ok = self.smart_fill_to_mode_impl(
            lf.target,
            lf.vertical,
            mode,
            false,
            Some(&lf),
        );
        if !ok {
            self.sel = prev_sel.0;
            self.sel_end = prev_sel.1;
            self.editor.last_fill = Some(lf);
            return;
        }
        if self.net.is_some() || self.doc.collab.room_lost {
            self.sel = prev_sel.0;
            self.sel_end = prev_sel.1;
        } else {
            self.editor.last_fill = Some(LastFillState {
                src_rect: lf.src_rect,
                fill_rect: lf.fill_rect,
                target: lf.target,
                vertical: lf.vertical,
                mode,
                sheet_idx: lf.sheet_idx,
                before: lf.before,
                before_runs: lf.before_runs,
                before_declarations: lf.before_declarations,
                before_dv: lf.before_dv,
                expected_dv: Some(std::sync::Arc::new(self.wb.sheet(si).dv.clone())),
                stamp: self.drag_flash_stamp(),
                flash_guard: lf.flash_guard,
                popup_open: false,
            });
        }
    }

    /// 切换浮动「粘贴选项」：0=保留源格式 1=仅值 2=仅公式 3=仅格式 4=转置 5=值和数字格式 6=值和源格式 7=无边框粘贴 8=保留源列宽 9=仅数据验证
    pub(crate) fn reapply_last_paste(&mut self, mode: u8) {
        if !self.finish_edit_for_selection_command()
            || (matches!(mode, 1 | 5 | 6) && !self.clipboard_values_ready())
        {
            return;
        }
        let Some(mut lp) = self.editor.last_paste.take() else {
            return;
        };
        if !lp.is_current(self) || lp.cells.is_empty() {
            return;
        }
        lp.popup_open = false;
        let si = lp.target.sheet;
        if mode == 9 && !lp.can_paste_validation_only(self.wb.sheet(si)) {
            self.status = "所选来源和目标均不包含数据验证".into();
            self.editor.last_paste = Some(lp);
            return;
        }
        let (r0, c0, _, _) = lp.rect;
        let orig_h = lp.cells.len();
        let orig_w = lp.cells.iter().map(|r| r.len()).max().unwrap_or(0);
        let (h, w) = if mode == 4 { (orig_w, orig_h) } else { (orig_h, orig_w) };
        if h == 0 || w == 0 || (h as u64) * (w as u64) > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            return;
        }
        if r0.saturating_add(h as u32 - 1) > 1_048_575 || c0.saturating_add(w as u32 - 1) > 16_383 {
            self.status = "转置后超出工作表边界".into();
            return;
        }
        let transposed_rows;
        let dst_rows = if h == orig_h {
            Some(&lp.original_rows)
        } else {
            transposed_rows = crate::clipboard::PasteRows::new(self.wb.sheet(si), r0, h as u32);
            transposed_rows.as_ref()
        };
        let Some(dst_rows) = dst_rows else {
            self.status = "粘贴选项超出工作表边界".into();
            self.editor.last_paste = Some(lp);
            return;
        };
        let keys = dst_rows.keys(c0, c0 + w as u32 - 1);
        let hidden = &self.wb.sheet(si).hidden_rows;
        if !hidden.is_empty() && (lp.before.iter().any(|(r, _, _, _)| hidden.contains(r))
            || keys.iter().any(|(r, _)| hidden.contains(r))) {
            self.status = "粘贴区域的筛选已改变，请重新粘贴".into();
            return;
        }
        // 防止「粘贴选项」（尤其是转置 mode == 4）覆盖目标合并单元格或其从格。
        let sh_merges = &self.wb.sheet(si).merges;
        if !sh_merges.is_empty() {
            let hits_merge = if mode == 4 {
                keys.iter().any(|&(rr, cc)| sh_merges.at(rr, cc).is_some())
            } else {
                keys.iter().any(|&(rr, cc)| {
                    sh_merges
                        .at(rr, cc)
                        .is_some_and(|(mr1, mc1, _, _)| (mr1, mc1) != (rr, cc))
                })
            };
            if hits_merge {
                self.status = if mode == 4 {
                    "转置目标区域包含合并单元格，无法执行".into()
                } else {
                    "粘贴目标区域包含合并单元格，无法更改粘贴方式".into()
                };
                self.editor.last_paste = Some(lp);
                return;
            }
        }
        let mut affected = keys.clone();
        affected.extend(lp.before.iter().map(|&(r, c, _, _)| (r, c)));
        affected.sort_unstable();
        affected.dedup();
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        req.content_cells = affected;
        if !self.preflight_paste_access(&req, "粘贴选项")
            || !self.paste_option_formats_allowed(&lp, dst_rows.as_mapped(), (h as u32, w as u32), mode)
        {
            self.editor.last_paste = Some(lp);
            return;
        }
        let affected = req.content_cells;
        let wants_cf = matches!(mode, 0 | 3 | 4 | 6 | 7 | 8);
        let change_cf = lp.cf.as_ref().is_some_and(|rules| {
            let tile = if mode == 4 { (rules.tile.1,rules.tile.0) } else { rules.tile };
            rules.original != rules.expected || (wants_cf && rules.source.touches(&rules.original,
                c0,tile,(h as u32,w as u32),|i|dst_rows.at(i),mode == 4,None))
        });
        let size = (h as u32, w as u32);
        let transpose = mode == 4;
        let wants_dv = matches!(mode, 0 | 4 | 7 | 8 | 9);
        let change_dv = lp.dv.as_ref().is_some_and(|dv| {
            dv.changes(self.wb.sheet(si), c0, size, dst_rows, transpose, wants_dv)
        });
        if !self.can_paste_rules(change_cf) || !self.can_paste_validations_for_paste(change_dv || mode == 9) {
            self.editor.last_paste = Some(lp);
            return;
        }
        if change_cf && lp.cf.as_ref().is_some_and(|r| r.expected.as_ref() != &self.wb.sheet(si).cf) {
            self.status = "目标条件格式已更改，请重新粘贴".into();
            return;
        }
        if change_dv && lp.dv.as_ref().is_some_and(|dv| !dv.is_current(self.wb.sheet(si))) {
            self.status = "目标数据验证已更改，请重新粘贴".into();
            return;
        }
        let groups = lp.declarations.option_spills.clone();
        let restore_input = matches!(mode, 3 | 9);
        let keep_formula = matches!(mode, 0 | 2 | 7 | 8);
        let mut array_edit = None;
        if let Some(proof) = &groups {
            // Transposing a result footprint does not transpose its formula.
            if transpose || lp.mode == 4 {
                self.status = crate::i18n::pick(
                    "完整数组不能通过粘贴选项转置，请先复制数值",
                    "A complete formula array cannot be transposed here. Copy its values first.",
                )
                .into();
                self.editor.last_paste = Some(lp);
                return;
            }
            let sh = self.wb.sheet(si);
            array_edit = match sheetcore::undo::ArrayEdit::plan_overwrite(si, sh, &affected, &[]) {
                Ok(edit) => edit,
                Err(reason) => {
                    self.status = reason.into();
                    self.editor.last_paste = Some(lp);
                    return;
                }
            };
            let shared = self.net.is_some() || self.doc.collab.room_lost;
            let accepted = if restore_input {
                proof.original.option_geometry(si).add_copied_arrays(
                    si,
                    sh,
                    &mut array_edit,
                    shared,
                )
            } else if keep_formula {
                proof
                    .incoming
                    .add_copied_arrays(si, sh, &mut array_edit, shared)
            } else {
                Ok(())
            };
            if let Err(reason) = accepted {
                self.status = reason.into();
                self.editor.last_paste = Some(lp);
                return;
            }
        }
        let change_runs = lp.before_runs.has_runs()
            || lp.declarations.touches_runs(self.wb.sheet(si), &affected, matches!(mode, 0 | 4 | 6 | 7 | 8));
        // Changing "values" to "formulas" or transpose can introduce a new
        // workbook reference that did not exist at the first paste.
        let mut sources = (lp.text.has_book_candidates() && !matches!(mode, 1 | 3 | 5 | 6 | 9))
            .then(|| self.cross_book_session_for_xmlss());
        let room_original = self.room_paste_original(
            change_cf || change_dv || change_runs || groups.is_some() || sources.is_some(),
        );
        let prior_links = sources.as_ref()
            .map(|_| (self.wb.capture_external_links(), self.only_shared_cell_edits()));
        let before_sheet = (change_cf || change_dv || groups.is_some() || room_original.is_some()).then(|| self.wb.sheet(si).clone());
        let txn = self.txn_begin(&affected);
        let mut undo_runs = crate::clipboard::PasteRunHistory::capture(&self.wb,txn.iter());
        // 先恢复粘前原貌
        restore_option_cells(self.wb.sheet_mut(si), &lp.before, &lp.before_declarations);
        lp.before_runs.restore(&mut self.wb);
        let mut before_runs = crate::clipboard::PasteRunHistory::at(&self.wb,keys.iter().map(|&(r,c)| (si,r,c)));
        let before_declarations = self.wb.sheet(si).dynamic_formula_declarations().clone();
        let new_before: Vec<_> = keys
            .iter()
            .map(|&(rr, cc)| {
                let sh = self.wb.sheet(si);
                (rr, cc, sh.authored_input(rr, cc).map(|c| c.into_owned()), sh.style_of(rr, cc))
            })
            .collect();
        let target_sheet_name = self.wb.sheet(si).name.clone();
        for i in 0..h {
            for j in 0..w {
                let (src_i, src_j) = if mode == 4 { (j, i) } else { (i, j) };
                let (cell, sid) = lp
                    .cells
                    .get(src_i)
                    .and_then(|r| r.get(src_j))
                    .cloned()
                    .unwrap_or_default();
                let rr = dst_rows.at(i as u32);
                let cc = c0 + j as u32;
                let mut text_style = None;
                if !matches!(mode, 3 | 9) {
                    let mut input = cell;
                    if matches!(mode, 1 | 5 | 6) {
                        input.formula = None;
                    } else {
                        input.formula = lp.formula_for_target(
                            src_i,
                            src_j,
                            rr,
                            cc,
                            &target_sheet_name,
                        );
                    }
                    if matches!(mode, 1 | 2 | 5) {
                        input.value = input.value.without_character_formatting();
                    }
                    if lp.text.plain || matches!(mode, 1 | 2) {
                        let base = self.wb.sheet(si).style_of(rr, cc);
                        text_style = lp.text.land((src_i, src_j), &mut input, base, &mut self.wb.styles);
                    }
                    lp.text.bind_landed_formula(&mut input, sources.as_mut());
                    let sh = self.wb.sheet_mut(si);
                    if !sh.is_redundant_spill_clear(rr, cc, &input) {
                        let declared = if transpose { lp.declarations.at(j, i) } else { lp.declarations.at(i, j) };
                        sh.set_with_dynamic_declaration(rr, cc, input, declared);
                    }
                }
                let style = match mode {
                    _ if lp.text.plain && mode != 3 => text_style,
                    1 | 2 | 9 => text_style,
                    3 => {
                        let dst_sid = self.wb.sheet(si).style_of(rr, cc);
                        Some(self.paste_only_format_id_on(si, dst_sid, sid))
                    }
                    5 => {
                        let dst_sid = self.wb.sheet(si).style_of(rr, cc);
                        Some(crate::clipboard::paste_style(
                            &mut self.wb.styles, sheetcore::transfer::AttributeTransferMode::CopyNumberFormatOnly, dst_sid, sid,
                        ))
                    }
                    7 => {
                        let dst_sid = self.wb.sheet(si).style_of(rr, cc);
                        let raw = crate::clipboard::paste_style(
                            &mut self.wb.styles,
                            sheetcore::transfer::AttributeTransferMode::CopyWithoutBorders,
                            dst_sid,
                            sid,
                        );
                        Some(self.paste_only_format_id_on(si, dst_sid, raw))
                    }
                    _ => {
                        let dst_sid = self.wb.sheet(si).style_of(rr, cc);
                        Some(self.paste_only_format_id_on(si, dst_sid, sid))
                    }
                };
                if let Some(style) = style {
                    self.wb.sheet_mut(si).set_style(rr, cc, style);
                }
            }
        }
        if let Some(proof) = &groups {
            if let Some(edit) = &array_edit {
                self.wb.apply_array_edits(std::slice::from_ref(edit));
            }
            if restore_input {
                self.wb.restore_paste_results(si, &proof.original);
            } else if keep_formula {
                self.wb.apply_copied_results(si, &proof.incoming);
            }
        }
        if change_runs {
            lp.declarations.apply_option_runs(&mut self.wb, si, dst_rows, c0, w as u32, mode);
        }
        before_runs.complete(&self.wb,new_before.iter().map(|(r,c,v,_)|(si,*r,*c,v.as_ref())));
        // finish drops unchanged literals, including newly formatted text.
        undo_runs.complete_deltas(&self.wb, txn.iter());
        let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
        let touched: Vec<_> = deltas.iter()
            .map(|d| (si, d.row, d.col)).collect();
        if room_original.is_none() && (self.net.is_some() || self.doc.collab.room_lost) {
            let styles: Vec<_> = deltas.iter().filter(|d| d.before_style != d.after_style)
                .map(|d| (si, d.row, d.col)).collect();
            self.broadcast_cell_styles(&styles);
        }
        let undo_id_before = self.undo.top_undo_id();
        if let Some(before) = before_sheet {
            // Keep the previously accepted badge until a room operation succeeds.
            let previous_badge = room_original.as_ref().map(|_| lp.clone());
            let sh = self.wb.sheet_mut(si);
            if change_cf && let Some(rules) = &mut lp.cf {
                sh.cf.clone_from(&rules.original);
                if wants_cf {
                    let tile = if transpose { (rules.tile.1, rules.tile.0) } else { rules.tile };
                    rules.source.paste(sh, c0, tile, size, |i| dst_rows.at(i), transpose, None);
                }
                sh.cf_dirty = true;
                sh.bump_display_style_revision();
                rules.expected = if wants_cf { std::sync::Arc::new(sh.cf.clone()) } else { rules.original.clone() };
            }
            if change_dv && let Some(dv) = &mut lp.dv {
                dv.reapply(sh, c0, size, dst_rows, transpose, wants_dv);
            }
            if let Some(original) = room_original {
                lp.rect = (r0, c0, dst_rows.at(h as u32 - 1), c0 + w as u32 - 1);
                lp.mode = mode;
                lp.before = new_before;
                lp.before_runs = before_runs;
                lp.before_declarations = before_declarations;
                lp.popup_open = false;
                if !self.submit_room_paste_with_sources(original, false, Some(lp), [], sources) {
                    self.editor.last_paste = previous_badge;
                }
                return;
            }
            let recalc = if groups.is_some() {
                sheetcore::tx::RecalcScope::Full
            } else {
                sheetcore::tx::RecalcScope::None
            };
            self.commit_cow_batch_tx("更改粘贴方式",si,&before,(si,r0,c0),recalc,true);
        } else { undo_runs.record(self,"更改粘贴方式",deltas); }
        if self.undo.top_undo_id() != undo_id_before
            && let (Some(session), Some((before, shared))) = (sources, prior_links)
        {
            self.commit_cross_book_links(session, before, shared);
        }
        // An array option already returned through the room transaction, or
        // committed locally with full recalculation. It needs no second pass.
        if groups.is_none() && self.undo.top_undo_id() != undo_id_before && !touched.is_empty() {
            self.recalc_and_broadcast(&touched);
        }
        let new_rect = (r0, c0, dst_rows.at(h as u32 - 1), c0 + w as u32 - 1);
        if mode == 4 || lp.mode == 4 {
            self.sel = (r0, c0);
            self.sel_end = (new_rect.2, new_rect.3);
        }
        self.install_last_paste(Some(LastPasteState {
            before_runs, declarations: lp.declarations,
            before_declarations,
            cf: lp.cf,
            dv: lp.dv,
            target: lp.target,
            generation: self.doc_gen,
            selection: self.paste_selection_stamp(),
            rect: new_rect,
            original_rows: lp.original_rows,
            cells: lp.cells,
            text: lp.text,
            mode,
            before: new_before,
            popup_open: false,
        }));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalDateTime {
    pub(crate) year: i32,
    pub(crate) month: u32,
    pub(crate) day: u32,
    pub(crate) hour: u32,
    pub(crate) minute: u32,
    pub(crate) second: u32,
}

impl LocalDateTime {
    /// 获取操作系统本地日期时间：Windows 走 `GetLocalTime` 尊重本机真实时区与夏令时。
    pub(crate) fn now() -> Self {
        #[cfg(windows)]
        {
            #[repr(C)]
            struct WinSystemTime {
                w_year: u16,
                w_month: u16,
                w_day_of_week: u16,
                w_day: u16,
                w_hour: u16,
                w_minute: u16,
                w_second: u16,
                w_milliseconds: u16,
            }
            unsafe extern "system" {
                fn GetLocalTime(lp_system_time: *mut WinSystemTime);
            }
            let mut st = WinSystemTime {
                w_year: 0,
                w_month: 0,
                w_day_of_week: 0,
                w_day: 0,
                w_hour: 0,
                w_minute: 0,
                w_second: 0,
                w_milliseconds: 0,
            };
            unsafe { GetLocalTime(&mut st) };
            Self {
                year: i32::from(st.w_year),
                month: u32::from(st.w_month),
                day: u32::from(st.w_day),
                hour: u32::from(st.w_hour),
                minute: u32::from(st.w_minute),
                second: u32::from(st.w_second),
            }
        }
        #[cfg(not(windows))]
        {
            use std::time::{SystemTime, UNIX_EPOCH};
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let days = secs.div_euclid(86_400);
            let day_secs = secs.rem_euclid(86_400) as u32;
            let z = days + 719_468;
            let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
            let doe = (z - era * 146_097) as u64;
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
            let y = yoe as i64 + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
            Self {
                year,
                month: m as u32,
                day: d as u32,
                hour: day_secs / 3600,
                minute: (day_secs % 3600) / 60,
                second: day_secs % 60,
            }
        }
    }

    pub(crate) fn date_serial(self, sys: sheetcore::model::DateSystem) -> f64 {
        sheetcore::formula::functions::date_to_serial_in(sys, self.year, self.month, self.day)
            .unwrap_or(0.0)
    }

    pub(crate) fn time_serial(self) -> f64 {
        let day_secs = (self.hour * 3600 + self.minute * 60 + self.second) as f64;
        day_secs / 86_400.0
    }

    pub(crate) fn format_for_edit(self, is_time: bool) -> String {
        if is_time {
            format!("{:02}:{:02}", self.hour, self.minute)
        } else {
            format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
        }
    }
}

#[cfg(test)]
mod wps_tools_defect_tests {
    use super::*;
    use sheetcore::model::{Cell, CellRef, Value};
    use sheetcore::protection::SheetProtection;

    fn text_cell(s: &str) -> Cell {
        Cell { value: Value::Text(s.into()), formula: None }
    }

    fn num_cell(n: f64) -> Cell {
        Cell { value: Value::Number(n), formula: None }
    }

    #[test]
    fn filter_by_cell_value_and_color_allow_autofilter_on_protected_sheet() {
        let _env = crate::test_env::TestEnv::new("wps-filter-by-cell-prot");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let red_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some([255, 200, 200]);
            app.wb.styles.intern(st)
        };
        app.wb.sheet_mut(0).set(0, 0, text_cell("部门"));
        app.wb.sheet_mut(0).set(1, 0, text_cell("财务"));
        app.wb.sheet_mut(0).set_style(1, 0, red_sid);
        app.wb.sheet_mut(0).set(2, 0, text_cell("研发"));

        // Protected sheet with allow_auto_filter = true (cells remain locked!).
        let mut prot = SheetProtection::default();
        prot.perms.auto_filter = true;
        app.wb.sheet_mut(0).protection = Some(prot);
        app.sel = (1, 0);
        app.sel_end = (1, 0);

        app.filter_by_cell_value();
        assert!(
            app.wb.sheet(0).hidden_rows.contains(&2),
            "filter_by_cell_value must succeed on protected sheet when auto_filter is allowed; status={}",
            app.status
        );

        app.wb.sheet_mut(0).filter = None;
        app.wb.sheet_mut(0).hidden_rows.clear();
        app.filter_by_cell_fill_color();
        assert!(
            app.wb.sheet(0).hidden_rows.contains(&2),
            "filter_by_cell_color must succeed on protected sheet when auto_filter is allowed; status={}",
            app.status
        );
    }

    #[test]
    fn merge_same_cells_enforces_format_cells_pivot_full_cse_and_preserves_rich_undo() {
        let _env = crate::test_env::TestEnv::new("wps-merge-same-cells-guards");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let unlocked_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.locked = false;
            app.wb.styles.intern(st)
        };
        app.wb.sheet_mut(0).set(0, 0, text_cell("相同"));
        app.wb.sheet_mut(0).set(1, 0, text_cell("相同"));
        app.wb.sheet_mut(0).set_style(0, 0, unlocked_sid);
        app.wb.sheet_mut(0).set_style(1, 0, unlocked_sid);
        let mut bold_run = sheetcore::richtext::RichRun::plain("相同");
        bold_run.bold = true;
        let rich_runs = vec![bold_run];
        app.wb.sheet_mut(0).rich.insert((1, 0), rich_runs.clone());

        // 1) Protected sheet with unlocked cells but format_cells = false -> MUST reject
        let mut prot = SheetProtection::default();
        prot.perms.format_cells = false;
        app.wb.sheet_mut(0).protection = Some(prot);
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        app.merge_same_cells();
        assert!(app.wb.sheet(0).merges.is_empty(), "must enforce ProtOp::FormatCells");
        app.wb.sheet_mut(0).protection = None;

        // 2) Full-coverage CSE array A1:A2 -> MUST reject (not just partial CSE!)
        app.wb.sheet_mut(0).arrays.push((CellRef::new(0, 0), (0, 0, 1, 0)));
        app.merge_same_cells();
        assert!(app.wb.sheet(0).merges.is_empty(), "must reject full-coverage CSE array");
        assert!(app.status.contains("数组公式"), "{}", app.status);
        app.wb.sheet_mut(0).arrays.clear();

        // 3) Pivot overlap -> MUST reject
        let sid = app.wb.sheet(0).identity;
        app.wb.external_pivots.push(
            sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
                sid,
                "PT1".into(),
                "xl/pivotTables/pt1.xml".into(),
                (0, 0, 2, 1),
            ),
        );
        app.merge_same_cells();
        assert!(app.wb.sheet(0).merges.is_empty(), "must reject pivot overlap");
        app.wb.external_pivots.clear();

        // 4) Unprotected clean merge -> removes A2 rich text and Undo restores A2 rich text
        app.merge_same_cells();
        assert_eq!(app.wb.sheet(0).merges.iter().copied().collect::<Vec<_>>(), vec![(0, 0, 1, 0)]);
        assert!(!app.wb.sheet(0).rich.contains_key(&(1, 0)), "slave rich cleared on merge");

        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).merges.is_empty());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("相同".into()));
        assert_eq!(
            app.wb.sheet(0).rich.get(&(1, 0)),
            Some(&rich_runs),
            "Undo of merge_same_cells must restore slave cell rich text"
        );
    }

    #[test]
    fn head_stat_advances_past_merges_and_hidden_rows_and_blocks_spanning_inserts() {
        let _env = crate::test_env::TestEnv::new("wps-head-stat-guards");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);

        // Setup: row 0 header, rows 1..=2 numeric data in cols 1..=2, merge C2:E2 (1,2,1,4)
        app.wb.sheet_mut(0).set(0, 1, text_cell("一月"));
        app.wb.sheet_mut(0).set(0, 2, text_cell("二月"));
        app.wb.sheet_mut(0).set(1, 1, num_cell(10.0));
        app.wb.sheet_mut(0).set(1, 2, num_cell(20.0));
        app.wb.sheet_mut(0).set(2, 1, num_cell(30.0));
        app.wb.sheet_mut(0).set(2, 2, num_cell(40.0));
        app.wb.sheet_mut(0).merges.push((1, 2, 1, 4)); // C2:E2

        // 1) AppendRowSummaryRight on rows 1..=2 must advance target_c past C2:E2 -> col 5 (F)
        app.sel = (1, 0);
        app.sel_end = (2, sheetcore::sync::MAX_COLS - 1);
        app.apply_head_stat_formula(
            crate::ctx_menu_ops::HeadStatTarget::AppendRowSummaryRight,
            crate::ctx_menu_ops::HeadStatFunc::Sum,
        );
        assert_eq!(app.wb.sheet(0).formula_of(1, 5), Some("=SUM(B2:C2)"), "status={}", app.status);
        assert!(app.wb.sheet(0).get(1, 3).is_none(), "must NOT write into merge slave D2");

        // 2) AppendColSummaryBelow on cols 1..=2 with hidden row 3 and merge B5:B6 -> advances to row 6 (row 7)
        app.wb.sheet_mut(0).hidden_rows.insert(3);
        app.wb.sheet_mut(0).merges.push((4, 1, 5, 1)); // B5:B6
        app.sel = (0, 1);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 2);
        app.apply_head_stat_formula(
            crate::ctx_menu_ops::HeadStatTarget::AppendColSummaryBelow,
            crate::ctx_menu_ops::HeadStatFunc::Sum,
        );
        assert_eq!(
            app.wb.sheet(0).formula_of(6, 1),
            Some("=SUM(B2:B3)"),
            "must skip filter-hidden row 3 and merge B5:B6; status={}",
            app.status
        );
        assert!(app.wb.sheet(0).get(3, 1).is_none(), "must not write onto filter-hidden row 3");
        assert!(app.wb.sheet(0).get(4, 1).is_none(), "must not write onto merge B5:B6");

        // 3) InsertSummaryRowBelow spanning a vertical merge (rows 1..=3 at col 0) -> rejected cleanly
        app.wb.sheet_mut(0).merges.push((1, 0, 3, 0));
        app.sel = (1, 0);
        app.sel_end = (2, sheetcore::sync::MAX_COLS - 1);
        let before_undo = app.undo.depth();
        app.apply_head_stat_formula(
            crate::ctx_menu_ops::HeadStatTarget::InsertSummaryRowBelow,
            crate::ctx_menu_ops::HeadStatFunc::Sum,
        );
        assert!(app.status.contains("合并单元格"), "{}", app.status);
        assert_eq!(app.undo.depth(), before_undo);

        // 4) InsertSummaryColRight spanning a CSE array (cols 1..=3 at row 0) -> rejected cleanly
        app.wb.sheet_mut(0).merges.clear();
        app.wb.sheet_mut(0).arrays.push((CellRef::new(0, 1), (0, 1, 0, 3)));
        app.sel = (0, 1);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 2);
        app.apply_head_stat_formula(
            crate::ctx_menu_ops::HeadStatTarget::InsertSummaryColRight,
            crate::ctx_menu_ops::HeadStatFunc::Sum,
        );
        assert!(app.status.contains("数组公式"), "{}", app.status);
        assert_eq!(app.undo.depth(), before_undo);
    }

    #[test]
    fn reapply_last_paste_transpose_guards_merges_and_retranslates_formulas() {
        let _env = crate::test_env::TestEnv::new("wps-reapply-last-paste-transpose");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        // Source A1:B1 with relative formulas referencing C1 (=C1) and C2 (=C2)
        app.wb.sheet_mut(0).set(0, 2, num_cell(10.0));
        app.wb.sheet_mut(0).set(1, 2, num_cell(20.0));
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: Some("=C1".into()) });
        app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(20.0), formula: Some("=C2".into()) });
        // Pre-existing merge D2:E2 overlaps the transposed target (D1:D2) but NOT the initial paste (D1:E1).
        app.wb.sheet_mut(0).merges.push((1, 3, 1, 4));

        // 1) Copy A1:B1 and paste at D1 (0, 3) -> D1:E1 succeeds; switching to Transpose (mode == 4) MUST reject cleanly
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        app.clip_copy(false, &ctx);
        app.clipboard.clip_stamp = None;
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheet(0).formula_of(0, 3), Some("=F1"));
        assert_eq!(app.wb.sheet(0).formula_of(0, 4), Some("=F2"));
        assert!(app.editor.last_paste.is_some());

        app.reapply_last_paste(4);
        assert!(app.status.contains("合并单元格"), "{}", app.status);
        assert!(app.wb.sheet(0).get(1, 3).is_none(), "must not write into merge at D2");
        assert_eq!(app.wb.sheet(0).formula_of(0, 4), Some("=F2"), "initial paste E1 preserved on reject");
        assert!(app.editor.last_paste.is_some(), "badge preserved after rejected transpose");

        // 2) Paste at clean destination G1 (0, 6) -> mode == 4 transposes to G1:G2 with exact re-translated formulas:
        //    src (0, 0) "=C1" -> dst (0, 6) => dr=0, dc=+6 => "=I1"
        //    src (0, 1) "=C2" -> dst (1, 6) => dr=+1, dc=+5 => "=H3"
        app.sel = (0, 6);
        app.sel_end = (0, 6);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheet(0).formula_of(0, 6), Some("=I1"));
        assert_eq!(app.wb.sheet(0).formula_of(0, 7), Some("=I2"));

        app.reapply_last_paste(4);
        assert_eq!(app.wb.sheet(0).formula_of(0, 6), Some("=I1"));
        assert_eq!(
            app.wb.sheet(0).formula_of(1, 6),
            Some("=H3"),
            "transposed formula must re-translate from untranslated source coords (0,1)->(1,6)"
        );
        assert!(app.wb.sheet(0).get(0, 7).is_none(), "old non-transposed H1 restored");
    }
}
