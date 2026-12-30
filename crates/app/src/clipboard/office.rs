//! Import of external Office clipboard formats and conversion to cells and styles.

use crate::{NoticeBanner, NoticeLevel, SheetApp, office_clipboard};
use sheetcore::{Cell, Value};

fn is_calendar_cell(
    sb: &sheetcore::clipboard_xmlss::SparseBlock,
    sc: &sheetcore::clipboard_xmlss::SparseCell,
    calendar: &[bool],
) -> bool {
    if sc.calendar_number {
        return true;
    }
    let sid = if sc.style_idx != 0 {
        sc.style_idx
    } else if !sc.has_explicit_style
        && let Ok(idx) = sb.col_styles.binary_search_by_key(&sc.col, |&(c, _)| c)
    {
        sb.col_styles[idx].1
    } else {
        return false;
    };
    calendar.get(sid as usize).copied().unwrap_or(false)
}

fn rebase_xmlss_date_serial(
    n: f64,
    src_sys: sheetcore::model::DateSystem,
    dst_sys: sheetcore::model::DateSystem,
) -> f64 {
    if src_sys == dst_sys || !n.is_finite() {
        return n;
    }
    if let Some((y, m, d)) = sheetcore::formula::serial_to_date_in(src_sys, n)
        && let Some(base) = sheetcore::formula::date_to_serial_in(dst_sys, y, m, d)
    {
        return base + n.rem_euclid(1.0);
    }
    if !src_sys.is_1904() && n >= 0.0 && n < 1.0 {
        return n;
    }
    if src_sys.is_1904() {
        n + sheetcore::model::DateSystem::OFFSET
    } else {
        n - sheetcore::model::DateSystem::OFFSET
    }
}

/// When pasting an XMLSS `SparseBlock` across differing 1900 / 1904 date systems, rebase
/// `Kind::Number` cells whose effective style is a calendar date format by ±1462 days
/// (consistent with `sheetcore` 1900↔1904 conversion). `Kind::DateTime` ISO values are
/// already decoded directly into `target_sys` via `iso_to_serial`.
pub(super) fn rebase_sparse_block_dates(
    sb: &mut sheetcore::clipboard_xmlss::SparseBlock,
    target_sys: sheetcore::model::DateSystem,
) {
    let src_sys = if sb.date1904 {
        sheetcore::model::DateSystem::D1904
    } else {
        sheetcore::model::DateSystem::D1900
    };
    if src_sys == target_sys {
        return;
    }
    let calendar: Vec<bool> = sb
        .styles
        .iter()
        .map(|style| {
            !style.num_format.is_empty() && sheetcore::style::is_calendar_format(&style.num_format)
        })
        .collect();
    for i in 0..sb.cells.len() {
        if sb.cells[i].kind != sheetcore::clipboard_xmlss::Kind::Number {
            continue;
        }
        let is_date = is_calendar_cell(sb, &sb.cells[i], &calendar);
        if !is_date {
            continue;
        }
        let raw = sb.cells[i].text.trim();
        let parsed = if raw.contains(',') {
            raw.replace(',', "").parse::<f64>().ok()
        } else {
            raw.parse::<f64>().ok()
        };
        if let Some(n) = parsed.filter(|v| v.is_finite()) {
            let rebased = rebase_xmlss_date_serial(n, src_sys, target_sys);
            if rebased.is_finite() {
                sb.cells[i].text = rebased.to_string();
            }
        }
    }
    sb.date1904 = target_sys.is_1904();
}

#[derive(Hash, PartialEq, Eq)]
pub(super) struct OfficeStyleKey<'a> {
    base_id: u16,
    bold: bool,
    italic: bool,
    underline: (bool, bool, bool),
    strike: bool,
    fill: Option<[u8; 3]>,
    color: Option<[u8; 3]>,
    halign: u8,
    valign: u8,
    wrap: bool,
    border: Option<[u8; 3]>,
    borders: [Option<[u8; 3]>; 4],
    pub border_styles: [u8; 4],
    font: &'a str,
    size_bits: u32,
    num_format: &'a str,
}

impl<'a> OfficeStyleKey<'a> {
    fn from_cell(base_id: u16, cell: &'a office_clipboard::OfficeCell) -> Self {
        Self {
            base_id,
            bold: cell.bold,
            italic: cell.italic,
            underline: (cell.underline, cell.double_underline, cell.accounting_underline),
            strike: cell.strike,
            fill: cell.fill,
            color: cell.color,
            halign: cell.halign,
            valign: cell.valign,
            wrap: cell.wrap,
            border: cell.border,
            borders: cell.borders,
            border_styles: cell.border_styles,
            font: cell.font.as_str(),
            size_bits: if cell.size > 0.0 { cell.size.to_bits() } else { 0 },
            num_format: cell.num_format.as_str(),
        }
    }

    pub(super) fn from_xmlss(base_id: u16, cell: &'a sheetcore::clipboard_xmlss::Style) -> Self {
        Self {
            base_id,
            bold: cell.bold,
            italic: cell.italic,
            underline: (cell.underline, cell.double_underline, cell.accounting_underline),
            strike: cell.strike,
            fill: cell.fill,
            color: cell.color,
            halign: cell.halign,
            valign: cell.valign,
            wrap: cell.wrap,
            border: cell.border,
            borders: cell.borders,
            border_styles: cell.border_styles,
            font: cell.font.as_str(),
            size_bits: if cell.size > 0.0 { cell.size.to_bits() } else { 0 },
            num_format: cell.num_format.as_str(),
        }
    }

    pub(super) fn resolve(&self, styles: &mut sheetcore::style::StyleTable) -> Option<u16> {
        let size = f32::from_bits(self.size_bits);
        let mut st = styles.get(self.base_id).clone();
        let mut style_changed = false;
        if self.bold != st.bold {
            st.bold = self.bold;
            style_changed = true;
        }
        if self.italic != st.italic {
            st.italic = self.italic;
            style_changed = true;
        }
        if (st.underline, st.double_underline, st.accounting_underline)
            != self.underline
        {
            st.underline = self.underline.0;
            st.double_underline = self.underline.1;
            st.accounting_underline = self.underline.2;
            style_changed = true;
        }
        if self.strike != st.strikethrough {
            st.strikethrough = self.strike;
            style_changed = true;
        }
        if let Some(fill) = self.fill {
            st.fill = Some(fill);
            style_changed = true;
        }
        if let Some(color) = self.color {
            st.color = color;
            style_changed = true;
        }
        if self.halign != 0 && self.halign != st.halign {
            st.halign = self.halign;
            style_changed = true;
        }
        let mapped_va = match self.valign { 2 => 1, 1 => 2, _ => 0 };
        if mapped_va != 0 && mapped_va != st.valign {
            st.valign = mapped_va;
            style_changed = true;
        }
        if self.wrap != st.wrap {
            st.wrap = self.wrap;
            style_changed = true;
        }
        if self.borders.iter().any(|b| b.is_some()) {
            // self.borders = [Top, Bottom, Left, Right] -> st.border = [Left, Right, Top, Bottom]
            for (src_i, dst_i) in [(0, 2), (1, 3), (2, 0), (3, 1)] {
                if let Some(bc) = self.borders[src_i] {
                    st.border[dst_i].style = self.border_styles[src_i].max(1);
                    st.border[dst_i].color = bc;
                }
            }
            style_changed = true;
        } else if let Some(bc) = self.border {
            for side in st.border.iter_mut() {
                if side.style == 0 {
                    side.style = 1;
                    side.color = bc;
                }
            }
            style_changed = true;
        }
        if !self.font.is_empty() {
            let f = sheetcore::style::normalize_font(self.font);
            if f != st.font {
                st.font = f;
                style_changed = true;
            }
        }
        if size > 0.0 && (size - st.size).abs() > 0.01 {
            st.size = size;
            style_changed = true;
        }
        if !self.num_format.is_empty() && self.num_format != st.format {
            st.format = self.num_format.to_owned();
            style_changed = true;
        }
        style_changed.then(|| styles.intern(st))
    }
}

/// 当前行未被跨行单元格覆盖的列段，均为左闭右开。每个有效 rowspan
/// 只登记一次，到期时合并两侧空段，不按覆盖的行数或列数展开。
struct OfficeSpans {
    free: std::collections::BTreeMap<u32, u32>,
    ends: std::collections::BinaryHeap<std::cmp::Reverse<(u32, u32, u32)>>,
}

impl OfficeSpans {
    fn new(width: u32) -> Self {
        Self { free: [(0, width)].into(), ends: Default::default() }
    }

    fn start_row(&mut self, row: u32) {
        use std::cmp::Reverse;
        while let Some(&Reverse((end, mut left, mut right))) = self.ends.peek() {
            if end > row { break; }
            self.ends.pop();
            if let Some((&start, &stop)) = self.free.range(..left).next_back()
                && stop == left
            {
                self.free.remove(&start);
                left = start;
            }
            if let Some(stop) = self.free.remove(&right) {
                right = stop;
            }
            self.free.insert(left, right);
        }
    }

