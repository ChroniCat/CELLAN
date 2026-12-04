//! Ordinary paste, including source selection, merged cells and TSV input.

use super::{Clip, LastPasteState, current_os_clipboard_seq, read_system_clip};
use crate::{SheetApp, office_clipboard};
use sheetcore::Cell;

/// Matches `sheetcore::cell_shift_patch::MAX_ENTRIES`.
const MAX_ROOM_PASTE_ENTRIES: usize = 200_000;

fn row_in_intervals(r: u32, intervals: &[(u32, u32)]) -> bool {
    let i = intervals.partition_point(|&(a, _)| a <= r);
    i > 0 && r <= intervals[i - 1].1
}

fn apply_col_style_intervals(
    sh: &mut sheetcore::Sheet,
    cc: u32,
    vis_intervals: &[(u32, u32)],
    src_st: u16,
) {
    let col_style = sh.col_styles.get(&cc).copied().unwrap_or(0);
    if src_st != col_style {
        for &(vr1, vr2) in vis_intervals {
            sh.set_style_rect(vr1, cc, vr2, cc, src_st);
        }
        return;
    }
    let mut fix: Vec<u32> = Vec::new();
    for &(vr1, vr2) in vis_intervals {
        for (k, st) in sh.styles.iter_rect((vr1, cc, vr2, cc)) {
            if st != src_st {
                fix.push(k.row);
            }
        }
    }
    if !sh.row_styles.is_empty() {
        for (&rr, &rst) in sh.row_styles.iter() {
            if rst != src_st && row_in_intervals(rr, vis_intervals) {
                fix.push(rr);
            }
        }
    }
    fix.sort_unstable();
    fix.dedup();
    for rr in fix {
        if sh.style_of(rr, cc) != src_st {
            sh.set_style(rr, cc, src_st);
        }
    }
}

pub(super) fn visible_paste_row_intervals(sh: &sheetcore::Sheet, r1: u32, r2: u32) -> Vec<(u32, u32)> {
    if !sh.hidden_rows.intersects_range(r1, r2) {
        return vec![(r1, r2)];
    }
    let filter_vis = crate::visible_row_intervals_in_range(&sh.hidden_rows, r1, r2);
    if sh.hidden_rows_user.is_empty() {
        return filter_vis;
    }
    let mut out = Vec::with_capacity(filter_vis.len());
    for (a, b) in filter_vis {
        out.extend(crate::visible_row_intervals_in_range(&sh.hidden_rows_user, a, b));
    }
    out
}

/// 筛选后的可见行数决定能否平铺。选区本身可能跨越整列，但可见行只有几行。
pub(super) fn dense_visible_paste_rows(sh: &sheetcore::Sheet, r1: u32, r2: u32) -> Option<Vec<u32>> {
    if !sh.hidden_rows.intersects_range(r1, r2) {
        return None;
    }
    let intervals = visible_paste_row_intervals(sh, r1, r2);
    let count: usize = intervals.iter().map(|&(a, b)| (b - a + 1) as usize).sum();
    if count > sheetcore::undo::MAX_DENSE_RECT_KEYS {
        return None;
    }
    let mut rows = Vec::with_capacity(count);
    for (a, b) in intervals {
        rows.extend(a..=b);
    }
    Some(rows)
}

impl SheetApp {
    fn can_paste_validations_impl(&mut self, carry: bool, paste_hint: bool) -> bool {
        if !carry {
            return true;
        }
        if (self.net.is_some() || self.doc.collab.room_lost)
            && self.net.as_ref().is_none_or(|n| !n.supports_validation_sync())
        {
            self.status = "此协作房间尚未协商数据验证同步，请升级后重试或仅粘贴值".into();
            return false;
        }
        if self.wb.sheet(self.sheet_idx).protection.as_ref().is_some_and(|p| p.sheet) {
            self.status = if paste_hint {
                "工作表受保护，无法更改数据验证（可改用「仅粘贴值」Ctrl+Shift+V）"
            } else {
                "工作表受保护，无法更改数据验证"
            }
            .into();
            return false;
        }
        true
    }

    pub(crate) fn can_paste_validations(&mut self, carry: bool) -> bool {
        self.can_paste_validations_impl(carry, false)
    }

    pub(crate) fn can_paste_validations_for_paste(&mut self, carry: bool) -> bool {
        self.can_paste_validations_impl(carry, true)
    }

    pub(super) fn can_move_validations(&mut self, carry: bool, cut_source: Option<usize>) -> bool {
        if carry && !self.clipboard.clip_dv.is_empty() && cut_source.is_some_and(|source| {
            self.wb.sheet(source).protection.as_ref().is_some_and(|p| p.sheet)
        }) {
            self.status = "剪切来源工作表受保护，无法移除数据验证".into();
            return false;
        }
        self.can_paste_validations_for_paste(carry)
    }

    pub(super) fn paste_validations_with_history(
        &mut self,
        col: u32,
        tile: (u32, u32),
        size: (u32, u32),
        at: impl Fn(u32) -> u32,
        movement: Option<&super::cut::CutRange>,
        history: &mut sheetcore::undo::MoveReferences,
    ) {
        let si = self.sheet_idx;
        let before = self.wb.sheet(si).dv.clone();
        if let Some((clip, movement)) = self.clipboard.clip.as_ref().zip(movement) {
            let source = self.wb.sheet_mut(clip.sheet);
            let old = (clip.sheet != si).then(|| source.dv.clone());
            super::CopiedValidations::remove_from_source(
                source, clip.rect, clip.source_rows.as_deref(), clip.source_cols.as_deref(),
            );
            if let Some(old) = old {
                history.record_pasted_dv(source, old);
            }
            self.clipboard.clip_dv.paste_cut(
                self.wb.sheet_mut(si), col, size, at,
                |i| clip.source_row(i as usize), |j| clip.source_col(j as usize),
                |f| movement.moved_formula(f),
            );
        } else {
            self.clipboard.clip_dv.paste(self.wb.sheet_mut(si), col, tile, size, at, false, None);
        }
        history.record_pasted_dv(self.wb.sheet(si), before);
    }

