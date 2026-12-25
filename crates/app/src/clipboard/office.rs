//! Import of external Office clipboard formats and conversion to cells and styles.

use crate::{NoticeBanner, NoticeLevel, SheetApp, office_clipboard};
use sheetcore::{Cell, Value};

fn is_xmlss_calendar_date_format(fmt: &str) -> bool {
    if fmt.is_empty() || !sheetcore::style::is_date_format(fmt) {
        return false;
    }
    let mut tokens = String::with_capacity(fmt.len());
    let mut chars = fmt.chars();
    let mut has_elapsed = false;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = chars.next();
            }
            '[' => {
                let mut buf = String::new();
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                    buf.push(c2.to_ascii_lowercase());
                }
                if !buf.is_empty()
                    && (buf.bytes().all(|b| b == b'h')
                        || buf.bytes().all(|b| b == b'm')
                        || buf.bytes().all(|b| b == b's'))
                {
                    has_elapsed = true;
                }
            }
            _ => tokens.push(c.to_ascii_lowercase()),
        }
    }
    !has_elapsed
        && (tokens.contains(['y', 'd'])
            || tokens.contains("aaa")
            || (tokens.contains('m') && !tokens.contains(['h', 's', ':', '0', '#'])))
}

fn effective_sparse_cell_format<'a>(
    sb: &'a sheetcore::clipboard_xmlss::SparseBlock,
    sc: &sheetcore::clipboard_xmlss::SparseCell,
) -> &'a str {
    if sc.style_idx != 0 {
        return sb
            .styles
            .get(sc.style_idx as usize)
            .map_or("", |s| s.num_format.as_str());
    }
    if !sc.has_explicit_style
        && let Ok(idx) = sb.col_styles.binary_search_by_key(&sc.col, |&(c, _)| c)
    {
        let col_sid = sb.col_styles[idx].1;
        return sb
            .styles
            .get(col_sid as usize)
            .map_or("", |s| s.num_format.as_str());
    }
    ""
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
    for i in 0..sb.cells.len() {
        if sb.cells[i].kind != sheetcore::clipboard_xmlss::Kind::Number {
            continue;
        }
        let is_date = is_xmlss_calendar_date_format(effective_sparse_cell_format(sb, &sb.cells[i]));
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
                    st.border[dst_i].style = 1;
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

impl SheetApp {
    /// 富格式块和 TSV 文本是否来自同一次复制（用于识别过期 HTML）。
    pub(super) fn office_block_tsv(block: &office_clipboard::OfficeBlock) -> String {
        let width = block
            .rows
            .iter()
            .map(|row| row.iter().map(|c| c.colspan.max(1) as usize).sum())
            .max()
            .unwrap_or(0);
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
        if block.is_empty() {
            return false;
        }
        if !self.doc.view.extra_sel.is_empty() {
            return self.paste_office_block_multi(block);
        }
        let (r0, c0) = self.sel;
        // 统一按 HTML 表格占位规则计算每格的真实 (rel_r, rel_c)，确保 rowspan 覆盖的下方列自动右移，不左偏覆盖
        let mut occupied: std::collections::HashSet<(u32, u32)> = std::collections::HashSet::new();
        let mut placements: Vec<(usize, usize, u32, u32)> =
            Vec::with_capacity(block.rows.iter().map(Vec::len).sum());
        let mut max_rows: u64 = 0;
        let mut max_cols: u64 = 0;
        let mut incoming = Vec::new();
        for (ri, row) in block.rows.iter().enumerate() {
            let rel_r = ri as u32;
            let mut rel_c = 0u32;
            for (ci, cell) in row.iter().enumerate() {
                if !occupied.is_empty() {
                    while occupied.contains(&(rel_r, rel_c)) {
                        rel_c = rel_c.saturating_add(1);
                    }
                }
                let rs = cell.rowspan.max(1);
                let cs = cell.colspan.max(1);
                let end_r = u64::from(rel_r).saturating_add(u64::from(rs));
                let end_c = u64::from(rel_c).saturating_add(u64::from(cs));
                if u64::from(r0).saturating_add(end_r) > 1_048_576
                    || u64::from(c0).saturating_add(end_c) > 16_384
                {
                    self.status = "粘贴区域超过工作表边界或单次 50 万格上限".into();
                    return true;
                }
                max_rows = max_rows.max(end_r);
                max_cols = max_cols.max(end_c);
                placements.push((ri, ci, rel_r, rel_c));
                if rs > 1 || cs > 1 {
                    let abs_r = r0 + rel_r;
                    let abs_c = c0 + rel_c;
                    incoming.push((abs_r, abs_c, abs_r + rs - 1, abs_c + cs - 1));
                    // 仅需把后续行（dr >= 1）的占位写入 occupied；同行右侧由 rel_c += cs 直接跳过
                    for dr in 1..rs {
                        for dc in 0..cs {
                            occupied.insert((rel_r + dr, rel_c + dc));
                        }
                    }
                }
                rel_c = rel_c.saturating_add(cs);
            }
        }
        let rows = max_rows;
        let cols = max_cols;
        if rows == 0 || cols == 0 {
            return false;
        }
        let area = rows.saturating_mul(cols);
        if ((self.net.is_some() || self.doc.collab.room_lost) && area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64)
            || u64::from(r0) + rows > 1_048_576
            || u64::from(c0) + cols > 16_384
        {
            self.status = "粘贴区域超过工作表边界或单次 50 万格上限".into();
            return true;
        }
        let (rows, cols) = (rows as u32, cols as u32);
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
        let room_original = self.room_paste_original(change_runs);
        let before_cow = use_cow.then(|| self.wb.sheet(si).clone());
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
        let normalized_block = block
            .rows
            .iter()
            .any(|row| {
                row.iter().any(|c| {
                    c.formula
                        .as_deref()
                        .is_some_and(sheetcore::xlinks::is_external_formula)
                })
            })
            .then(|| {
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

        if let Some(original) = room_original {
            let submitted = self.submit_room_paste(original, false, false);
            if submitted {
                self.commit_cross_book_links(xmlss_links, before_links, was_shared_links);
            }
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
                merge_edit.is_some(),
            );
            if committed.is_some() {
                self.sync_rect_for_wrap(target_rect, committed);
            }
            crate::recalc_sched::dispose_large_value(before_sheet);
        } else {
            let paste_delegated_eligible = self.tasks.saving.is_none()
                && self.is_delegated_or_live_remote_guest()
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

    fn paste_office_block_multi(&mut self, block: &office_clipboard::OfficeBlock) -> bool {
        let mut occupied: std::collections::HashSet<(u32, u32)> = std::collections::HashSet::new();
        let mut placements: Vec<(usize, usize, u32, u32)> =
            Vec::with_capacity(block.rows.iter().map(Vec::len).sum());
        let mut max_rows: u64 = 0;
        let mut max_cols: u64 = 0;
        let mut compact_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
        for (ri, row) in block.rows.iter().enumerate() {
            let rel_r = ri as u32;
            let mut rel_c = 0u32;
            for (ci, cell) in row.iter().enumerate() {
                if !occupied.is_empty() {
                    while occupied.contains(&(rel_r, rel_c)) {
                        rel_c = rel_c.saturating_add(1);
                    }
                }
                let rs = cell.rowspan.max(1);
                let cs = cell.colspan.max(1);
                let end_r = u64::from(rel_r).saturating_add(u64::from(rs));
                let end_c = u64::from(rel_c).saturating_add(u64::from(cs));
                if end_r > 1_048_576 || end_c > 16_384 {
                    self.status = "粘贴区域超过工作表边界或单次 50 万格上限".into();
                    return true;
                }
                max_rows = max_rows.max(end_r);
                max_cols = max_cols.max(end_c);
                placements.push((ri, ci, rel_r, rel_c));
                if rs > 1 || cs > 1 {
                    compact_merges.push((rel_r, rel_c, rel_r + rs - 1, rel_c + cs - 1));
                    for dr in 1..rs {
                        for dc in 0..cs {
                            occupied.insert((rel_r + dr, rel_c + dc));
                        }
                    }
                }
                rel_c = rel_c.saturating_add(cs);
            }
        }
        if max_rows == 0 || max_cols == 0 {
            return false;
        }
        let max_cells = if self.net.is_some() || self.doc.collab.room_lost {
            200_000u64
        } else {
            sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
        };
        if max_rows.saturating_mul(max_cols) > max_cells {
            self.status = "粘贴区域超过工作表边界或单次上限".into();
            return true;
        }
        let (rows, cols) = (max_rows as usize, max_cols as usize);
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
        let _ = self.paste_multi_selection_exec(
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
                                st.border[di_b].style = 1;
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
                let mut grid = Vec::with_capacity(blk.rows.len());
                let mut clip_text = super::text::ClipText::default();
                let mut style_cache: std::collections::HashMap<OfficeStyleKey<'_>, u16> =
                    std::collections::HashMap::new();
                for row in &blk.rows {
                    let mut out_row = Vec::with_capacity(row.len());
                    for cell in row {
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
                                            st.border[di_b].style = 1;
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
                        if cell.kind == 5 {
                            // 只粘贴数值时不带来源样式，要按目标格重新落格。
                            clip_text.push(grid.len() as u32, out_row.len() as u32, cell.source_text(), &val, suggested);
                        }
                        out_row.push((
                            sheetcore::model::Cell {
                                value: val,
                                formula: cell.formula.as_deref().map(Into::into),
                            },
                            sid,
                        ));
                    }
                    grid.push(out_row);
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
}