    fn next_free(&self, column: u32) -> Option<(u32, u32)> {
        self.free.range(..=column).next_back().filter(|pair| column < *pair.1)
            .or_else(|| self.free.range(column..).next())
            .map(|(&left, &right)| (left, right))
    }

    fn occupy(&mut self, (start, end): (u32, u32), left: u32, right: u32, until_row: u32) {
        self.free.remove(&start);
        if start < left { self.free.insert(start, left); }
        if right < end { self.free.insert(right, end); }
        self.ends.push(std::cmp::Reverse((until_row, left, right)));
    }
}

struct OfficeLayout {
    rows: u32,
    cols: u32,
    placements: Vec<(usize, usize, u32, u32)>,
    merges: Vec<(u32, u32, u32, u32)>,
}

/// 普通与多区粘贴按同一坐标规则定位。输入格数限制由 HTML 解析器处理，
/// 这里独立核算包含合并覆盖与右移后的外接矩形。离线单区保留稀疏 COW 路径。
fn plan_office_block(
    block: &office_clipboard::OfficeBlock,
    (top, left): (u32, u32),
    multi: bool,
    room: bool,
) -> Result<OfficeLayout, &'static str> {
    use sheetcore::{capacity::checked_total, sync::{MAX_COLS, MAX_ROWS}, undo::MAX_DENSE_RECT_KEYS};

    const BOUNDARY: &str = "粘贴区域超过工作表边界";
    let width = MAX_COLS.saturating_sub(left);
    let height = MAX_ROWS.saturating_sub(top);
    let limit = match (multi, room) {
        (true, true) => super::paste::MAX_ROOM_PASTE_ENTRIES,
        (true, false) | (false, true) => MAX_DENSE_RECT_KEYS,
        (false, false) => usize::MAX,
    };
    let mut spans = OfficeSpans::new(width);
    let mut layout = OfficeLayout { rows: 0, cols: 0, placements: Vec::new(), merges: Vec::new() };
    for (ri, row) in block.rows.iter().enumerate() {
        let r = u32::try_from(ri).map_err(|_| BOUNDARY)?;
        spans.start_row(r);
        let mut col = 0;
        for (ci, cell) in row.iter().enumerate() {
            let free = if spans.ends.is_empty() { (0, width) } else { spans.next_free(col).ok_or(BOUNDARY)? };
            col = col.max(free.0);
            let (rs, cs) = (cell.rowspan.max(1), cell.colspan.max(1));
            let bottom = r.checked_add(rs).filter(|&end| end <= height).ok_or(BOUNDARY)?;
            let right = col.checked_add(cs).filter(|&end| end <= width).ok_or(BOUNDARY)?;
            if right > free.1 {
                return Err("粘贴区域中的合并单元格相互冲突");
            }
            layout.rows = layout.rows.max(bottom);
            layout.cols = layout.cols.max(right);
            if checked_total(0, layout.rows as usize, layout.cols as usize, limit).is_none() {
                return Err(if multi && room {
                    "粘贴区域超过单次 20 万格上限"
                } else {
                    "粘贴区域超过单次 50 万格上限"
                });
            }
            layout.placements.push((ri, ci, r, col));
            if rs > 1 || cs > 1 {
                layout.merges.push((top + r, left + col, top + bottom - 1, left + right - 1));
                if rs > 1 && ri + 1 < block.rows.len() {
                    spans.occupy(free, col, right, bottom);
                }
            }
            col = right;
        }
    }
    Ok(layout)
}

/// 选择性粘贴展开网页表格后的行列数，合并格盖住的位置也计算在内。
pub(crate) fn office_block_shape(
    block: &office_clipboard::OfficeBlock,
) -> Result<(u32, u32), &'static str> {
    plan_office_block(block, (0, 0), true, false).map(|layout| (layout.rows, layout.cols))
}

impl SheetApp {
    /// 日志中对照富格式块和 TSV，不为超大跨度生成逐格占位。
    pub(super) fn office_block_tsv(block: &office_clipboard::OfficeBlock) -> String {
        let width = block
            .rows
            .iter()
            .map(|row| row.iter().map(|c| c.colspan.max(1) as usize).sum())
            .max()
            .unwrap_or(0);
        // 调试输出也不能先展开超长的 HTML 列跨度。
        if sheetcore::capacity::checked_total(0, block.rows.len(), width, office_clipboard::MAX_HTML_CELLS).is_none() {
            return format!("HTML {} × {width}", block.rows.len());
        }
        let est_bytes: usize = block
            .rows
            .iter()
            .map(|row| row.iter().map(|c| c.text.len() + 1).sum::<usize>() + 1)
            .sum();
        let mut tsv = String::with_capacity(est_bytes);
        for (i, row) in block.rows.iter().enumerate() {
            if i > 0 {
                tsv.push('\n');
            }
            let mut ci = 0usize;
            for cell in row {
                if ci > 0 {
                    tsv.push('\t');
                }
                if cell.text.as_bytes().contains(&b'\r') {
                    for part in cell.text.split('\r') {
                        tsv.push_str(part);
                    }
                } else {
                    tsv.push_str(&cell.text);
                }
                ci += 1;
                for _ in 1..cell.colspan.max(1) {
                    tsv.push('\t');
                    ci += 1;
                }
            }
            while ci < width {
                tsv.push('\t');
                ci += 1;
            }
        }
        tsv
    }