    /// values_only=true 时只贴值（不贴公式和格式）
    pub(crate) fn clip_paste(&mut self, values_only: bool, text: Option<String>) {
        let owns_range = self.deferred_clip_current() == Some(true);
        if let Some(clip) = self.clipboard.clip.as_ref().filter(|clip| owns_range && office_clipboard::delayed::is_full_columns(clip.rect)) {
            if let Some(range) = clip.deferred.clone() {
                self.paste_full_columns(range.book(), clip.rect.1, clip.rect.3, values_only);
                return;
            }
        }
        if self.edit_blocked() {
            return;
        }
        let seq_now = current_os_clipboard_seq();
        let seq_changed = self.clipboard_seq_changed_now(seq_now);
        let cross_doc_eager = self.is_cross_doc_eager_clip();
        let seq_unchanged = !cross_doc_eager
            && self.clipboard.clip.is_some()
            && self.clipboard.clip_stamp.is_some()
            && self.clipboard.clip_seq.is_some_and(|saved| seq_now == Some(saved));
        // Fast path for external rich clipboard (Excel/WPS XMLSS or HTML): when clipboard sequence
        // changed since our copy (or no internal clip / deferred owner lost / cross-tab eager clip),
        // read rich Office table BEFORE decoding megabytes of unused CF_UNICODETEXT TSV!
        let definitely_external = seq_changed
            || cross_doc_eager
            || self
                .clipboard.clip
                .as_ref()
                .is_none_or(|c| c.deferred.is_some() && !owns_range);
        if definitely_external
            && (!values_only || office_clipboard::has_xml_spreadsheet())
            && text.is_none()
            && std::env::var_os("SC_CLIP_LOG").is_none()
            && office_clipboard::has_rich_table_format()
        {
            let mut xmlss_already_checked = false;
            if !cfg!(test) && office_clipboard::has_xml_spreadsheet() {
                if let Some(raw) = office_clipboard::read_raw_xmlss() {
                    xmlss_already_checked = true;
                    if raw.len() > 1_000_000 {
                        let mb = raw.len() as f64 / (1024.0 * 1024.0);
                        let tx = self.begin_background_paste(values_only);
                        self.status = format!("正在后台解析剪贴板数据（{mb:.1} MB）…");
                        std::thread::spawn(move || {
                            let res = (|| {
                                let text = match std::str::from_utf8(&raw) {
                                    Ok(s) => std::borrow::Cow::Borrowed(s),
                                    Err(_) => String::from_utf8_lossy(&raw),
                                };
                                let xml = text.trim_end_matches('\0');
                                sheetcore::clipboard_xmlss::parse_sparse_ext(xml, values_only)
                                    .filter(|s| s.rows > 0 && s.cols > 0)
                                    .ok_or_else(|| "无法解析剪贴板中的表格数据".to_string())
                            })();
                            let _ = tx.send(res);
                        });
                        return;
                    }
                    let text = match std::str::from_utf8(&raw) {
                        Ok(s) => std::borrow::Cow::Borrowed(s),
                        Err(_) => String::from_utf8_lossy(&raw),
                    };
                    let xml = text.trim_end_matches('\0');
                    if let Some(sparse) =
                        sheetcore::clipboard_xmlss::parse_sparse_ext(xml, values_only)
                            .filter(|s| s.rows > 0 && s.cols > 0)
                    {
                        if self.paste_sparse_xmlss_ext(&sparse, values_only) {
                            return;
                        }
                    }
                }
            }
            if !xmlss_already_checked || !values_only {
                match office_clipboard::read_rich_table_ext(values_only) {
                    Some(office_clipboard::RichClipboard::Sparse(sparse)) => {
                        if self.paste_sparse_xmlss_ext(&sparse, values_only) {
                            return;
                        }
                    }
                    Some(office_clipboard::RichClipboard::Block(block)) if !values_only => {
                        if self.paste_office_block(&block) {
                            return;
                        }
                    }
                    Some(office_clipboard::RichClipboard::HtmlTruncated(limit)) if !values_only => {
                        self.report_html_clipboard_limit(limit);
                        return;
                    }
                    _ => {}
                }
            }
        }
        // 所有入口共用同一份“最新系统剪贴板”：Ribbon/右键没传文本时主动读（若 Win32 序列号未变则直接走内部块，免锁免拷贝）。
        let text = text.filter(|text| !text.is_empty()).or_else(|| {
            if owns_range || seq_unchanged {
                return None;
            }
            let sys = read_system_clip();
            (!sys.text.is_empty()).then_some(sys.text)
        });
        let (r, c) = self.sel;
        let si = self.sheet_idx;
        // 三个入口（Ribbon/右键/Ctrl+V）共用这一份判断：系统剪贴板比内部 clip 新时，
        // 富格式走 Office XMLSS/HTML，纯文本才退回 TSV。
        let use_internal = self.internal_clip_for(text.as_deref(), false).is_some();
        if !use_internal && (!values_only || office_clipboard::has_xml_spreadsheet()) {
            match office_clipboard::read_rich_table_ext(values_only) {
                Some(office_clipboard::RichClipboard::Sparse(sparse)) => {
                    if self.paste_sparse_xmlss_ext(&sparse, values_only) {
                        return;
                    }
                }
                Some(office_clipboard::RichClipboard::Block(block)) if !values_only => {
                    if std::env::var("SC_CLIP_LOG").is_ok() {
                        eprintln!("[clip] text={:?} block={:?}", text, Self::office_block_tsv(&block));
                    }
                    if self.paste_office_block(&block) {
                        return;
                    }
                }
                Some(office_clipboard::RichClipboard::HtmlTruncated(limit)) if !values_only => {
                    self.report_html_clipboard_limit(limit);
                    return;
                }
                _ => {}
            }
        }
        if use_internal {
            if !self.refresh_cut_sheet() { return; }
            let cross_doc = self.is_cross_doc_clip();
            let use_sparse_internal = self.clipboard.clip.as_ref().is_some_and(|clip| {
                clip.deferred.as_ref().is_some_and(|range| {
                    let (h, w) = range.dimensions();
                    cross_doc || u64::from(h) * u64::from(w) > 4_096
                })
            });
            if use_sparse_internal {
                self.paste_deferred_sparse(values_only);
                return;
            }
        }
        let mut tsv_paste = false;
        let mut rows: Vec<Vec<(sheetcore::model::Cell, u16)>> = Vec::new();
        let mut pasted_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut pasted_clip_notes: Vec<(u32, u32, sheetcore::notes::Note)> = Vec::new();
        let mut pasted_clip_threads: Vec<(u32, u32, sheetcore::notes::ThreadedComment)> = Vec::new();
        let mut cut_src: Option<(usize, Vec<(u32, u32)>)> = None;
        let mut cut_note_src: Option<(usize, (u32, u32, u32, u32), Option<Vec<u32>>)> = None;
        let mut cut_move = None;

        // Borrow the previous block only when it will actually be pasted. External plain
        // text must not copy or reformat the last internal selection.
        if let Some(clip) = self.clipboard.clip.as_ref().filter(|_| use_internal) {
            if clip.cut && !self.cut_source_matches(clip) {
                self.status = "剪切源已更改，请重新剪切".into();
                return;
            }
            if !values_only {
                let (cn, ct) = self.resolve_clip_notes_for_paste(clip);
                pasted_clip_notes = cn;
                pasted_clip_threads = ct;
            }
            let (sr1, sc1, sr2, sc2) = clip.rect;
            let dr = r as i64 - sr1 as i64;
            let dc = c as i64 - sc1 as i64;
            if clip.cut {
                let height = clip.cells().len() as u32;
                let Some(mapped) = super::PasteRows::new(self.wb.sheet(si), r, height) else {
                    self.status = "剪切目标超出工作表行列边界".into();
                    return;
                };
                let physical = mapped.filtered.then(|| (0..height).map(|i| mapped.at(i)).collect());
                cut_move = Some(super::cut::CutRange::new(clip, &self.wb, si, (r,c), physical));
            }
            let target_sheet_name = self.wb.sheet(si).name.clone();
            for (index, row) in clip.cells().iter().enumerate() {
                let row_shift = r as i64 + index as i64 - clip.source_row(index) as i64;
                let mut out = Vec::new();
                for (col_idx, (cell, st)) in row.iter().enumerate() {
                    let col_shift = c as i64 + col_idx as i64 - clip.source_col(col_idx) as i64;
                    let mut cell = cell.clone();
                    if !values_only {
                        if let Some(f) = &cell.formula {
                            if let Some(movement) = &cut_move {
                                cell.formula = Some(movement.moved_formula(f).into());
                            } else {
                                let nf = sheetcore::refs::translate(f, row_shift, col_shift, &target_sheet_name);
                                cell.formula = Some(nf.into());
                            }
                        }
                    } else {
                        cell.value = cell.value.without_character_formatting();
                        cell.formula = None;
                    }
                    out.push((cell, if values_only { 0 } else { *st }));
                }
                rows.push(out);
            }
            if !clip.merges.is_empty() {
                pasted_merges = clip
                    .merges
                    .iter()
                    .map(|(a, b, c2, d)| {
                        (
                            (*a as i64 + dr).max(0) as u32,
                            (*b as i64 + dc).max(0) as u32,
                            (*c2 as i64 + dr).max(0) as u32,
                            (*d as i64 + dc).max(0) as u32,
                        )
                    })
                    .collect();
            }
            if clip.cut {
                let keys = (0..clip.cells().len()).flat_map(|index| {
                    let rr = clip.source_row(index);
                    (sc1..=sc2).map(move |cc| (rr, cc))
                }).collect();
                cut_src = Some((clip.sheet, keys));
                cut_note_src = Some((clip.sheet, clip.rect, clip.source_rows.clone()));
            }
        } else if let Some(t) = text {
            rows = Self::parse_tsv(&t);
            tsv_paste = true;
        } else {
            self.status = if office_clipboard::has_xml_spreadsheet() {
                "无法导入剪贴板中的表格范围，请在源程序中选中具体数据区域后再复制"
            } else {
                "剪贴板是空的"
            }.into();
            return;
        }
        if rows.is_empty() {
            return;
        }

        let clip_base_h = rows.len() as u32;
        let clip_base_w = rows.iter().map(|row| row.len()).max().unwrap_or(0) as u32;
        // 整列/超大选区（>50 万格）的平铺粘贴：1 行源块走稀疏/区间快路径（如复制单格数据验证后选中 O:O
        // 或 Ctrl+Shift+Down）；多行源块明确报错，绝不静默退化成 1×1 或 base_h×base_w。
        {
            let (sel_r1, sel_c1, sel_r2, sel_c2) = self.sel_rect();
            let sel_h = sel_r2 - sel_r1 + 1;
            let sel_w = sel_c2 - sel_c1 + 1;
            let sel_area = u64::from(sel_h) * u64::from(sel_w);
            if !tsv_paste
                && cut_src.is_none()
                && clip_base_h > 0
                && clip_base_w > 0
                && (sel_h > clip_base_h || sel_w > clip_base_w)
                && sel_w % clip_base_w == 0
                && sel_area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
            {
                let vis_intervals = visible_paste_row_intervals(self.wb.sheet(si), sel_r1, sel_r2);
                let total_vis_rows: u64 = vis_intervals
                    .iter()
                    .map(|&(a, b)| u64::from(b - a + 1))
                    .sum();
                if total_vis_rows == 0 {
                    self.status = "所选区域内没有可粘贴的可见单元格".into();
                    return;
                }
                if total_vis_rows * u64::from(sel_w) > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
                    && (total_vis_rows > u64::from(clip_base_h) || sel_w > clip_base_w)
                    && total_vis_rows % u64::from(clip_base_h) == 0
                {
                    if clip_base_h > 1 {
                        self.status = "粘贴内容过大（单次最多支持 50 万个单元格）".into();
                        return;
                    }
                    if !values_only
                        && (!pasted_merges.is_empty()
                            || !pasted_clip_notes.is_empty()
                            || !pasted_clip_threads.is_empty())
                    {
                        self.status = "粘贴内容过大（单次最多支持 50 万个单元格）".into();
                        return;
                    }
                    let target_rect = (sel_r1, sel_c1, sel_r2, sel_c2);
                    if self.rect_overlaps_any_pivot(si, target_rect) {
                        self.status = "不能粘贴覆盖数据透视表区域".into();
                        return;
                    }
                    let all_blank = rows[0].iter().all(|(cell, _)| cell.is_blank());
                    let all_styles_match_col = values_only
                        || (0..sel_w).all(|j| {
                            let cc = sel_c1 + j;
                            let src_st = rows[0]
                                .get((j % clip_base_w) as usize)
                                .map_or(0, |&(_, st)| st);
                            let col_style =
                                self.wb.sheet(si).col_styles.get(&cc).copied().unwrap_or(0);
                            src_st == col_style
                        });
                    let in_room = self.net.is_some() || self.doc.collab.room_lost;
                    if in_room && !(all_blank && all_styles_match_col) {
                        self.status = "粘贴内容过大（单次最多支持 20 万个单元格）".into();
                        return;
                    }
                    if !in_room && !all_blank && total_vis_rows * u64::from(sel_w) > 2_000_000 {
                        self.status = "粘贴内容过大，请缩小粘贴区域或分批粘贴".into();
                        return;
                    }
                    let merge_edit = if values_only {
                        None
                    } else {
                        let mapped_rows = (vis_intervals.len() != 1
                            || vis_intervals[0] != (sel_r1, sel_r2))
                            .then(|| super::PasteRows::from_runs(&vis_intervals));
                        match self.paste_merge_edit(target_rect, &[], None, mapped_rows.as_ref()) {
                            Ok(edit) => edit,
                            Err(message) => {
                                self.status = message.into();
                                return;
                            }
                        }
                    };
                    let carry_dv = use_internal
                        && self.clipboard.clip_metadata_captured
                        && !values_only
                        && self.clipboard.clip_dv.touches_row_intervals(
                            self.wb.sheet(si),
                            sel_c1,
                            sel_w,
                            &vis_intervals,
                        );
                    let carry_cf = use_internal
                        && !values_only
                        && self.clipboard.clip_cf.touches_row_intervals(
                            &self.wb.sheet(si).cf,
                            sel_c1,
                            sel_w,
                            &vis_intervals,
                        );
                    if !self.can_paste_validations_for_paste(carry_dv)
                        || !self.can_paste_rules(carry_cf)
                    {
                        return;
                    }
                    let mut sparse_keys: Vec<(u32, u32)> = Vec::new();
                    if all_blank {
                        let sh = self.wb.sheet(si);
                        for &(vr1, vr2) in &vis_intervals {
                            for (k, _) in sh.iter_rect((vr1, sel_c1, vr2, sel_c2)) {
                                sparse_keys.push((k.row, k.col));
                            }
                            if !values_only {
                                for (k, st) in sh.styles.iter_rect((vr1, sel_c1, vr2, sel_c2)) {
                                    let src_st = rows[0]
                                        .get(((k.col - sel_c1) % clip_base_w) as usize)
                                        .map_or(0, |&(_, s)| s);
                                    if st != src_st {
                                        sparse_keys.push((k.row, k.col));
                                    }
                                }
                            }
                        }
                        if !values_only && !sh.row_styles.is_empty() {
                            for (&rr, &rst) in sh.row_styles.iter() {
                                if row_in_intervals(rr, &vis_intervals) {
                                    for j in 0..sel_w {
                                        let cc = sel_c1 + j;
                                        let src_st = rows[0]
                                            .get((j % clip_base_w) as usize)
                                            .map_or(0, |&(_, s)| s);
                                        if sh.explicit_style_of(rr, cc).is_none() && rst != src_st {
                                            sparse_keys.push((rr, cc));
                                        }
                                    }
                                }
                            }
                        }
                        if !sh.rich.is_empty() {
                            for &(rr, cc) in sh.rich.keys() {
                                if (sel_c1..=sel_c2).contains(&cc)
                                    && row_in_intervals(rr, &vis_intervals)
                                {
                                    sparse_keys.push((rr, cc));
                                }
                            }
                        }
                        sparse_keys.sort_unstable();
                        sparse_keys.dedup();
                        if in_room && sparse_keys.len() > MAX_ROOM_PASTE_ENTRIES {
                            self.status = "粘贴内容过大（单次最多支持 20 万个单元格）".into();
                            return;
                        }
                    }
                    if in_room {
                        if !self.write_preflight(&sparse_keys, "粘贴") {
                            return;
                        }
                    } else if !self.check_sparse_rect_preflight(si, target_rect, &sparse_keys, "粘贴") {
                        return;
                    }
                    let room_original = self.room_paste_original(
                        carry_cf || carry_dv || merge_edit.is_some() || !sparse_keys.is_empty(),
                    );
                    let before_sheet = (!in_room).then(|| self.wb.sheet(si).clone());
                    if let Some(edit) = &merge_edit {
                        if edit.apply(&mut self.wb.sheets, true).is_none() {
                            if let Some(original) = room_original {
                                self.wb = original;
                            }
                            self.status = "粘贴区域中的合并单元格相互冲突".into();
                            return;
                        }
                    }
                    let declarations =
                        super::PasteDeclarations::new(self, use_internal, (1, clip_base_w));
                    let target_sheet_name = self.wb.sheet(si).name.clone();
                    let orig_row: Option<(u32, Vec<(u32, Cell, u16)>)> =
                        (!all_blank).then(|| {
                            self.clipboard.clip.as_ref().and_then(|clip| {
                                let row0 = clip.cells().first()?;
                                let sr = clip.source_row(0);
                                let cells: Vec<(u32, Cell, u16)> = row0
                                    .iter()
                                    .enumerate()
                                    .map(|(j, (cell, st))| (clip.source_col(j), cell.clone(), *st))
                                    .collect();
                                Some((sr, cells))
                            })
                        })
                        .flatten();
                    let mut has_formula = false;
                    let mut touched_cells: Vec<(usize, u32, u32)> = Vec::new();
                    {
                        let sh = self.wb.sheet_mut(si);
                        if all_blank {
                            let mut rich_removed = false;
                            for &(rr, cc) in &sparse_keys {
                                if !sh.rich.is_empty() && sh.rich.contains_key(&(rr, cc)) {
                                    rich_removed = true;
                                }
                                sh.remove(rr, cc);
                                if in_room {
                                    touched_cells.push((si, rr, cc));
                                }
                            }
                            if rich_removed {
                                sh.bump_display_style_revision();
                            }
                            if !values_only {
                                for j in 0..sel_w {
                                    let cc = sel_c1 + j;
                                    let src_st = rows[0]
                                        .get((j % clip_base_w) as usize)
                                        .map_or(0, |&(_, st)| st);
                                    apply_col_style_intervals(sh, cc, &vis_intervals, src_st);
                                }
                            }
                        } else {
                            if !sh.rich.is_empty() {
                                let stale_rich: Vec<(u32, u32)> = sh
                                    .rich
                                    .keys()
                                    .copied()
                                    .filter(|&(rr, cc)| {
                                        (sel_c1..=sel_c2).contains(&cc)
                                            && row_in_intervals(rr, &vis_intervals)
                                    })
                                    .collect();
                                if !stale_rich.is_empty() {
                                    for key in stale_rich {
                                        sh.rich.remove(&key);
                                    }
                                    sh.rich_dirty = true;
                                    sh.bump_display_style_revision();
                                }
                            }
                            let mut fill_cache = sheetcore::refs::FillFormulas::default();
                            for j in 0..sel_w {
                                let cc = sel_c1 + j;
                                let src_j = (j % clip_base_w) as usize;
                                let (src_r, src_c, mut src_cell, raw_st) =
                                    if let Some((sr, ref orig_cells)) = orig_row {
                                        orig_cells
                                            .get(src_j)
                                            .cloned()
                                            .map(|(sc, cell, st)| (sr, sc, cell, st))
                                            .unwrap_or_else(|| (sr, c + src_j as u32, Cell::default(), 0))
                                    } else {
                                        let (cell, st) = rows[0]
                                            .get(src_j)
                                            .cloned()
                                            .unwrap_or_else(|| (Cell::default(), 0));
                                        (r, c + src_j as u32, cell, st)
                                    };
                                let src_st = if values_only { 0 } else { raw_st };
                                if values_only {
                                    src_cell.value = src_cell.value.without_character_formatting();
                                    src_cell.formula = None;
                                }
                                let shift_c = i64::from(cc) - i64::from(src_c);
                                has_formula |= !values_only && src_cell.formula.is_some();
                                let declared = !values_only && declarations.at(0, j as usize);
                                for &(vr1, vr2) in &vis_intervals {
                                    if src_cell.is_blank() {
                                        let to_rm: Vec<(u32, u32)> = sh
                                            .iter_rect((vr1, cc, vr2, cc))
                                            .map(|(k, _)| (k.row, k.col))
                                            .collect();
                                        for (rr, cc) in to_rm {
                                            sh.remove(rr, cc);
                                        }
                                    } else if values_only || src_cell.formula.is_none() {
                                        for rr in vr1..=vr2 {
                                            sh.set_with_dynamic_declaration(
                                                rr,
                                                cc,
                                                src_cell.clone(),
                                                declared,
                                            );
                                        }
                                    } else if let Some(ref f) = src_cell.formula {
                                        let has_sheet_ref = f.contains('!');
                                        for rr in vr1..=vr2 {
                                            let shift_r = i64::from(rr) - i64::from(src_r);
                                            let nf: std::sync::Arc<str> = if !has_sheet_ref {
                                                fill_cache.translate(f, shift_r, shift_c).into()
                                            } else {
                                                sheetcore::refs::translate(
                                                    f,
                                                    shift_r,
                                                    shift_c,
                                                    &target_sheet_name,
                                                )
                                                .into()
                                            };
                                            sh.set_with_dynamic_declaration(
                                                rr,
                                                cc,
                                                Cell {
                                                    value: src_cell.value.clone(),
                                                    formula: Some(nf),
                                                },
                                                declared,
                                            );
                                        }
                                    }
                                }
                                if !values_only {
                                    apply_col_style_intervals(sh, cc, &vis_intervals, src_st);
                                }
                            }
                        }
                        if carry_cf {
                            self.clipboard.clip_cf.paste_row_intervals(
                                sh,
                                sel_c1,
                                clip_base_w,
                                sel_w,
                                &vis_intervals,
                            );
                        }
                        if carry_dv {
                            self.clipboard.clip_dv.paste_row_intervals(
                                sh,
                                sel_c1,
                                clip_base_w,
                                sel_w,
                                &vis_intervals,
                            );
                        }
                    }
                    if let Some(original) = room_original {
                        self.submit_room_paste(original, false, false);
                        return;
                    }
                    let label = if values_only { "粘贴数值" } else { "粘贴" };
                    if let Some(before) = before_sheet {
                        let recalc = if has_formula || !self.doc.calc.deps.is_empty() {
                            sheetcore::tx::RecalcScope::Full
                        } else {
                            sheetcore::tx::RecalcScope::None
                        };
                        self.wb.calc_manual |= self.doc.calc.manual_calc;
                        self.commit_cow_batch_tx(
                            label,
                            si,
                            &before,
                            (si, sel_r1, sel_c1),
                            recalc,
                            carry_dv || carry_cf || merge_edit.is_some(),
                        );
                        std::thread::spawn(move || drop(before));
                    } else if !touched_cells.is_empty() {
                        self.recalc_and_broadcast(&touched_cells);
                    }
                    self.editor.last_paste = None;
                    if !in_room {
                        self.wb.dirty = true;
                        self.doc_gen = self.doc_gen.wrapping_add(1);
                        self.tasks.last_edit = Some(std::time::Instant::now());
                    }
                    self.status = format!("已粘贴 {total_vis_rows} 行 × {sel_w} 列");
                    return;
                }
            }
        }
        // 选区平铺粘贴（Excel 语义：当目标选区宽高均为源块宽高的整数倍且非剪切时，自动平铺源块并按格偏移公式；
        // 若选区内存在筛选隐藏行，仅按选区内的可见行计数并严格限定在选区范围内，绝不溢出覆写选区外的未选中行）
        let (r, c, tiled_dst_rows) = {
            let base_h = rows.len() as u32;
            let base_w = rows.iter().map(|row| row.len()).max().unwrap_or(0) as u32;
            let (sel_r1, sel_c1, sel_r2, sel_c2) = self.sel_rect();
            let sel_h = sel_r2 - sel_r1 + 1;
            let sel_w = sel_c2 - sel_c1 + 1;
            let vis_sel_rows = dense_visible_paste_rows(self.wb.sheet(si), sel_r1, sel_r2);
            let eff_h = vis_sel_rows.as_ref().map_or(sel_h, |v| v.len() as u32);
            if !tsv_paste
                && cut_src.is_none()
                && base_h > 0
                && base_w > 0
                && eff_h > 0
                && (eff_h > base_h || sel_w > base_w)
                && eff_h % base_h == 0
                && sel_w % base_w == 0
                && u64::from(eff_h) * u64::from(sel_w) <= sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
            {
                let tile_r = eff_h / base_h;
                let tile_c = sel_w / base_w;
                let target_sheet_name = self.wb.sheet(si).name.clone();
                let anchor_dr = sel_r1 as i64 - r as i64;
                let anchor_dc = sel_c1 as i64 - c as i64;
                let base_rows = std::mem::take(&mut rows);
                rows.reserve(eff_h as usize);
                for tr in 0..tile_r {
                    for (bi, base_row) in base_rows.iter().enumerate() {
                        let out_row_idx = (tr * base_h) as usize + bi;
                        let shift_r = if let Some(vrows) = vis_sel_rows.as_ref() {
                            vrows[out_row_idx] as i64 - (r as i64 + bi as i64)
                        } else {
                            anchor_dr + i64::from(tr * base_h)
                        };
                        let mut out_row = Vec::with_capacity(sel_w as usize);
                        for tc in 0..tile_c {
                            let shift_c = anchor_dc + i64::from(tc * base_w);
                            for col_idx in 0..(base_w as usize) {
                                let (mut cell, st) = base_row
                                    .get(col_idx)
                                    .cloned()
                                    .unwrap_or_else(|| (sheetcore::model::Cell::default(), 0));
                                if !values_only && (shift_r != 0 || shift_c != 0) {
                                    if let Some(f) = &cell.formula {
                                        let nf = sheetcore::refs::translate(f, shift_r, shift_c, &target_sheet_name);
                                        cell.formula = Some(nf.into());
                                    }
                                }
                                out_row.push((cell, st));
                            }
                        }
                        rows.push(out_row);
                    }
                }
                if !pasted_merges.is_empty() {
                    let base_merges = std::mem::take(&mut pasted_merges);
                    for tr in 0..tile_r {
                        for tc in 0..tile_c {
                            let first = vis_sel_rows.as_ref().map_or(sel_r1, |v| v[0]);
                            let dr_m = i64::from(first) - i64::from(r) + i64::from(tr * base_h);
                            let dc_m = anchor_dc + i64::from(tc * base_w);
                            for &(a, b, c2, d) in &base_merges {
                                pasted_merges.push((
                                    (a as i64 + dr_m).max(0) as u32,
                                    (b as i64 + dc_m).max(0) as u32,
                                    (c2 as i64 + dr_m).max(0) as u32,
                                    (d as i64 + dc_m).max(0) as u32,
                                ));
                            }
                        }
                    }
                }
                let start_r = vis_sel_rows
                    .as_ref()
                    .and_then(|v| v.first().copied())
                    .unwrap_or(sel_r1);
                (start_r, sel_c1, vis_sel_rows)
            } else if let Some(vrows) = vis_sel_rows
                && cut_src.is_none()
                && !vrows.is_empty()
                && vrows.len() == base_h as usize
                && sel_w == base_w
            {
                let target_sheet_name = self.wb.sheet(si).name.clone();
                let extra_dc = sel_c1 as i64 - c as i64;
                if use_internal && !values_only {
                    for (i, row) in rows.iter_mut().enumerate() {
                        let extra_dr = vrows[i] as i64 - (r + i as u32) as i64;
                        if extra_dr != 0 || extra_dc != 0 {
                            for (cell, _) in row.iter_mut() {
                                if let Some(f) = &cell.formula {
                                    let nf = sheetcore::refs::translate(f, extra_dr, extra_dc, &target_sheet_name);
                                    cell.formula = Some(nf.into());
                                }
                            }
                        }
                    }
                }
                for (top, left, bottom, right) in &mut pasted_merges {
                    let dr = i64::from(vrows[0]) - i64::from(r);
                    *top = (i64::from(*top) + dr) as u32;
                    *bottom = (i64::from(*bottom) + dr) as u32;
                    *left = (i64::from(*left) + extra_dc) as u32;
                    *right = (i64::from(*right) + extra_dc) as u32;
                }
                (vrows[0], sel_c1, Some(vrows))
            } else if cut_src.is_none()
                && (sel_r1 != r || sel_c1 != c)
                && sel_h == base_h
                && sel_w == base_w
            {
                let target_sheet_name = self.wb.sheet(si).name.clone();
                let extra_dr = sel_r1 as i64 - r as i64;
                let extra_dc = sel_c1 as i64 - c as i64;
                if use_internal && !values_only {
                    for row in rows.iter_mut() {
                        for (cell, _) in row.iter_mut() {
                            if let Some(f) = &cell.formula {
                                let nf = sheetcore::refs::translate(f, extra_dr, extra_dc, &target_sheet_name);
                                cell.formula = Some(nf.into());
                            }
                        }
                    }
                }
                if !pasted_merges.is_empty() {
                    for (a, b, c2, d) in &mut pasted_merges {
                        *a = (*a as i64 + extra_dr).max(0) as u32;
                        *b = (*b as i64 + extra_dc).max(0) as u32;
                        *c2 = (*c2 as i64 + extra_dr).max(0) as u32;
                        *d = (*d as i64 + extra_dc).max(0) as u32;
                    }
                }
                (sel_r1, sel_c1, None)
            } else {
                (r, c, None)
            }
        };

        // One transaction covers both sides of a cut, including overlapping cells.
        let h = rows.len() as u32;
        let w = rows.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        let area = (h as u64) * (w as u64);
        if (self.net.is_some() || self.doc.collab.room_lost || cut_src.is_some())
            && area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
        {
            self.status = "粘贴内容过大（单次最多支持 50 万个单元格）".into();
            return;
        }
        if h > 0 && w > 0 && (r.saturating_add(h - 1) > 1_048_575 || c.saturating_add(w - 1) > 16_383) {
            self.status = "粘贴区域超出工作表行列边界".into();
            return;
        }
        // 筛选态下粘贴多行：若目标行跨过被筛选隐藏的行，则只落到可见行上，绝不暗中覆写隐藏行
        let dst_rows: Option<Vec<u32>> = if let Some(pre) = tiled_dst_rows {
            Some(pre)
        } else if self.wb.sheet(si).hidden_rows.intersects_range(r, r + h - 1) {
            let Some(mapped) = super::PasteRows::new(self.wb.sheet(si), r, h) else {
                self.status = "粘贴区域超出工作表行列边界".into();
                return;
            };
            let out: Vec<_> = (0..h).map(|i| mapped.at(i)).collect();
            // 若是内部复制带公式，同步按每个目标可见行的实际行偏移平移引用
            if use_internal && !values_only && cut_src.is_none() {
                let target_sheet_name = self.wb.sheet(si).name.clone();
                for (i, row) in rows.iter_mut().enumerate() {
                    let actual_r = out[i];
                    let old_r = r + i as u32;
                    let extra_dr = actual_r as i64 - old_r as i64;
                    if extra_dr != 0 {
                        for (cell, _) in row.iter_mut() {
                            if let Some(f) = &cell.formula {
                                let nf = sheetcore::refs::translate(f, extra_dr, 0, &target_sheet_name);
                                cell.formula = Some(nf.into());
                            }
                        }
                    }
                }
            }
            Some(out)
        } else {
            None
        };
        let target_last_row = dst_rows
            .as_ref()
            .and_then(|v| v.last().copied())
            .unwrap_or_else(|| r.saturating_add(h.saturating_sub(1)));
        if h > 0 && w > 0 && self.rect_overlaps_any_pivot(si, (r, c, target_last_row, c + w - 1)) {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return;
        }
        let carry_cf = use_internal && !values_only && self.clipboard.clip_cf.touches(&self.wb.sheet(si).cf,
            c,(clip_base_h,clip_base_w),(h,w),|i|dst_rows.as_ref().map_or(r+i,|v|v[i as usize]),false,None);
        let at = |i: u32| dst_rows.as_ref().map_or(r + i, |v| v[i as usize]);
        let tile = (clip_base_h, clip_base_w);
        let carry_dv = use_internal && self.clipboard.clip_metadata_captured && !values_only
            && self.clipboard.clip_dv.touches(self.wb.sheet(si), c, tile, (h, w), at, false, None);
        if !self.can_move_validations(carry_dv, cut_src.as_ref().map(|src| src.0)) { return; }
        let declarations = super::PasteDeclarations::new(self, use_internal, (clip_base_h,clip_base_w));
        if carry_cf && !self.can_cut_rules(cut_src.as_ref().map(|src| src.0)) { return; }
        if !self.can_paste_rules(carry_cf) { return; }
        // Fast CoW batch path for large non-collab pastes (no 500k cap, no dense `Vec<CellDelta>`).
        if self.net.is_none() && !self.doc.collab.room_lost
            && cut_src.is_none()
            && dst_rows.is_none()
            && area > sheetcore::undo::COW_BATCH_THRESHOLD as u64
            && h > 0
            && w > 0
        {
            let target_rect = (r, c, r + h - 1, c + w - 1);
            if !self.check_sparse_rect_preflight(si, target_rect, &[], "粘贴") {
                return;
            }
            let merge_edit = if values_only || tsv_paste {
                None
            } else {
                match self.paste_merge_edit(target_rect, &pasted_merges, None, None) {
                    Ok(edit) => edit,
                    Err(message) => {
                        self.status = message.into();
                        return;
                    }
                }
            };
            let before_sheet = self.wb.sheet(si).clone();
            if let Some(edit) = &merge_edit {
                if edit.apply(&mut self.wb.sheets, true).is_none() {
                    self.status = "粘贴区域中的合并单元格相互冲突".into();
                    return;
                }
            }
            let label = if values_only { "粘贴数值" } else { "粘贴" };
            let mut sample = Vec::with_capacity(sheetcore::revision::MAX_CELLS);
            let mut changed = 0usize;
            {
                let sh = self.wb.sheet_mut(si);
                for (i, row) in rows.iter().enumerate() {
                    let rr = r + i as u32;
                    for (j, (cell, st)) in row.iter().enumerate() {
                        let cc = c + j as u32;
                        let need_sample = sample.len() < sheetcore::revision::MAX_CELLS;
                        let (prev_cell, prev_st) = if need_sample {
                            (sh.get(rr, cc).map(|c| c.into_owned()).unwrap_or_default(), sh.style_of(rr, cc))
                        } else {
                            (Cell::default(), 0)
                        };
                        let cell_changed = sh.get(rr, cc).as_deref()
                            .map_or(!cell.is_blank(), |old| old != cell || !old.same_input(cell));
                        sh.set_with_dynamic_declaration(rr, cc, cell.clone(), !values_only && declarations.at(i, j));
                        let new_st = if !values_only && !tsv_paste {
                            sh.set_style(rr, cc, *st);
                            *st
                        } else if need_sample {
                            prev_st
                        } else {
                            0
                        };
                        if cell_changed || (need_sample && prev_st != new_st) {
                            changed += 1;
                            if need_sample {
                                sample.push(sheetcore::undo::CellDelta {
                                    dynamic: None,
                                    sheet: si,
                                    row: rr,
                                    col: cc,
                                    before: prev_cell,
                                    after: cell.clone(),
                                    before_style: prev_st,
                                    after_style: new_st,
                                });
                            }
                        }
                    }
                }
            }
            if !values_only && !tsv_paste {
                let _ = self.apply_pasted_notes(
                    si,
                    (r, c),
                    None,
                    h,
                    w,
                    clip_base_h,
                    clip_base_w,
                    &pasted_clip_notes,
                    &pasted_clip_threads,
                    None,
                );
            }
            if carry_cf {
                self.clipboard.clip_cf.paste(self.wb.sheet_mut(si),c,(clip_base_h,clip_base_w),(h,w),|i| r+i,false,None);
            }
            if carry_dv {
                self.clipboard.clip_dv.paste(self.wb.sheet_mut(si), c, tile, (h, w), at, false, None);
            }
            if !sample.is_empty() {
                self.record_revision_sample(label, &sample, changed);
            }
            self.undo
                .push_cow_batch(label, si, &before_sheet, self.wb.sheet(si), (si, r, c));
            self.editor.last_paste = None;
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.tasks.last_edit = Some(std::time::Instant::now());
            self.wb.calc_manual |= self.doc.calc.manual_calc;
            self.recalc_all_and_deps_adaptive();
            self.status = format!("已粘贴 {h} 行 × {w} 列");
            std::thread::spawn(move || drop(before_sheet));
            return;
        }
        let mut last_rules = self.last_paste_rules(use_internal && cut_src.is_none(),(clip_base_h,clip_base_w));
        let mut last_dv = self.last_paste_validations(use_internal && cut_src.is_none(), tile);
        let mut touched = Vec::with_capacity(rows.iter().map(Vec::len).sum());
        for (i, row) in rows.iter().enumerate() {
            let rr = dst_rows.as_ref().map_or(r + i as u32, |v| v[i]);
            touched.extend((0..row.len()).map(|j| (si, rr, c + j as u32)));
        }
        if let Some((source, keys)) = &cut_src {
            touched.extend(keys.iter().map(|&(rr, cc)| (*source, rr, cc)));
            touched.sort_unstable();
            touched.dedup();
        }
        let cut_rewrites = cut_move.as_ref().map_or_else(Vec::new, |movement| {
            movement.external_formulas(&self.wb, si, (target_last_row, c + w - 1))
        });
        let mut move_refs = cut_move.as_ref().map_or_else(Default::default, |m| m.workbook_references(&self.wb));

        if !cut_rewrites.is_empty() {
            touched.extend(cut_rewrites.iter().map(|&(s, rr, cc, _)| (s, rr, cc)));
            touched.sort_unstable();
            touched.dedup();
        }
        // 目标区或剪切源里任何一格被别人锁着 → 整批都不写
        let target_keys: Vec<(u32, u32)> = touched
            .iter()
            .filter(|(sheet, _, _)| *sheet == si)
            .map(|(_, rr, cc)| (*rr, *cc))
            .collect();
        if !values_only && !tsv_paste && self.net.as_ref().is_some_and(|net| !net.supports_thread_changes()) {
            let target_rows = dst_rows.as_deref();
            let contains = |sheet: usize, rect: (u32, u32, u32, u32), rows: Option<&[u32]>| {
                self.wb.sheet(sheet).threads.keys().any(|k|
                    (rect.0..=rect.2).contains(&k.row) && (rect.1..=rect.3).contains(&k.col)
                        && rows.is_none_or(|rows| rows.binary_search(&k.row).is_ok()))
            };
            let affects_threads = !pasted_clip_threads.is_empty()
                || contains(si, (r, c, target_last_row, c.saturating_add(w.saturating_sub(1))), target_rows)
                || cut_note_src.as_ref().is_some_and(|(sheet, rect, rows)| contains(*sheet, *rect, rows.as_deref()));
            if !self.thread_change_allowed(affects_threads) { return; }
        }
        if !self.write_preflight(&target_keys, "粘贴") {
            return;
        }
        if let Some((source, keys)) = &cut_src {
            if !self.write_preflight_on(*source, keys, "剪切") {
                return;
            }
        }
        let mut transactions = std::collections::BTreeMap::new();
        for &(sheet, rr, cc) in &touched {
            transactions.entry(sheet).or_insert_with(Vec::new).push((rr, cc));
        }
        for (&sheet, keys) in &transactions {
            if sheet != si && !self.write_preflight_on(sheet, keys, "剪切") { return; }
        }
        let merge_edit = if values_only || tsv_paste {
            None
        } else {
            let source = self.clipboard.clip.as_ref().filter(|_| cut_src.is_some());
            let mapped = dst_rows.as_deref().map(super::PasteRows::from_visible);
            match self.paste_merge_edit((r, c, target_last_row, c + w - 1), &pasted_merges, source, mapped.as_ref()) {
                Ok(edit) => edit,
                Err(message) => { self.status = message.into(); return; }
            }
        };
        let cut_links = cut_move.as_ref().map_or_else(Vec::new, |m| m.link_changes(&self.wb, si, values_only));
        let cut_rich = cut_move.as_ref().map_or_else(Vec::new,|m|m.rich_changes(&self.wb,si,values_only));
        let room_original = self.room_paste_original(cut_src.is_some() || carry_cf || carry_dv);
        let merge_changes = if let Some(edit) = &merge_edit {
            let Some(changes) = edit.apply(&mut self.wb.sheets, true) else {
                self.status = "粘贴区域中的合并单元格相互冲突".into();
                return;
            };
            changes
        } else { Vec::new() };
        let before: Vec<_> = transactions.into_iter().map(|(sheet, keys)| {
            (sheet, sheetcore::undo::capture(self.wb.sheet(sheet), sheet, &keys))
        }).collect();
        let mut before_runs = super::PasteRunHistory::capture(&self.wb, before.iter().flat_map(|(_, cells)| cells));
        let before_declarations = self.wb.sheet(si).dynamic_formula_declarations().clone();
        let paste_before = if cut_src.is_some() {
            Vec::new()
        } else {
            before.iter().flat_map(|(_, captured)| captured.iter()).map(|d| {
                (d.row, d.col, (!d.before.is_blank()).then(|| d.before.clone()), d.before_style)
            }).collect()
        };
        // Clear before writing: the clipboard already holds a source snapshot.
        if let Some((source, keys)) = &cut_src {
            for &(rr, cc) in keys {
                self.wb.sheet_mut(*source).set(rr, cc, Cell::default());
                self.wb.sheet_mut(*source).set_style(rr, cc, 0);
            }
        }
        for (i, row) in rows.iter().enumerate() {
            let rr = dst_rows.as_ref().map_or(r + i as u32, |v| v[i]);
            for (j, (cell, st)) in row.iter().enumerate() {
                let cc = c + j as u32;
                self.wb.sheet_mut(si).set_with_dynamic_declaration(rr, cc, cell.clone(), !values_only && declarations.at(i, j));
                if !values_only && !tsv_paste {
                    self.wb.sheet_mut(si).set_style(rr, cc, *st);
                }
            }
        }
        if !cut_rewrites.is_empty() {
            for (s, rr, cc, nf) in &cut_rewrites {
                if let Some(mut cell) = self.wb.sheet(*s).get(*rr, *cc).map(|c| c.into_owned()) {
                    let declared = self.wb.sheet(*s).is_declared_dynamic_formula(*rr,*cc);
                    cell.formula = Some(nf.as_str().into());
                    self.wb.sheet_mut(*s).set_with_dynamic_declaration(*rr, *cc, cell, declared);
                }
            }
        }
        let names_changed = move_refs.replay(&mut self.wb, true);
        before_runs.complete_deltas(&self.wb,before.iter().flat_map(|(_,cells)|cells));
        before_runs.attach(&mut self.wb,&mut move_refs,cut_rich);
        if carry_cf {
            self.paste_rules_with_history(c,(clip_base_h,clip_base_w),(h,w),|i| dst_rows.as_ref().map_or(r+i,|v| v[i as usize]), &mut move_refs);
        }
        if carry_dv {
            self.paste_validations_with_history(c, tile, (h, w), at, cut_move.as_ref(), &mut move_refs);
            if let Some(dv) = &mut last_dv {
                dv.record_applied(self.wb.sheet(si));
            }
        }
        let mut paste_note_edit = if !values_only && !tsv_paste {
            self.apply_pasted_notes(
                si,
                (r, c),
                dst_rows.as_deref().map(super::notes::NoteRows::Explicit),
                h,
                w,
                clip_base_h,
                clip_base_w,
                &pasted_clip_notes,
                &pasted_clip_threads,
                cut_note_src
                    .as_ref()
                    .map(|(src_si, rect, rows)| (*src_si, *rect, rows.as_deref())),
            )
        } else {
            sheetcore::undo::NoteUndoEdit::default()
        };
        let badge = if cut_src.is_none() && h > 0 && w > 0 {
            if carry_cf && let Some(rules) = &mut last_rules {
                rules.expected = std::sync::Arc::new(self.wb.sheet(si).cf.clone());
            }
            if values_only && use_internal && let Some(clip) = &self.clipboard.clip {
                // Retain the source styles and formulas for later paste-option switches.
                for (i,row) in rows.iter_mut().enumerate() {
                    let source_i = i % clip_base_h as usize;
                    let rr = dst_rows.as_ref().map_or(r+i as u32,|v|v[i]);
                    for (j,(cell,sid)) in row.iter_mut().enumerate() {
                        let source_j = j % clip_base_w as usize;
                        if let Some((src,style)) = clip.cells()[source_i].get(source_j) {
                            *sid = *style;
                            cell.value = src.value.clone();
                            cell.formula = src.formula.as_ref().map(|f| sheetcore::refs::translate(f,
                                i64::from(rr)-i64::from(clip.source_row(source_i)),
                                i64::from(c+j as u32)-i64::from(clip.source_col(source_j)), &self.wb.sheet(si).name).into());
                        }
                    }
                }
            }
            let original_rows = dst_rows.as_deref().map(super::PasteRows::from_visible)
                .unwrap_or_else(|| super::PasteRows::from_runs(&[(r, target_last_row)]));
            Some(LastPasteState {
                before_runs, declarations,
                before_declarations,
                original_rows,
                cf: last_rules,
                dv: last_dv,
                target: crate::sheet_edit_target::SheetEditTarget::current(self, (r,c)),
                rect: (dst_rows.as_ref().map_or(r, |v| v[0]), c, target_last_row, c + w - 1),
                cells: rows,
                mode: if values_only { 1 } else { 0 },
                before: paste_before,
                popup_open: false,
            })
        } else { None };
        sheetcore::undo::NoteUndoEdit::install_links(&mut self.wb, &cut_links);
        paste_note_edit.links = cut_links;
        if let Some(original) = room_original {
            self.submit_room_paste_to_cells(original, cut_src.is_some(), false, badge, target_keys);
            return;
        }
        let label = if cut_src.is_some() { "剪切粘贴" } else if values_only { "粘贴数值" } else { "粘贴" };
        let mut deltas = Vec::new();
        for (sheet, captured) in before {
            let changes = sheetcore::undo::finish(captured, self.wb.sheet(sheet));
            if !changes.is_empty() {
                self.record_revision(label, &changes);
                deltas.extend(changes);
            }
        }
        if self.net.is_some() || self.doc.collab.room_lost {
            let styles: Vec<_> = deltas.iter().filter(|d| d.before_style != d.after_style)
                .map(|d| (d.sheet, d.row, d.col)).collect();
            self.broadcast_cell_styles(&styles);
            for (sheet, rect, on) in merge_changes { self.queue_or_broadcast_merge(sheet, rect, on); }
        }
        if !paste_note_edit.is_empty() {
            self.broadcast_note_undo_edit(&paste_note_edit);
        }
        self.undo.push_with_move_references(
            sheetcore::undo::Action {
                label: label.into(), deltas, focus: (si, r, c),
                merges: merge_edit,
                snap_before: None, snap_after: None, by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            (!paste_note_edit.is_empty()).then_some(paste_note_edit), move_refs,
        );
        if cut_src.is_some() {
            self.clear_internal_clip();
        }
        // 重算 + 广播
        if names_changed {
            self.recalc_all_and_deps_adaptive();
            self.broadcast_cells(&touched);
        } else {
            self.recalc_and_broadcast(&touched);
        }
        self.editor.last_paste = badge;
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.tasks.last_edit = Some(std::time::Instant::now());
        self.status = format!("已粘贴 {h} 行 × {w} 列");
    }

    pub(super) fn paste_merge_edit(
        &self,
        target: (u32, u32, u32, u32),
        incoming: &[(u32, u32, u32, u32)],
        cut: Option<&Clip>,
        rows: Option<&super::PasteRows>,
    ) -> Result<Option<sheetcore::undo::MergeEdit>, &'static str> {
        let mut mapped = Vec::new();
        for &(top, left, bottom, right) in incoming {
            if let Some(rows) = rows {
                let first = rows.at(top - target.0);
                let last = rows.at(bottom - target.0);
                mapped.extend(rows.visible_bands(first, last)
                    .filter(|&(a, b)| a < b || left < right)
                    .map(|(a, b)| (a, left, b, right)));
            } else {
                mapped.push((top, left, bottom, right));
            }
        }
        let source_rows = cut.and_then(|clip| clip.source_rows.as_deref()).map(super::PasteRows::from_visible);
        let mut affected = vec![self.sheet_idx];
        if let Some(clip) = cut.filter(|c| c.sheet != self.sheet_idx) {
            affected.push(clip.sheet);
        }
        let mut edits = Vec::new();
        for sheet in affected {
            let mut removed = Vec::new();
            let mut added = if sheet == self.sheet_idx { mapped.clone() } else { Vec::new() };
            for &rect @ (top,left,bottom,right) in &self.wb.sheet(sheet).merges {
                let mut covered = Vec::new();
                let source = cut.filter(|c| c.sheet == sheet).map(|c| (c.rect, source_rows.as_ref()));
                let dest = (sheet == self.sheet_idx).then_some((target, rows));
                for ((r1,c1,r2,c2), mask) in source.into_iter().chain(dest) {
                    if top > r2 || bottom < r1 || left > c2 || right < c1 { continue; }
                    let first = top.max(r1);
                    let last = bottom.min(r2);
                    let bands = match mask {
                        Some(rows) => rows.visible_bands(first, last).collect::<Vec<_>>(),
                        None => vec![(first, last)],
                    };
                    if bands.is_empty() { continue; }
                    if top < r1 || bottom > r2 || left < c1 || right > c2 {
                        // An overlapping destination can touch only part of a merge already
                        // removed by this same cut. Its covered rows no longer obstruct the paste.
                        if bands.iter().all(|&(a,b)| covered.iter().any(|&(x,y)| x<=a && b<=y)) {
                            continue;
                        }
                        return Err("所选区域包含部分合并单元格，请选择完整区域");
                    }
                    covered.extend(bands);
                }
                if covered.is_empty() { continue; }
                removed.push(rect);
                // A merge must be rectangular. Preserve untouched (hidden) bands as separate
                // rectangles and drop singleton fragments, which are ordinary cells.
                covered.sort_unstable();
                let mut next = top;
                for (first,last) in covered {
                    if next < first && (first - next > 1 || left != right) {
                        added.push((next,left,first-1,right));
                    }
                    next = next.max(last+1);
                }
                if next <= bottom && (next < bottom || left != right) {
                    added.push((next,left,bottom,right));
                }
            }
            if let Some(edit) = sheetcore::undo::MergeEdit::between(sheet, &removed, &added) {
                edits.push(edit);
            }
        }
        Ok(sheetcore::undo::MergeEdit::join(edits))
    }