    /// 把从 Excel 复制来的块贴进来：值 + 格式 + 合并
    pub(crate) fn paste_office_block(&mut self, block: &office_clipboard::OfficeBlock) -> bool {
        if !self.finish_edit_for_selection_command() {
            return true;
        }
        if block.is_empty() {
            return false;
        }
        let multi = !self.doc.view.extra_sel.is_empty();
        let room = self.net.is_some() || self.doc.collab.room_lost;
        let origin = if multi { (0, 0) } else { self.sel };
        let layout = match plan_office_block(block, origin, multi, room) {
            Ok(layout) => layout,
            Err(message) => {
                self.status = message.into();
                return true;
            }
        };
        if multi {
            return self.paste_office_block_multi(block, layout);
        }
        let (r0, c0) = origin;
        let OfficeLayout { rows, cols, placements, merges: incoming } = layout;
        let area = u64::from(rows) * u64::from(cols);
        let si = self.sheet_idx;
        let Some(dest_rows) = super::PasteRows::new(self.wb.sheet(si), r0, rows) else {
            self.status = "粘贴区域超过工作表边界".into();
            return true;
        };
        let target_rect = (dest_rows.at(0), c0, dest_rows.at(rows - 1), c0 + cols - 1);
        if self.rect_overlaps_any_pivot(si, target_rect) {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return true;
        }
        let use_cow = self.net.is_none() && !self.doc.collab.room_lost && area > sheetcore::undo::COW_BATCH_THRESHOLD as u64;
        let keys = if use_cow { Vec::new() } else { dest_rows.keys(c0, target_rect.3) };
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        if !use_cow {
            req.content_cells = keys.clone();
        }
        dest_rows.append_content_rects(&mut req, c0, target_rect.3);
        let date_system = self.wb.date_system;
        let rich = &self.wb.sheet(si).rich;
        let change_runs = !rich.is_empty() && placements.iter().any(|&(_, _, rr, cc)| {
            rich.contains_key(&(dest_rows.at(rr), c0 + cc))
        });
        if change_runs || self.needs_format_cells_permission(si, |sh, styles| {
            let mut preview = styles.clone();
            placements.iter().any(|&(ri, ci, rr, cc)| {
                let cell = &block.rows[ri][ci];
                let old = sh.style_of(dest_rows.at(rr), c0 + cc);
                let id = OfficeStyleKey::from_cell(old, cell).resolve(&mut preview).unwrap_or(old);
                id != old
                    || (cell.kind == 3 && cell.clip_value(&styles.get(old).format, date_system).1.is_some())
            })
        }) {
            req = req.with_format_cells();
        }
        if !self.preflight_paste_access(&req, "从 Excel 粘贴") {
            return true;
        }
        let logical_target = (r0, c0, target_rect.2, target_rect.3);
        let Some(merge_edit) = self.paste_merge_edit(logical_target, &incoming, None, Some(&dest_rows)) else {
            return true;
        };
        let array_edit = if self.wb.sheet(si).arrays.is_empty() {
            None
        } else {
            // Ragged HTML has holes. Only actual placements and the members
            // cleared by newly added merges participate in array coverage.
            let written: Vec<_> = placements.iter().map(|&(_, _, row, col)| {
                (dest_rows.at(row), c0 + col)
            }).collect();
            let cleared: Vec<_> = merge_edit.iter()
                .flat_map(|edit| edit.added_rects_on_sheet(si))
                .collect();
            let Ok(edit) = self.paste_array_edit(si, &written, &cleared) else { return true };
            edit
        };
        let has_sources = block.rows.iter().flatten().any(|c| {
            c.formula.as_deref().is_some_and(sheetcore::xlinks::is_external_formula)
        });
        let room_original = self.room_paste_original(change_runs || array_edit.is_some() || has_sources);
        let before_cow = (use_cow || array_edit.is_some()).then(|| self.wb.sheet(si).clone());
        let mut added_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
        if let Some(edit) = &merge_edit {
            let Some(changes) = edit.apply(&mut self.wb.sheets, true) else {
                self.status = "粘贴区域中的合并单元格相互冲突".into();
                return true;
            };
            for (sheet, rect, on) in changes {
                if sheet == si && on {
                    added_merges.push(rect);
                }
                if room_original.is_none() && (self.net.is_some() || self.doc.collab.room_lost) {
                    self.queue_or_broadcast_merge(sheet, rect, on);
                }
            }
        }
        let txn = if use_cow { Vec::new() } else { self.txn_begin(&keys) };
        let before_runs = super::PasteRunHistory::capture(&self.wb, txn.iter());
        let mut touched = if use_cow {
            Vec::new()
        } else {
            Vec::with_capacity(block.rows.iter().map(Vec::len).sum())
        };
        // Clear non-anchor cells covered by pasted merges so hidden stale values
        // never remain underneath merged blocks and pollute downstream formulas like SUM().
        if !added_merges.is_empty() {
            let sh = self.wb.sheet_mut(si);
            for (mr1, mc1, mr2, mc2) in added_merges {
                if mr1 == mr2 && mc1 == mc2 {
                    continue;
                }
                if let Some(before) = &before_cow {
                    sh.clear_original_merge_members(before, (mr1, mc1, mr2, mc2));
                    continue;
                }
                for rr in mr1..=mr2 {
                    for cc in mc1..=mc2 {
                        if (rr, cc) == (mr1, mc1) {
                            continue;
                        }
                        if sh.get(rr, cc).is_some_and(|c| !c.is_blank()) {
                            sh.remove(rr, cc);
                            if !use_cow {
                                touched.push((si, rr, cc));
                            }
                        }
                    }
                }
            }
        }
        let before_links = self.wb.capture_external_links();
        let was_shared_links = self.only_shared_cell_edits();
        let mut xmlss_links = self.cross_book_session_for_xmlss();
        let normalized_block = has_sources.then(|| {
                let mut cloned = block.clone();
                for row in &mut cloned.rows {
                    for c in row {
                        if let Some(f) = c.formula.as_deref()
                            && sheetcore::xlinks::is_external_formula(f)
                        {
                            c.formula = Some(xmlss_links.normalize_xmlss_formula(f));
                        }
                    }
                }
                cloned
            });
        let block = normalized_block.as_ref().unwrap_or(block);
        let dst_protected = self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
            std::collections::HashMap::new();
        let mut style_cache: std::collections::HashMap<OfficeStyleKey<'_>, Option<u16>> =
            std::collections::HashMap::new();
        let formats_locked = self.needs_format_cells_permission(si, |_, _| true);
        for &(ri, ci, rel_r, rel_c) in &placements {
            let cell = &block.rows[ri][ci];
            let r = dest_rows.at(rel_r);
            let c = c0 + rel_c;
            if !use_cow {
                touched.push((si, r, c));
            }
                // 格式：按 (基准样式号, Office 样式属性) 缓存去重，避免 10 万格粘贴逐格克隆与重复 intern
                let base_id = self.wb.sheet(si).style_of(r, c);
                let (mut value, suggested) =
                    cell.clip_value(&self.wb.styles.get(base_id).format, date_system);
                let cache_key = OfficeStyleKey::from_cell(base_id, cell);
                let mut resolved_id = match style_cache.get(&cache_key).copied() {
                    Some(cached) => cached,
                    None => {
                        let id_opt = cache_key.resolve(&mut self.wb.styles);
                        style_cache.insert(cache_key, id_opt);
                        id_opt
                    }
                };
                if let Some(format) = suggested {
                    // 声明为日期的格子在权限预检里已按改格式检查过。
                    let locked = formats_locked && cell.kind != 3;
                    let from = resolved_id.unwrap_or(base_id);
                    match self.wb.styles.derive_format(from, &format) {
                        Ok(id) if !locked => resolved_id = Some(id),
                        _ => value = sheetcore::input_parse::value_without_format(value, &format, cell.source_text()),
                    }
                }
                let sh = self.wb.sheet_mut(si);
                sh.set_with_dynamic_declaration(
                    r,
                    c,
                    Cell { value, formula: cell.formula.as_deref().map(|f| f.into()) },
                    false,
                );
                // OfficeBlock has no per-character runs. Equal plain text must
                // replace old character formatting just like a different literal.
                if change_runs && sh.rich.remove(&(r, c)).is_some() {
                    sh.rich_dirty = true;
                    sh.bump_display_style_revision();
                }

                if let Some(id) = resolved_id {
                    let id = if dst_protected {
                        self.wb.protected_format_id(base_id, id, &mut prot_cache)
                    } else {
                        id
                    };
                    self.wb.sheet_mut(si).set_style(r, c, id);
                }
        }

        if let Some(edit) = &array_edit {
            self.wb.apply_array_edits(std::slice::from_ref(edit));
        }
        if let Some(original) = room_original {
            self.submit_room_paste_with_sources(original, false, None, [], Some(xmlss_links));
            return true;
        }
        // Constants are precedents too. Replacing a formula also removes its old edges.
        if let Some(before_sheet) = before_cow {
            self.commit_cross_book_links(xmlss_links, before_links, was_shared_links);
            let committed = self.commit_cow_batch_tx(
                "从 Excel 粘贴",
                si,
                &before_sheet,
                (si, r0, c0),
                sheetcore::tx::RecalcScope::Full,
                merge_edit.is_some() || array_edit.is_some(),
            );
            if committed.is_some() {
                self.sync_rect_for_wrap(target_rect, committed);
            }
            crate::recalc_sched::dispose_large_value(before_sheet);
        } else {
            let paste_delegated_eligible = self.tasks.saving.is_none()
                && self.room_gets_edit(false)
                && self.only_shared_or_pending_outbox_edits();
            if !touched.is_empty() {
                self.commit_cross_book_links(xmlss_links, before_links, was_shared_links);
            }
            self.fast_recalc_cells(&touched);
            let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
            if self.net.is_some() || self.doc.collab.room_lost {
                let style_keys: Vec<_> = deltas.iter().filter(|d| d.before_style != d.after_style)
                    .map(|d| (d.sheet, d.row, d.col)).collect();
                self.broadcast_cell_styles(&style_keys);
            }
            let before_id = self.undo.top_undo_id();
            before_runs.record_with_merges(self, "从 Excel 粘贴", deltas, merge_edit);
            if self.undo.top_undo_id() != before_id && !touched.is_empty() {
                self.broadcast_cells(&touched);
            }
            let after_id = self.undo.top_undo_id();
            if after_id != before_id && paste_delegated_eligible {
                let _ = self.certify_delegated_edit(!touched.is_empty());
            }
            if after_id != before_id {
                self.sync_rect_for_wrap(target_rect, after_id);
            }
        }
        self.editor.last_paste = None;
        self.sel_end = (target_rect.2, target_rect.3);
        self.status = format!("已粘贴 Excel 区域 {rows} 行 × {cols} 列（含格式与合并）");
        if std::env::var_os("SC_CLIP_LOG").is_some() {
            eprintln!("[paste] office 块 {rows}x{cols}");
        }
        true
    }

    fn paste_office_block_multi(&mut self, block: &office_clipboard::OfficeBlock, layout: OfficeLayout) -> bool {
        let OfficeLayout { rows, cols, placements, merges: compact_merges } = layout;
        let target = match self.multi_paste_target(self.sheet_idx, rows, cols) {
            Ok(target) => target,
            Err(message) => {
                self.status = message.into();
                return true;
            }
        };
        let (rows, cols) = (rows as usize, cols as usize);
        let date_system = self.wb.date_system;
        let mut paste_styles = self.wb.styles.clone();
        let mut style_cache: std::collections::HashMap<OfficeStyleKey<'_>, Option<u16>> =
            std::collections::HashMap::new();
        let mut matrix = vec![vec![(Cell::default(), 0u16); cols]; rows];
        for &(ri, ci, rel_r, rel_c) in &placements {
            let cell = &block.rows[ri][ci];
            let (mut value, suggested) = cell.clip_value("", date_system);
            let cache_key = OfficeStyleKey::from_cell(0, cell);
            let mut sid = match style_cache.get(&cache_key).copied() {
                Some(cached) => cached.unwrap_or(0),
                None => {
                    let resolved = cache_key.resolve(&mut paste_styles);
                    style_cache.insert(cache_key, resolved);
                    resolved.unwrap_or(0)
                }
            };
            if let Some(format) = suggested {
                match paste_styles.derive_format(sid, &format) {
                    Ok(id) => sid = id,
                    Err(_) => value = sheetcore::input_parse::value_without_format(value, &format, cell.source_text()),
                }
            }
            matrix[rel_r as usize][rel_c as usize] = (
                Cell {
                    value,
                    formula: cell.formula.as_deref().map(Into::into),
                },
                sid,
            );
        }
        let cross_book = Some(self.cross_book_session_for_xmlss());
        let policy = sheetcore::transfer::CellTransferPolicy::for_op(
            sheetcore::transfer::TransferOpKind::PasteAll,
        );
        let source = super::multi_paste::MultiPasteSource {
            sheet: self.sheet_idx,
            policy,
            matrix: &matrix,
            text: None,
            pre_transpose_tile: (rows as u32, cols as u32),
            source_styles: &paste_styles,
            styles_already_in_wb: false,
            coords: None,
            xmlss_formulas: false,
            ps_op: 0,
            transpose: false,
            skip_blanks: false,
            handle_merges: true,
            compact_merges: &compact_merges,
            clear_added_merge_interiors: true,
            dynamic_anchors: None,
            copied_runs: None,
            clip_cf: None,
            clip_dv: None,
            clip_notes: &[],
            clip_threads: &[],
            comments_only_notes: None,
            comments_only_threads: None,
            src_col_widths: &[],
        };
        let _ = self.paste_multi_selection_to(
            target,
            source,
            cross_book,
            "从 Excel 粘贴",
            "已粘贴 Excel 区域到",
            "Pasted Excel block",
        );
        true
    }