    fn parse_tsv(text: &str) -> Vec<Vec<(sheetcore::model::Cell, u16)>> {
        fn cell_of(field: &str, quoted: bool) -> (sheetcore::model::Cell, u16) {
            let leading_zero = field.len() > 1
                && field.starts_with('0')
                && field[1..].chars().all(|c| c.is_ascii_digit());
            let cell = if !quoted && field.starts_with('=') {
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Text(field.into()),
                    formula: Some(field.into()),
                }
            } else if quoted || leading_zero {
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Text(field.into()),
                    formula: None,
                }
            } else {
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::parse_input(field),
                    formula: None,
                }
            };
            (cell, 0u16)
        }

        let mut rows = Vec::new();
        let mut row: Vec<(sheetcore::model::Cell, u16)> = Vec::new();
        let mut field = String::new();
        let mut quoted = false;
        let mut in_quotes = false;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_quotes {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        field.push('"');
                        chars.next();
                    } else {
                        in_quotes = false;
                    }
                } else {
                    field.push(ch);
                }
                continue;
            }
            match ch {
                '"' => {
                    in_quotes = true;
                    quoted = true;
                }
                '\t' => {
                    row.push(cell_of(&field, quoted));
                    field.clear();
                    quoted = false;
                }
                '\r' => {}
                '\n' => {
                    row.push(cell_of(&field, quoted));
                    field.clear();
                    quoted = false;
                    rows.push(std::mem::take(&mut row));
                }
                _ => field.push(ch),
            }
        }
        if !field.is_empty() || quoted || !row.is_empty() {
            row.push(cell_of(&field, quoted));
            rows.push(row);
        }
        rows
    }

    /// 系统剪贴板文本 → 粘贴矩阵。与普通粘贴共用 parse_tsv，保留中间空行。
    pub(crate) fn parse_clip_text(text: &str) -> Vec<Vec<(sheetcore::model::Cell, u16)>> {
        Self::parse_tsv(text)
    }
}