    /// 把外部 Excel/WPS 富剪贴板（XMLSS / HTML）转为单元格与样式矩阵，供选择性粘贴和 WPS 粘贴变体共用。
    pub(crate) fn materialize_rich_clipboard_matrix(
        &mut self,
        rich: office_clipboard::RichClipboard,
        styles: &mut sheetcore::style::StyleTable,
    ) -> Option<super::text::ClipTable> {
        let date_sys = self.wb.date_system;
        match rich {
            office_clipboard::RichClipboard::Sparse(mut sb) => {
                rebase_sparse_block_dates(&mut sb, date_sys);
                let h = sb.rows as usize;
                let w = sb.cols as usize;
                if h == 0 || w == 0 || (h as u64) * (w as u64) > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
                    self.status = "外部剪贴板区域过大或为空".into();
                    return None;
                }
                let mut grid = vec![vec![(sheetcore::model::Cell::default(), 0u16); w]; h];
                let mut sty_map: Vec<u16> = Vec::with_capacity(sb.styles.len());
                for s in &sb.styles {
                    let mut st = sheetcore::style::CellStyle::default();
                    st.bold = s.bold;
                    st.italic = s.italic;
                    st.underline = s.underline;
                    st.double_underline = s.double_underline;
                    st.accounting_underline = s.accounting_underline;
                    st.strikethrough = s.strike;
                    st.fill = s.fill;
                    if let Some(c) = s.color { st.color = c; }
                    st.halign = s.halign;
                    st.valign = match s.valign { 2 => 1, 1 => 2, _ => 0 };
                    st.wrap = s.wrap;
                    if !s.font.is_empty() { st.font = sheetcore::style::normalize_font(&s.font); }
                    if s.size > 0.0 { st.size = s.size; }
                    if !s.num_format.is_empty() { st.format = s.num_format.clone(); }
                    if s.borders.iter().any(|b| b.is_some()) {
                        for (si_b, di_b) in [(0, 2), (1, 3), (2, 0), (3, 1)] {
                            if let Some(bc) = s.borders[si_b] {
                                st.border[di_b].style = s.border_styles[si_b].max(1);
                                st.border[di_b].color = bc;
                            }
                        }
                    } else if let Some(bc) = s.border {
                        for side in &mut st.border { side.style = 1; side.color = bc; }
                    }
                    sty_map.push(styles.intern(st));
                }
                for &(rel_col, style_idx) in &sb.col_styles {
                    let cc = rel_col as usize;
                    if cc >= w {
                        continue;
                    }
                    let sid = sty_map.get(style_idx as usize).copied().unwrap_or(0);
                    if sid != 0 {
                        for row in &mut grid {
                            row[cc].1 = sid;
                        }
                    }
                }
                for sc in &sb.cells {
                    let (rr, cc) = (sc.row as usize, sc.col as usize);
                    if rr >= h || cc >= w { continue; }
                    // Resolve relative R1C1 only after filtered rows, tiling and transpose are known.
                    let formula: Option<std::sync::Arc<str>> = sc.r1c1_formula.as_deref().map(Into::into);
                    let mut sid = sty_map.get(sc.style_idx as usize).copied().unwrap_or(0);
                    let source_format = &styles.get(sid).format;
                    let (val, suggested) = super::text::clip_value(
                        Some(sc.kind), &sc.text, source_format, formula.is_some(), date_sys,
                    );
                    if let Some(format) = suggested {
                        sid = styles.derive_format(sid, &format).unwrap_or(sid);
                    }
                    grid[rr][cc] = (sheetcore::model::Cell { value: val, formula }, sid);
                }
                Some(super::text::ClipTable { rows: grid, ..Default::default() })
            }
            office_clipboard::RichClipboard::Block(blk) => {
                // 与普通粘贴用同一套定位，合并格后面的数字留在自己的列里。
                let layout = match plan_office_block(&blk, (0, 0), true, false) {
                    Ok(layout) => layout,
                    Err(message) => {
                        self.status = message.into();
                        return None;
                    }
                };
                let mut grid: super::text::ClipRows = Vec::new();
                grid.resize_with(layout.rows as usize, Vec::new);
                let mut clip_text = super::text::ClipText::default();
                let mut style_cache: std::collections::HashMap<OfficeStyleKey<'_>, u16> =
                    std::collections::HashMap::new();
                for &(ri, ci, at_row, at_col) in &layout.placements {
                    let cell = &blk.rows[ri][ci];
                    let covered = (at_row + cell.rowspan.max(1)) as usize;
                    let right = (at_col + cell.colspan.max(1)) as usize;
                    for row in &mut grid[at_row as usize..covered] {
                        if row.len() < right {
                            row.resize_with(right, Default::default);
                        }
                    }
                    let cache_key = OfficeStyleKey::from_cell(0, cell);
                    let mut sid = match style_cache.get(&cache_key).copied() {
                        Some(id) => id,
                        None => {
                            let mut st = sheetcore::style::CellStyle::default();
                            st.bold = cell.bold;
                            st.italic = cell.italic;
                            st.underline = cell.underline;
                            st.double_underline = cell.double_underline;
                            st.accounting_underline = cell.accounting_underline;
                            st.strikethrough = cell.strike;
                            st.fill = cell.fill;
                            if let Some(c) = cell.color { st.color = c; }
                            st.halign = cell.halign;
                            st.valign = match cell.valign { 2 => 1, 1 => 2, _ => 0 };
                            st.wrap = cell.wrap;
                            if !cell.font.is_empty() { st.font = sheetcore::style::normalize_font(&cell.font); }
                            if cell.size > 0.0 { st.size = cell.size; }
                            if !cell.num_format.is_empty() { st.format = cell.num_format.clone(); }
                            if cell.borders.iter().any(|b| b.is_some()) {
                                for (si_b, di_b) in [(0, 2), (1, 3), (2, 0), (3, 1)] {
                                    if let Some(bc) = cell.borders[si_b] {
                                        st.border[di_b].style = cell.border_styles[si_b].max(1);
                                        st.border[di_b].color = bc;
                                    }
                                }
                            } else if let Some(bc) = cell.border {
                                for side in &mut st.border { side.style = 1; side.color = bc; }
                            }
                            let id = styles.intern(st);
                            style_cache.insert(cache_key, id);
                            id
                        }
                    };
                    let (val, suggested) = cell.clip_value("", date_sys);
                    if let Some(format) = &suggested {
                        sid = styles.derive_format(sid, format).unwrap_or(sid);
                    }
                    if cell.formula.as_deref().is_some_and(sheetcore::xlinks::is_external_formula) {
                        clip_text.external_candidates.push((at_row, at_col));
                    }
                    if cell.kind == 5 {
                        // 只粘贴数值时不带来源样式，要按目标格重新落格。
                        clip_text.push(at_row, at_col, cell.source_text(), &val, suggested);
                    }
                    grid[at_row as usize][at_col as usize] = (
                        sheetcore::model::Cell {
                            value: val,
                            formula: cell.formula.as_deref().map(Into::into),
                        },
                        sid,
                    );
                }
                let text = clip_text.finish(&grid);
                Some(super::text::ClipTable { rows: grid, text })
            }
            office_clipboard::RichClipboard::HtmlTruncated(limit) => {
                self.report_html_clipboard_limit(limit);
                None
            }
        }
    }

    pub(super) fn report_html_clipboard_limit(&mut self, limit: office_clipboard::HtmlLimitKind) {
        let msg = limit.user_message();
        self.status = msg.clone();
        self.set_notice(NoticeBanner {
            level: NoticeLevel::Warn,
            title: "剪贴板 HTML 数据超限，已中止粘贴".into(),
            detail: msg,
            actions: Vec::new(),
            tag: Some("clipboard_html_limit"),
            target_doc_uid: Some(self.doc_uid),
        });
    }

    /// 自检：读系统剪贴板里的 HTML 表格并粘贴
    pub(crate) fn paste_probe(&mut self) {
        if std::env::var("SC_PASTE_HTML").is_err() || self.probes.paste_done || self.tasks.open_rx.is_some() {
            return;
        }
        self.probes.paste_done = true;
        // SC_PASTE_AT="行,列"（0 基）指定粘贴左上角，默认 A1
        let at = std::env::var("SC_PASTE_AT")
            .ok()
            .and_then(|v| {
                let mut it = v.split(',').map(|x| x.trim().parse::<u32>().ok());
                Some((it.next()??, it.next()??))
            })
            .unwrap_or((0, 0));
        self.sel = at;
        self.sel_end = at;
        match office_clipboard::read_table() {
            Some(block) => {
                eprintln!("[paste] 读到表格 {} 行 × {} 列", block.rows.len(), block.cols());
                let ok = self.paste_office_block(&block);
                let sh = self.wb.sheet(self.sheet_idx);
                let a1 = sh.get(0, 0).map(|c| c.value.display()).unwrap_or_default();
                let st = sh.style_of(0, 0);
                let cs = self.wb.styles.get(st);
                eprintln!(
                    "[paste] 成功={ok} A1={a1:?} 粗体={} 填充={:?} 合并数={}",
                    cs.bold,
                    cs.fill,
                    sh.merges.len()
                );
                for (r, c) in [(0u32, 0u32), (0, 1), (1, 0), (1, 1)] {
                    if let Some(x) = sh.get(r, c) {
                        let sid = sh.style_of(r, c);
                        let st = self.wb.styles.get(sid);
                        eprintln!(
                            "[paste] ({r},{c}) 值={:?} 公式={:?} 字体={:?} 字号={} 格式={:?}",
                            x.value.display(),
                            x.formula,
                            st.font,
                            st.size,
                            st.format
                        );
                    }
                }
            }
            None => eprintln!("[paste] 剪贴板里没有 HTML 表格"),
        }
        // SC_PASTE_DUMP="r1,c1,r2,c2"：把粘贴结果按格打印，供三方对拍脚本比对
        if let Ok(spec) = std::env::var("SC_PASTE_DUMP") {
            let n: Vec<u32> = spec.split(',').filter_map(|x| x.trim().parse().ok()).collect();
            if n.len() == 4 {
                let sh = self.wb.sheet(self.sheet_idx);
                for r in n[0]..=n[2] {
                    for c in n[1]..=n[3] {
                        let (val, formula, fmt, bold, fill) = match sh.get(r, c) {
                            Some(cell) => {
                                let sid = sh.style_of(r, c);
                                let st = self.wb.styles.get(sid);
                                (
                                    cell.value.display(),
                                    cell.formula.as_deref().unwrap_or("").to_string(),
                                    st.format.clone(),
                                    st.bold,
                                    st.fill.map(|f| format!("{f:?}")).unwrap_or_default(),
                                )
                            }
                            None => (String::new(), String::new(), String::new(), false, String::new()),
                        };
                        eprintln!(
                            "[dump] ({r},{c}) v={val:?} f={formula:?} fmt={fmt:?} bold={bold} fill={fill:?}"
                        );
                    }
                }
                eprintln!("[dump] merges={:?}", sh.merges);
            }
        }
        if std::env::var("SC_PASTE_CHECK").is_ok() {
            // 改一下被引用的格子，看粘进来的公式是不是活的
            let key = (self.sheet_idx, 0u32, 0u32);
            if let Some(c) = self.wb.sheet(self.sheet_idx).get(0, 0).map(|c| c.into_owned()) {
                let mut c2 = c;
                c2.value = Value::Number(5.0);
                self.wb.sheet_mut(self.sheet_idx).set(0, 0, c2);
                self.update_dependency(key);
                sheetcore::formula::recalc_dirty(&mut self.wb, &self.doc.calc.deps, &[key]);
                let b1 = self
                    .wb
                    .sheet(self.sheet_idx)
                    .get(0, 1)
                    .map(|x| x.value.display())
                    .unwrap_or_default();
                eprintln!("[paste] A1=5 后 B1={b1:?}（应 7）");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui;
    use sheetcore::clipboard_xmlss::{Kind, SparseBlock, SparseCell, Style as XmlssStyle};
    use sheetcore::model::DateSystem;

    fn merged_html(rows: u32, cols: u32) -> office_clipboard::OfficeBlock {
        office_clipboard::parse_html_checked(&format!(
            "<table><tr><td rowspan='{rows}' colspan='{cols}'>Total</td></tr></table>"
        )).unwrap()
    }

    #[test]
    fn html_span_plan_counts_effective_area_and_keeps_live_intervals_compact() {
        use sheetcore::sync::{MAX_COLS, MAX_ROWS};
        let _env = crate::test_env::TestEnv::new("html-span-plan-limits");
        for (multi, room, width) in [(true, false, 500), (false, true, 500), (true, true, 200)] {
            for rows in [999, 1000, 1001] {
                let block = merged_html(rows, width);
                let plan = plan_office_block(&block, (0, 0), multi, room);
                assert_eq!(plan.is_ok(), rows <= 1000, "multi={multi}, room={room}, rows={rows}");
                if let Err(message) = plan {
                    let limit = if multi && room { "20 万" } else { "50 万" };
                    assert!(message.contains(limit), "{message}");
                }
            }
        }
        let full = merged_html(MAX_ROWS, MAX_COLS);
        let layout = plan_office_block(&full, (0, 0), false, false).unwrap();
        assert_eq!(layout.placements, [(0, 0, 0, 0)]);
        assert_eq!(layout.merges, [(0, 0, MAX_ROWS - 1, MAX_COLS - 1)]);
        assert!(plan_office_block(&full, (0, 1), false, false).is_err());
        assert!(plan_office_block(&full, (1, 0), false, false).is_err());
        let mut spans = OfficeSpans::new(MAX_COLS);
        spans.occupy((0, MAX_COLS), 1, MAX_COLS - 1, MAX_ROWS - 1);
        spans.start_row(MAX_ROWS - 2);
        assert_eq!((spans.ends.len(), spans.free.len()), (1, 2));
        assert_eq!(spans.next_free(1), Some((MAX_COLS - 1, MAX_COLS)));
        spans.start_row(MAX_ROWS - 1);
        assert_eq!((spans.ends.len(), spans.free.len()), (0, 1));
        assert_eq!(spans.next_free(1), Some((0, MAX_COLS)));

        // 第二行右移后外接矩形为 1,000 × 501，首格单独计算恰好未超限。
        let mut shifted = merged_html(1000, 500);
        shifted.rows.push(merged_html(1, 1).rows.pop().unwrap());
        let layout = plan_office_block(&shifted, (0, 0), false, false).unwrap();
        assert_eq!((layout.rows, layout.cols), (1000, 501));
        assert_eq!(layout.placements[1], (1, 0, 1, 500));
        assert!(plan_office_block(&shifted, (0, 0), true, false).is_err());
        assert!(plan_office_block(&shifted, (0, 0), false, true).is_err());

        let overlap = office_clipboard::parse_html_checked(concat!(
            "<table><tr><td>A</td><td rowspan='2'>B</td></tr>",
            "<tr><td colspan='2'>C</td></tr></table>"
        )).unwrap();
        assert!(plan_office_block(&overlap, (0, 0), false, false).is_err());
    }

    #[test]
    fn html_span_limits_reject_without_editing_room_or_multi_selection() {
        let _env = crate::test_env::TestEnv::new("html-span-no-edit");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(9.0), formula: None });
        app.sel = (0, 0);
        app.sel_end = app.sel;
        let before = (app.doc_gen, app.wb.dirty, app.undo.depth(), app.sel, app.sel_end);
        for (multi, room, rows, cols) in [
            (true, false, 101, 51),
            (true, false, 1001, 501),
            (false, true, 1001, 501),
            (true, true, 1001, 200),
        ] {
            // room_lost 与在线房间共用稠密预算，此处不建立网络连接。
            app.doc.collab.room_lost = room;
            app.doc.view.extra_sel = if multi { vec![(0, 2, 0, 2)] } else { Vec::new() };
            let block = merged_html(rows, cols);
            app.status.clear();
            let start = std::time::Instant::now();
            assert!(app.paste_office_block(&block));
            eprintln!("HTML {rows}x{cols} multi={multi} room={room} {:?} {}", start.elapsed(), app.status);
            if rows == 101 {
                assert!(app.status.contains("不匹配") || app.status.contains("do not match"), "{}", app.status);
            } else {
                assert!(app.status.contains("上限"), "{}", app.status);
            }
            assert_eq!((app.doc_gen, app.wb.dirty, app.undo.depth(), app.sel, app.sel_end), before);
            assert_eq!(app.doc.view.extra_sel.len(), usize::from(multi));
            assert!(app.wb.sheet(0).merges.is_empty());
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(9.0));
        }
        app.doc.collab.room_lost = false;
    }

    #[test]
    fn html_span_many_small_merges_keep_unrelated_rich_text_and_undo_once() {
        const MERGES: u32 = 8193;
        let _env = crate::test_env::TestEnv::new("html-span-sparse-many");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        for row in 0..10_000 {
            sh.set(row, 9, Cell { value: Value::Text("other".into()), formula: None });
            sh.rich.insert((row, 9), vec![sheetcore::richtext::RichRun::plain("other")]);
        }
        sh.set(MERGES - 1, 1, Cell { value: Value::Number(42.0), formula: Some("=42".into()) });
        app.sel = (0, 0);
        app.sel_end = app.sel;
        let rows = "<tr><td colspan='2'>Total</td></tr>".repeat(MERGES as usize);
        let block = office_clipboard::parse_html_checked(&format!("<table>{rows}</table>")).unwrap();
        let depth = app.undo.depth();
        let start = std::time::Instant::now();
        assert!(app.paste_office_block(&block));
        eprintln!("HTML many {MERGES}x2 rich=10000 {:?}", start.elapsed());
        let sh = app.wb.sheet(0);
        assert_eq!(sh.merges.len(), MERGES as usize, "{}", app.status);
        assert_eq!(sh.value(MERGES - 1, 0), Value::Text("Total".into()));
        assert_eq!(sh.value(MERGES - 1, 1), Value::Empty);
        assert_eq!(sh.rich.len(), 10_000);
        assert_eq!(sh.value(9999, 9), Value::Text("other".into()));
        assert_eq!(app.undo.depth(), (depth.0 + 1, 0));
        app.do_undo(false);
        assert_eq!(app.undo.depth(), (depth.0, 1));
        let sh = app.wb.sheet(0);
        assert!(sh.merges.is_empty());
        assert_eq!(sh.formula_of(MERGES - 1, 1), Some("=42"));
        assert_eq!(sh.rich.len(), 10_000);
    }

    #[test]
    fn html_span_sparse_single_clears_formula_members_and_keeps_metadata_on_undo() {
        let env = crate::test_env::TestEnv::new("html-span-sparse-members");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let bold = app.wb.styles.intern(sheetcore::style::CellStyle { bold: true, ..Default::default() });
        let sh = app.wb.sheet_mut(0);
        sh.set(10, 2, Cell { value: Value::Number(42.0), formula: Some("=6*7".into()) });
        sh.set(1000, 500, Cell { value: Value::Empty, formula: Some("=\"\"".into()) });
        sh.set(1001, 500, Cell { value: Value::Number(13.0), formula: None });
        sh.set_style(10, 2, bold);
        sh.set_style(600, 10, bold);
        sh.notes.insert(
            sheetcore::CellRef::new(600, 10),
            sheetcore::notes::Note { r: 600, c: 10, author: "A".into(), text: "keep".into() },
        );
        assert_eq!(sh.formula_of(1000, 500), Some("=\"\""));
        app.sel = (0, 0);
        app.sel_end = app.sel;
        let block = merged_html(1001, 501);
        let start = std::time::Instant::now();
        assert!(app.paste_office_block(&block));
        eprintln!("HTML 1001x501 multi=false room=false {:?} {}", start.elapsed(), app.status);
        let verify_metadata = |sh: &sheetcore::Sheet| {
            assert_eq!(sh.style_of(10, 2), bold);
            assert_eq!(sh.style_of(600, 10), bold);
            assert_eq!(sh.notes.get(&sheetcore::CellRef::new(600, 10)).unwrap().text, "keep");
            assert_eq!(sh.value(1001, 500), Value::Number(13.0));
        };
        let verify_merge = |sh: &sheetcore::Sheet| {
            assert!(sh.merges.contains(&(0, 0, 1000, 500)));
            assert_eq!(sh.value(0, 0), Value::Text("Total".into()));
            assert_eq!(sh.value(10, 2), Value::Empty);
            assert!(sh.formula_of(10, 2).is_none());
            assert!(sh.formula_of(1000, 500).is_none());
            assert_eq!(sh.value(1001, 500), Value::Number(13.0));
        };
        verify_merge(app.wb.sheet(0));
        verify_metadata(app.wb.sheet(0));
        app.do_undo(false);
        let sh = app.wb.sheet(0);
        assert!(sh.merges.is_empty());
        assert_eq!(sh.formula_of(10, 2), Some("=6*7"));
        assert_eq!(sh.formula_of(1000, 500), Some("=\"\""));
        verify_metadata(sh);
        app.do_undo(true);
        verify_merge(app.wb.sheet(0));
        verify_metadata(app.wb.sheet(0));
        let file = env.path("single-span.xlsx");
        sheetcore::xlsx::save_atomic(&file, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&file).unwrap();
        verify_merge(reopened.sheet(0));
    }

    // 合并占满了第二行，复制 HTML 时该行只有 TR，没有任何 TD。
    const HTML_COVERED_ROW: &[u8] =
        b"<table><tr><td rowspan='2'>A</td></tr><tr></tr><tr><td x:num='42'>42</td></tr></table>";

    fn check_html_covered_row(app: &mut SheetApp, columns: &[u32]) {
        let neighbor = |c: u32| if c == sheetcore::sync::MAX_COLS - 1 { c - 1 } else { c + 1 };
        for &c in columns {
            for (row, col, amount) in [(1, c, 17.0), (2, c, 23.0), (1, neighbor(c), 99.0)] {
                app.wb.sheet_mut(0).set(row, col, Cell { value: Value::Number(amount), formula: None });
            }
        }
        app.sel = (0, columns[0]);
        app.sel_end = if columns.len() == 1 { app.sel } else { (2, columns[0]) };
        app.doc.view.extra_sel = columns[1..].iter().map(|&c| (0, c, 2, c)).collect();
        let before = app.undo.depth().0;
        assert!(app.paste_external_html_bytes(HTML_COVERED_ROW.to_vec()), "{}", app.status);
        assert_eq!(app.undo.depth().0, before + 1, "{}", app.status);
        for &c in columns {
            let sh = app.wb.sheet(0);
            assert!(sh.merges.contains(&(0, c, 1, c)), "{}", app.status);
            assert_eq!(sh.value(0, c), Value::Text("A".into()));
            assert_eq!(sh.value(1, c), Value::Empty);
            assert_eq!(sh.value(1, neighbor(c)), Value::Number(99.0));
            assert_eq!(sh.value(2, c), Value::Number(42.0));
        }
        app.do_undo(false);
        assert_eq!(app.undo.depth().0, before);
        let sh = app.wb.sheet(0);
        assert!(sh.merges.is_empty());
        for &c in columns {
            assert_eq!(sh.value(0, c), Value::Empty);
            assert_eq!(sh.value(1, c), Value::Number(17.0));
            assert_eq!(sh.value(2, c), Value::Number(23.0));
            assert_eq!(sh.value(1, neighbor(c)), Value::Number(99.0));
        }
    }

    #[test]
    fn html_span_covered_row_single_preserves_neighbor_and_undo() {
        let _env = crate::test_env::TestEnv::new("html-covered-row-single");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        check_html_covered_row(&mut app, &[0]);
    }

    #[test]
    fn html_span_covered_row_multi_repeats_without_drifting() {
        let _env = crate::test_env::TestEnv::new("html-covered-row-multi");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        check_html_covered_row(&mut app, &[0, 4]);
    }

    #[test]
    fn html_span_covered_row_xfd_distinguishes_a_real_overflow() {
        let _env = crate::test_env::TestEnv::new("html-covered-row-xfd");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let last = sheetcore::sync::MAX_COLS - 1;
        app.sel = (0, last);
        app.sel_end = app.sel;
        let before = (app.doc_gen, app.wb.dirty, app.undo.depth(), app.sel, app.sel_end);
        // 同样的两个 TD，但不含中间空 TR。42 在第二行，确实应向右移出 XFD。
        let wide = b"<table><tr><td rowspan='2'>A</td></tr><tr><td x:num='42'>42</td></tr></table>";
        assert!(app.paste_external_html_bytes(wide.to_vec()));
        assert!(app.status.contains("边界"), "{}", app.status);
        assert_eq!((app.doc_gen, app.wb.dirty, app.undo.depth(), app.sel, app.sel_end), before);
        assert!(app.wb.sheet(0).merges.is_empty());
        assert_eq!(app.wb.sheet(0).value(0, last), Value::Empty);
        check_html_covered_row(&mut app, &[last]);
    }

    #[test]
    fn html_span_empty_rows_obey_input_and_layout_budgets() {
        let _env = crate::test_env::TestEnv::new("html-covered-row-limits");
        use crate::office_clipboard::{HtmlLimitKind, MAX_HTML_CELLS, parse_html_checked};

        let mixed = parse_html_checked(concat!(
            "<table><tr><td></td></tr><tr></tr><tr><td>A</td></tr><tr></tr>",
            "<tr><td>B</td></tr><tr></tr><tr></tr><tr><td>C</td></tr>",
            "<tr></tr><tr><td></td></tr></table>"
        )).unwrap();
        assert_eq!(mixed.rows.iter().map(Vec::len).collect::<Vec<_>>(), [1, 0, 1, 0, 0, 1]);
        assert_eq!(mixed.rows[2][0].text, "B");
        assert_eq!(mixed.rows[5][0].text, "C");

        // 两端含空 TD、没有 TD 的 TR 都照旧裁掉。只有空行时要允许回退到纯文本。
        let gap = "<tr></tr>".repeat(MAX_HTML_CELLS - 2);
        let empty = format!("<table><tr><td></td></tr>{gap}<tr></tr><tr><td></td></tr></table>");
        assert!(office_clipboard::parse_raw_html_checked(empty.as_bytes()).is_none());
        let edges = format!(
            "<table><tr><td></td></tr>{gap}<tr></tr><tr><td>A</td></tr>{gap}<tr></tr><tr><td></td></tr></table>"
        );
        assert_eq!(parse_html_checked(&edges).unwrap().rows.len(), 1);
        let make = |extra: &str| format!(
            "<table><tr><td>A</td></tr>{gap}{extra}<tr><td>B</td></tr></table>"
        );
        let exact = parse_html_checked(&make("")).unwrap();
        assert_eq!(exact.rows.len(), MAX_HTML_CELLS);
        assert!(exact.rows[1].is_empty());
        assert_eq!(exact.rows[MAX_HTML_CELLS - 1][0].text, "B");
        assert_eq!(parse_html_checked(&make("<tr></tr>")).unwrap_err(),
            HtmlLimitKind::CellCount { limit: MAX_HTML_CELLS });

        // 不实际提交大块。前两行与后一个合并同宽，不能把它们误算成并排的两块。
        for (multi, room, width) in [(true, false, 500), (false, true, 500), (true, true, 200)] {
            for tail in [998, 999] {
                let html = format!(
                    "<table><tr><td rowspan='2' colspan='{width}'>A</td></tr><tr></tr>\
                     <tr><td rowspan='{tail}' colspan='{width}'>B</td></tr></table>"
                );
                let block = parse_html_checked(&html).unwrap();
                let layout = plan_office_block(&block, (0, 0), multi, room);
                if tail == 998 {
                    let layout = layout.unwrap();
                    assert_eq!((layout.rows, layout.cols), (1000, width));
                    assert_eq!(layout.placements, [(0, 0, 0, 0), (2, 0, 2, 0)]);
                } else {
                    assert!(layout.is_err_and(|message| message.contains("上限")));
                }
            }
        }
    }

    #[test]
    fn html_span_columns_expire_and_realign_identically_for_single_and_multi_paste() {
        let _env = crate::test_env::TestEnv::new("html-span-column-realign");
        let ctx = egui::Context::default();
        let html = concat!(
            "<table><tr><td rowspan='2' colspan='2'>A</td><td>B</td><td rowspan='3'>C</td><td>D</td></tr>",
            "<tr><td>E</td><td>F</td></tr>",
            "<tr><td colspan='3'>G</td><td>H</td></tr>",
            "<tr><td colspan='5'>I</td></tr></table>"
        );
        for multi in [false, true] {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.sel = (1, 1);
            app.sel_end = (4, 5);
            if multi {
                app.doc.view.extra_sel = vec![(1, 8, 4, 12)];
            }
            assert!(app.paste_external_html_bytes(html.as_bytes().to_vec()), "{}", app.status);
            for &left in if multi { &[1u32, 8][..] } else { &[1u32][..] } {
                let sh = app.wb.sheet(0);
                for (row, col, text) in [
                    (1, 0, "A"), (1, 2, "B"), (1, 3, "C"), (1, 4, "D"),
                    (2, 2, "E"), (2, 4, "F"), (3, 0, "G"), (3, 4, "H"), (4, 0, "I"),
                ] {
                    assert_eq!(sh.value(row, left + col), Value::Text(text.into()), "{}", app.status);
                }
                assert!(sh.merges.contains(&(1, left, 2, left + 1)));
                assert!(sh.merges.contains(&(1, left + 3, 3, left + 3)));
                assert!(sh.merges.contains(&(3, left, 3, left + 2)));
                assert!(sh.merges.contains(&(4, left, 4, left + 4)));
            }
            app.do_undo(false);
            assert!(app.wb.sheet(0).merges.is_empty());
            assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
            assert_eq!(app.wb.sheet(0).value(1, 8), Value::Empty);
        }
    }

    #[test]
    fn m13_materialize_rich_clipboard_matrix_maps_valign_for_sparse_and_block() {
        let _env = crate::test_env::TestEnv::new("m13-valign-materialize");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // XMLSS / OfficeCell valign: 2 = Top, 1 = Center, 0 = Bottom/Default
        // CellStyle valign:          1 = Top, 2 = Center, 0 = Default
        let sb = SparseBlock {
            rows: 1,
            cols: 3,
            styles: vec![
                XmlssStyle::default(),
                XmlssStyle { valign: 2, ..Default::default() }, // Top -> 1
                XmlssStyle { valign: 1, ..Default::default() }, // Center -> 2
                XmlssStyle { valign: 0, ..Default::default() }, // Bottom -> 0
            ],
            cells: vec![
                SparseCell { row: 0, col: 0, text: "T".into(), kind: Kind::Text, style_idx: 1, has_explicit_style: true, ..Default::default() },
                SparseCell { row: 0, col: 1, text: "C".into(), kind: Kind::Text, style_idx: 2, has_explicit_style: true, ..Default::default() },
                SparseCell { row: 0, col: 2, text: "B".into(), kind: Kind::Text, style_idx: 3, has_explicit_style: true, ..Default::default() },
            ],
            ..Default::default()
        };
        let mut styles_sparse = app.wb.styles.clone();
        let mat_sparse = app
            .materialize_rich_clipboard_matrix(office_clipboard::RichClipboard::Sparse(sb), &mut styles_sparse)
            .expect("sparse matrix");
        assert_eq!(styles_sparse.get(mat_sparse.rows[0][0].1).valign, 1, "Sparse Top must map 2 -> 1");
        assert_eq!(styles_sparse.get(mat_sparse.rows[0][1].1).valign, 2, "Sparse Center must map 1 -> 2");
        assert_eq!(styles_sparse.get(mat_sparse.rows[0][2].1).valign, 0, "Sparse Bottom must map 0 -> 0");

        let blk = office_clipboard::OfficeBlock {
            rows: vec![vec![
                office_clipboard::OfficeCell { text: "T".into(), valign: 2, kind: 1, colspan: 1, rowspan: 1, ..Default::default() },
                office_clipboard::OfficeCell { text: "C".into(), valign: 1, kind: 1, colspan: 1, rowspan: 1, ..Default::default() },
                office_clipboard::OfficeCell { text: "B".into(), valign: 0, kind: 1, colspan: 1, rowspan: 1, ..Default::default() },
            ]],
        };
        let mut styles_blk = app.wb.styles.clone();
        let mat_blk = app
            .materialize_rich_clipboard_matrix(office_clipboard::RichClipboard::Block(blk), &mut styles_blk)
            .expect("block matrix");
        assert_eq!(styles_blk.get(mat_blk.rows[0][0].1).valign, 1, "Block Top must map 2 -> 1");
        assert_eq!(styles_blk.get(mat_blk.rows[0][1].1).valign, 2, "Block Center must map 1 -> 2");
        assert_eq!(styles_blk.get(mat_blk.rows[0][2].1).valign, 0, "Block Bottom must map 0 -> 0");
    }

    #[test]
    fn m17_sparse_xmlss_rebases_date_formatted_numbers_across_1900_and_1904() {
        let _env = crate::test_env::TestEnv::new("m17-date1904-rebase");
        let ctx = egui::Context::default();

        // 1) D1904 source -> D1900 target (+1462 days for calendar dates, untouched for numbers/pure time/DateTime).
        let mut app_1900 = SheetApp::new_with_context(&ctx, None);
        app_1900.wb.date_system = DateSystem::D1900;
        let sb_from_1904 = SparseBlock {
            rows: 1,
            cols: 5,
            date1904: true,
            styles: vec![
                XmlssStyle::default(),
                XmlssStyle { num_format: "yyyy年m月d日".into(), ..Default::default() },
                XmlssStyle { num_format: "0.00".into(), ..Default::default() },
                XmlssStyle { num_format: "hh:mm:ss".into(), ..Default::default() },
                XmlssStyle { num_format: "yyyy-mm-dd hh:mm".into(), ..Default::default() },
            ],
            col_styles: vec![(3, 4)],
            cells: vec![
                // 2024-01-01 in D1904 = 43830 -> D1900 = 45292
                SparseCell { row: 0, col: 0, text: "43830".into(), kind: Kind::Number, style_idx: 1, has_explicit_style: true, ..Default::default() },
                // Plain number with 0.00 format must NOT shift
                SparseCell { row: 0, col: 1, text: "43830".into(), kind: Kind::Number, style_idx: 2, has_explicit_style: true, ..Default::default() },
                // Pure time 0.5 (12:00:00) must NOT shift
                SparseCell { row: 0, col: 2, text: "0.5".into(), kind: Kind::Number, style_idx: 3, has_explicit_style: true, ..Default::default() },
                // Inherited column date style with fractional time: 43830.5 -> 45292.5
                SparseCell { row: 0, col: 3, text: "43830.5".into(), kind: Kind::Number, style_idx: 0, has_explicit_style: false, ..Default::default() },
                // ISO DateTime already converts directly via iso_to_serial (must NOT double-shift)
                SparseCell { row: 0, col: 4, text: "2024-01-01T00:00:00.000".into(), kind: Kind::DateTime, style_idx: 1, has_explicit_style: true, ..Default::default() },
            ],
            ..Default::default()
        };
        let mut styles = app_1900.wb.styles.clone();
        let table = app_1900
            .materialize_rich_clipboard_matrix(office_clipboard::RichClipboard::Sparse(sb_from_1904), &mut styles)
            .expect("materialize 1904 -> 1900");
        assert_eq!(table.rows[0][0].0.value, Value::Number(45_292.0));
        assert_eq!(table.rows[0][1].0.value, Value::Number(43_830.0));
        assert_eq!(table.rows[0][2].0.value, Value::Number(0.5));
        assert_eq!(table.rows[0][3].0.value, Value::Number(45_292.5));
        assert_eq!(table.rows[0][4].0.value, Value::Number(45_292.0));

        // 2) D1900 source -> D1904 target (-1462 days)
        let mut app_1904 = SheetApp::new_with_context(&ctx, None);
        app_1904.wb.date_system = DateSystem::D1904;
        let sb_from_1900 = SparseBlock {
            rows: 1,
            cols: 2,
            date1904: false,
            styles: vec![
                XmlssStyle::default(),
                XmlssStyle { num_format: "yyyy.mm.dd".into(), ..Default::default() },
            ],
            cells: vec![
                SparseCell { row: 0, col: 0, text: "45292".into(), kind: Kind::Number, style_idx: 1, has_explicit_style: true, ..Default::default() },
                SparseCell { row: 0, col: 1, text: "2024-01-01T00:00:00.000".into(), kind: Kind::DateTime, style_idx: 1, has_explicit_style: true, ..Default::default() },
            ],
            ..Default::default()
        };
        let mut styles2 = app_1904.wb.styles.clone();
        let table2 = app_1904
            .materialize_rich_clipboard_matrix(office_clipboard::RichClipboard::Sparse(sb_from_1900), &mut styles2)
            .expect("materialize 1900 -> 1904");
        assert_eq!(table2.rows[0][0].0.value, Value::Number(43_830.0));
        assert_eq!(table2.rows[0][1].0.value, Value::Number(43_830.0));
    }

    use crate::test_env::FixtureSheets as _;

    #[test]
    fn xmlss_values_keep_calendar_meaning_but_not_source_format_across_epochs() {
        use crate::office_clipboard::{XmlssRawParse, parse_raw_xmlss_checked};
        use DateSystem::{D1900, D1904};
        use sheetcore::{Value, Workbook, style::CellStyle, xlsx};
        let env = crate::test_env::TestEnv::new("xmlss-calendar-meaning");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        for src in [D1900, D1904] {
            let input = if src == D1904 { 43830. } else { 45292. };
            let flag = if src == D1904 { "<x:Date1904/>" } else { "" };
            let xml = format!(
                r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"
              xmlns:x="urn:schemas-microsoft-com:office:excel"><x:ExcelWorkbook>{flag}</x:ExcelWorkbook>
              <Styles><Style ss:ID="dt"><NumberFormat ss:Format="yyyy/mm/dd"/></Style>
              <Style ss:ID="tm"><NumberFormat ss:Format="hh:mm"/></Style>
              <Style ss:ID="gen"><NumberFormat ss:Format="General"/></Style></Styles>
              <Worksheet><Table><Column ss:Index="5" ss:StyleID="dt"/>
              <Column ss:Index="6" ss:StyleID="dt"/><Row>
              <Cell ss:StyleID="dt"><Data ss:Type="Number">{input}</Data></Cell>
              <Cell><Data ss:Type="Number">{input}</Data></Cell>
              <Cell><Data ss:Type="DateTime">2024-01-01T00:00:00.000</Data></Cell>
              <Cell ss:StyleID="tm"><Data ss:Type="Number">0.25</Data></Cell>
              <Cell><Data ss:Type="Number">{input}</Data></Cell>
              <Cell ss:StyleID="gen"><Data ss:Type="Number">{input}</Data></Cell>
              </Row></Table></Worksheet></Workbook>"#
            );
            for dst in [D1900, D1904] {
                let converted = if dst == D1904 { 43830. } else { 45292. };
                for (values, multi) in [(true, false), (false, false), (true, true), (false, true)]
                {
                    let mut a = SheetApp::new_with_context(&ctx, None);
                    a.workspace.show_start = false;
                    a.workspace.has_open_workbook = true;
                    a.app.autosave = false;
                    a.doc.collab.auto_share = false;
                    a.wb.date_system = dst;
                    // Ensure a readable host date before saving. Keep this width in the undo baseline.
                    for c in [0, 2, 4] {
                        a.wb.fixture_sheet_mut(0).cols.set(c, 220.0);
                    }
                    let fmt = a.wb.styles.intern(CellStyle {
                        format: "yyyy-mm-dd".into(),
                        ..Default::default()
                    });
                    let rows: &[u32] = if multi { &[0, 3] } else { &[0] };
                    a.sel = (0, 0);
                    a.sel_end = (0, 5);
                    if multi {
                        a.doc.view.extra_sel = vec![(3, 0, 3, 5)];
                        a.doc.view.bump_extra_sel_rev();
                    }
                    for &row in rows {
                        for c in [0, 2, 4] {
                            a.wb.fixture_sheet_mut(0).set_style(row, c, fmt);
                        }
                    }
                    a.wb.fixture_sheet_mut(0).set(
                        1,
                        0,
                        sheetcore::Cell {
                            value: Value::Number(8.),
                            formula: None,
                        },
                    );
                    let XmlssRawParse::Sparse(mut b) =
                        parse_raw_xmlss_checked(xml.as_bytes(), values)
                    else {
                        panic!("应走稀疏 XMLSS 路径")
                    };
                    rebase_sparse_block_dates(&mut b, dst);
                    assert!(a.paste_sparse_xmlss_ext(&b, values));
                    let check = |w: &Workbook| {
                        assert_eq!(w.date_system, dst);
                        assert_eq!(w.sheet(0).value(1, 0), Value::Number(8.));
                        for &row in rows {
                            let raw = [0, 1, 2, 3, 4, 5].map(|c| w.sheet(0).value(row, c));
                            assert_eq!(
                                raw,
                                [converted, input, converted, 0.25, converted, input]
                                    .map(Value::Number),
                                "{src:?}->{dst:?} values={values} multi={multi}"
                            );
                            if values {
                                for c in [0, 2, 4] {
                                    assert_eq!(w.display_cell(0, row, c), "2024-01-01");
                                    assert_eq!(
                                        w.styles.get(w.sheet(0).style_of(row, c)).format,
                                        "yyyy-mm-dd"
                                    );
                                }
                            }
                        }
                    };
                    check(&a.wb);
                    let path = env.path(&format!("{src:?}-{dst:?}-{values}-{multi}.xlsx"));
                    xlsx::save_atomic(&path, &a.wb).unwrap();
                    check(&xlsx::load(&path).unwrap());
                    a.do_undo_now(false);
                    for &row in rows {
                        for c in 0..6 {
                            assert_eq!(a.wb.sheet(0).value(row, c), Value::Empty);
                        }
                        assert_eq!(a.wb.sheet(0).style_of(row, 0), fmt);
                    }
                    assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(8.));
                    a.do_undo_now(true);
                    check(&a.wb);
                    if !multi && src != dst {
                        let year = if src == D1904 { "1904" } else { "1900" };
                        let kind = if values { "values" } else { "all" };
                        env.retain_xlsx(&format!("483-{year}-{kind}"), &path);
                    }
                }
            }
        }
    }
}
