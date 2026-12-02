//! Paste Special options, source-coordinate translation and undo.

use crate::{SheetApp, office_clipboard};
use eframe::egui;
use sheetcore::cell_name;

/// 将离散单元格坐标合并为最少数量的互斥最大矩形（同行连续列拼为水平段，相邻行同列段拼为竖向矩形），
/// 消除 Paste Special Validation 在 1 万格粘贴时的 O(N²) `subtract_rect` 爆炸与碎片规则膨胀。
fn coalesce_cells_to_rects(cells: &mut [(u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
    if cells.is_empty() {
        return Vec::new();
    }
    cells.sort_unstable();
    let mut runs: Vec<(u32, u32, u32)> = Vec::new(); // (row, c1, c2)
    let mut prev: Option<(u32, u32)> = None;
    for &(r, c) in cells.iter() {
        if prev == Some((r, c)) {
            continue;
        }
        prev = Some((r, c));
        if let Some(last) = runs.last_mut()
            && last.0 == r
            && c == last.2.saturating_add(1)
        {
            last.2 = c;
        } else {
            runs.push((r, c, c));
        }
    }
    let mut rects: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(runs.len());
    // Active open rectangles keyed by (c1, c2) -> index in `rects`
    let mut active: std::collections::HashMap<(u32, u32), usize> = std::collections::HashMap::new();
    let mut i = 0usize;
    while i < runs.len() {
        let r = runs[i].0;
        let mut next_active: std::collections::HashMap<(u32, u32), usize> =
            std::collections::HashMap::new();
        while i < runs.len() && runs[i].0 == r {
            let (_, c1, c2) = runs[i];
            if let Some(&idx) = active.get(&(c1, c2))
                && rects[idx].2.saturating_add(1) == r
            {
                rects[idx].2 = r;
                next_active.insert((c1, c2), idx);
            } else {
                let idx = rects.len();
                rects.push((r, c1, r, c2));
                next_active.insert((c1, c2), idx);
            }
            i += 1;
        }
        active = next_active;
    }
    rects
}

impl SheetApp {
    /// 选择性粘贴对话框
    pub(crate) fn paste_special_dialog(&mut self, ctx: &egui::Context) {
        self.draw_paste_special_wps(ctx);
    }

    /// 执行选择性粘贴：内部剪贴板优先，其次系统剪贴板（富格式 XMLSS/HTML 优先于纯文本）
    pub(crate) fn paste_special_apply(&mut self, ctx: &egui::Context) {
        let text = self.system_paste_text();
        self.paste_special_apply_impl(ctx, text, None, true);
    }


    /// text 是系统剪贴板文本；None/空 表示没有可粘贴的外部文本。
    pub(crate) fn paste_special_apply_text(&mut self, ctx: &egui::Context, ext_text: Option<String>) {
        self.paste_special_apply_impl(ctx, ext_text, None, false);
    }

    #[cfg(test)]
    pub(crate) fn paste_special_apply_rich(
        &mut self,
        ctx: &egui::Context,
        ext_text: Option<String>,
        ext_rich: Option<office_clipboard::RichClipboard>,
    ) {
        self.paste_special_apply_impl(ctx, ext_text, ext_rich, false);
    }

    fn paste_special_apply_impl(
        &mut self,
        _ctx: &egui::Context,
        ext_text: Option<String>,
        ext_rich: Option<office_clipboard::RichClipboard>,
        allow_os_rich: bool,
    ) {
        if self.edit_blocked() {
            return;
        }
        let (r0, c0) = self.sel;
        let target_sheet_name = self.wb.sheet(self.sheet_idx).name.clone();

        // 内部剪贴板：matrix 是要粘贴的格子，coords 记录每格在源表里的绝对坐标。
        // 外部文本没有源坐标，公式只能按原文粘贴（不偏移）。
        // 关键：内部 Clip 不能遮盖后复制到系统剪贴板的新内容——与普通粘贴同一判定。
        let use_internal = self.internal_clip_for(ext_text.as_deref(), true).is_some();
        if use_internal && !self.refresh_cut_sheet() { return; }
        let internal = self.clip.as_ref().filter(|_| use_internal);
        if self.ps_kind == 5 {
            let Some(clip) = internal else { self.status = "外部剪贴板不含源列宽信息".into(); return };
            let (first_row, first_col, last_row, last_col) = clip.rect;
            let source = if let Some(range) = &clip.deferred { range.book().sheet(0) }
                else if let Some(sh) = self.wb.sheets.get(clip.sheet) { sh }
                else { self.status = "找不到复制列宽的工作表".into(); return };
            let height = clip.source_rows.as_ref().map_or(last_row - first_row + 1, |rows| rows.len() as u32);
            let width = if self.ps_transpose { height } else { last_col - first_col + 1 };
            if width == 0 || c0.saturating_add(width) > sheetcore::sync::MAX_COLS {
                self.status = "选择性粘贴超出工作表行列边界".into(); return;
            }
            // Paste Widths changes the entire columns, independent of selected row
            // count. Check column-format permission and all leases on these columns.
            let widths: Vec<_> = (0..width).map(|j| source.cols.size(if self.ps_transpose { first_col } else { first_col+j })).collect();
            let si = self.sheet_idx;
            if !self.write_preflight_op(&[], "粘贴列宽", sheetcore::protection::ProtOp::FormatColumns) { return; }
            let rect = (0,c0,sheetcore::sync::MAX_ROWS-1,c0+width-1);
            let holder = self.net.as_ref().and_then(|n| n.host_lock_conflict_rect(si,rect))
                .map(|(_,name,r,c)| (name,r,c)).or_else(|| {
                    let site = self.net.as_ref().map_or(0, |n| n.site);
                    self.locks.conflicts_rect(si,rect.0,rect.1,rect.2,rect.3,site,self.lock_now())
                        .map(|((r,c),h)| (h.name.clone(),r,c))
                });
            if let Some((name,r,c)) = holder { self.status = format!("{name} 正在编辑 {}，不能粘贴列宽",cell_name(r,c)); return; }
            let was_shared_only = self.only_shared_cell_edits();
            let layout_ok_before = {
                let sh = self.wb.sheet(si);
                !sh.layout_dirty || self.sheet_layout_is_synced(sh)
            };
            let sh = self.wb.sheet_mut(si);
            let prior_revision = sh.cols.revision();
            let before_widths: Vec<(u32, Option<f32>, Option<f32>)> = widths
                .iter()
                .enumerate()
                .map(|(j, &w)| {
                    let col = c0 + j as u32;
                    let old = sh.cols.size(col);
                    (col, Some(old), Some(w))
                })
                .collect();
            let sync_widths: Vec<(u32, f32)> = widths
                .iter()
                .enumerate()
                .map(|(j, &w)| (c0 + j as u32, w))
                .collect();
            sh.cols.set_many((c0..).zip(widths));
            if prior_revision != sh.cols.revision() {
                sh.layout_dirty = true;
                if let Some(net) = self.net.as_ref() {
                    let synced = net.broadcast_sheet_meta(si, sheetcore::sync::SheetMetaKind::ColWidths(sync_widths));
                    self.mark_sheet_layout_synced(si, synced && layout_ok_before);
                }
                self.commit_meta_tx(
                    "粘贴列宽",
                    (si, r0, c0),
                    sheetcore::undo::MetaEdit {
                        sheet: si,
                        col_widths: before_widths,
                        ..Default::default()
                    },
                    sheetcore::tx::RecalcScope::None,
                    false,
                    Vec::new(),
                );
                if was_shared_only && self.is_delegated_collab_client() {
                    self.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                }
            }
            self.status = format!("已粘贴 {width} 列宽");
            return;
        }
        if internal.is_some_and(|clip| office_clipboard::delayed::is_full_columns(clip.rect)) {
            if self.ps_op == 0 && !self.ps_transpose && !self.ps_skip_blanks && matches!(self.ps_kind, 0 | 1) {
                self.clip_paste(self.ps_kind == 1, ext_text);
            } else {
                self.status = "整列支持普通粘贴和粘贴数值，其他选项请先选中数据区域".into();
            }
            return;
        }
        let src_sheet_idx = internal.and_then(|clip| clip.live_sheet_index(&self.wb));
        let mut src_sheet_name: Option<String> = None;
        let mut xmlss_formulas = false;
        let (mut matrix, mut coords) = if let Some(clip) = internal {
            src_sheet_name = clip.deferred.as_ref().map(|range| range.book().sheet(0).name.clone())
                .or_else(|| self.wb.sheets.get(clip.sheet).map(|sh| sh.name.clone()));
            let mut coords: Vec<Vec<(u32, u32)>> = Vec::new();
            for (i, row) in clip.cells().iter().enumerate() {
                coords.push(
                    (0..row.len())
                        .map(|j| (clip.source_row(i), clip.source_col(j)))
                        .collect(),
                );
            }
            (clip.cells().to_vec(), Some(coords))
        } else if let Some(rich) = ext_rich.or_else(|| {
            // Excel / WPS 复制单元格时会同时写入 CF_UNICODETEXT 与 XML Spreadsheet / HTML Format，
            // 决不能因 ext_text 为 Some 就跳过富格式读取，否则“仅格式”等选择性粘贴会丢掉源样式。
            (allow_os_rich && !cfg!(test) && office_clipboard::has_rich_table_format())
                .then(|| office_clipboard::read_rich_table_ext(self.ps_kind == 1))
                .flatten()
        }) {
            xmlss_formulas = matches!(rich, office_clipboard::RichClipboard::Sparse(_));
            let Some(grid) = self.materialize_rich_clipboard_matrix(rich) else {
                return;
            };
            (grid, None)
        } else {
            let text = ext_text.unwrap_or_default();
            if text.is_empty() {
                self.status = "剪贴板是空的".into();
                return;
            }
            // 与普通粘贴共用同一解析器：保留中间空行，= 开头按公式解析
            (Self::parse_clip_text(&text), None)
        };
        if matrix.is_empty() {
            self.status = "剪贴板是空的".into();
            return;
        }
        let init_h = matrix.len() as u64;
        let init_w = matrix.iter().map(|r| r.len()).max().unwrap_or(0) as u64;
        let declarations = super::PasteDeclarations::new(self, use_internal, (init_h as u32, init_w as u32));
        if init_h * init_w > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            self.status = "选择性粘贴范围过大（单次最多支持 50 万个单元格）".into();
            return;
        }
        if self.ps_transpose {
            let h = matrix.len();
            let w = matrix.iter().map(|r| r.len()).max().unwrap_or(0);
            let mut t = vec![
                vec![
                    (
                        sheetcore::model::Cell {
                            value: sheetcore::model::Value::Empty,
                            formula: None,
                        },
                        0u16,
                    );
                    h
                ];
                w
            ];
            for (r, row) in matrix.iter().enumerate() {
                for (c, cell) in row.iter().enumerate() {
                    t[c][r] = cell.clone();
                }
            }
            matrix = t;
            if let Some(co) = coords.take() {
                let mut tc = vec![vec![(0u32, 0u32); h]; w];
                for (r, row) in co.iter().enumerate() {
                    for (c, rc) in row.iter().enumerate() {
                        tc[c][r] = *rc;
                    }
                }
                coords = Some(tc);
            }
        }
        let base_rows = matrix.len() as u32;
        let base_cols = matrix.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        if base_rows == 0 || base_cols == 0 {
            return;
        }
        // 选择性粘贴平铺扩展 + 筛选可见行语义（与普通 Ctrl+V 对齐：绝不暗中覆写筛选隐藏行）
        let si_cur = self.sheet_idx;
        let (sel_r1, sel_c1, sel_r2, sel_c2) = self.sel_rect();
        let sel_h = sel_r2 - sel_r1 + 1;
        let sel_w = sel_c2 - sel_c1 + 1;
        let sh_ref = self.wb.sheet(si_cur);
        let sel_has_filter_hidden = !sh_ref.hidden_rows.is_empty()
            && sel_h <= sheetcore::undo::MAX_DENSE_RECT_KEYS as u32
            && (sel_r1..=sel_r2).any(|rr| sh_ref.hidden_rows.contains(&rr));
        let vis_sel_rows: Option<Vec<u32>> = if sel_has_filter_hidden {
            Some(
                (sel_r1..=sel_r2)
                    .filter(|rr| {
                        !sh_ref.hidden_rows.contains(rr) && !sh_ref.hidden_rows_user.contains(rr)
                    })
                    .collect(),
            )
        } else {
            None
        };
        if vis_sel_rows.as_ref().is_some_and(|v| v.is_empty()) {
            self.status = "所选区域内没有可粘贴的可见单元格".into();
            return;
        }
        let eff_h = vis_sel_rows.as_ref().map_or(sel_h, |v| v.len() as u32);
        let (r0, c0, tile_r, tile_c, pre_dst_rows) = if eff_h > 0
            && (eff_h > base_rows || sel_w > base_cols)
            && eff_h % base_rows == 0
            && sel_w % base_cols == 0
            && u64::from(eff_h) * u64::from(sel_w) <= sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
        {
            let start_r = vis_sel_rows
                .as_ref()
                .and_then(|v| v.first().copied())
                .unwrap_or(sel_r1);
            (start_r, sel_c1, eff_h / base_rows, sel_w / base_cols, vis_sel_rows)
        } else if let Some(vrows) = vis_sel_rows
            && vrows.len() == base_rows as usize
            && sel_w == base_cols
        {
            (vrows[0], sel_c1, 1, 1, Some(vrows))
        } else if sel_h == base_rows && sel_w == base_cols {
            (sel_r1, sel_c1, 1, 1, None)
        } else {
            (r0, c0, 1, 1, None)
        };
        if tile_r > 1 || tile_c > 1 {
            let orig_m = std::mem::take(&mut matrix);
            let orig_co = coords.take();
            let mut tiled_m = Vec::with_capacity((base_rows * tile_r) as usize);
            let mut tiled_co = orig_co.as_ref().map(|_| Vec::with_capacity((base_rows * tile_r) as usize));
            for _tr in 0..tile_r {
                for (i, row) in orig_m.iter().enumerate() {
                    let mut out_r = Vec::with_capacity((base_cols * tile_c) as usize);
                    let mut out_c = orig_co.as_ref().map(|_| Vec::with_capacity((base_cols * tile_c) as usize));
                    for _tc in 0..tile_c {
                        for j in 0..(base_cols as usize) {
                            out_r.push(row.get(j).cloned().unwrap_or_else(|| (sheetcore::model::Cell::default(), 0)));
                            if let (Some(co_src), Some(oc)) = (&orig_co, &mut out_c) {
                                oc.push(co_src.get(i).and_then(|r| r.get(j)).copied().unwrap_or((0, 0)));
                            }
                        }
                    }
                    tiled_m.push(out_r);
                    if let (Some(tco), Some(oc)) = (&mut tiled_co, out_c) {
                        tco.push(oc);
                    }
                }
            }
            matrix = tiled_m;
            coords = tiled_co;
        }
        let rows = matrix.len() as u32;
        let cols = matrix.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        if rows == 0 || cols == 0 {
            return;
        }
        if (rows as u64) * (cols as u64) > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            self.status = "选择性粘贴范围过大（单次最多支持 50 万个单元格）".into();
            return;
        }
        // 若多行选择性粘贴跨越筛选隐藏行，则只落到可见行上，不覆盖隐藏记录
        let dst_rows: Option<Vec<u32>> = if let Some(pre) = pre_dst_rows {
            Some(pre)
        } else if self.wb.sheet(si_cur).hidden_rows.intersects_range(r0, r0.saturating_add(rows - 1)) {
            let Some(mapped) = super::PasteRows::new(self.wb.sheet(si_cur), r0, rows) else {
                self.status = "选择性粘贴超出工作表行列边界".into();
                return;
            };
            Some((0..rows).map(|i| mapped.at(i)).collect())
        } else {
            None
        };
        let target_last_row = dst_rows
            .as_ref()
            .and_then(|v| v.last().copied())
            .unwrap_or_else(|| r0.saturating_add(rows - 1));
        if target_last_row > 1_048_575 || c0.saturating_add(cols - 1) > 16_383 {
            self.status = "选择性粘贴超出工作表行列边界".into();
            return;
        }
        if self.rect_overlaps_any_pivot(si_cur, (r0, c0, target_last_row, c0 + cols - 1)) {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return;
        }
        let keys: Vec<(u32, u32)> = if let Some(ref vr) = dst_rows {
            let mut ks = Vec::with_capacity((rows as usize) * (cols as usize));
            for &rr in vr {
                for j in 0..cols {
                    ks.push((rr, c0 + j));
                }
            }
            ks
        } else {
            sheetcore::undo::rect_keys(r0, c0, r0 + rows - 1, c0 + cols - 1)
        };
        if !self.write_preflight(&keys, "选择性粘贴") {
            return;
        }
        let at = |i:u32| dst_rows.as_ref().map_or(r0+i,|v|v[i as usize]);
        let mask = (self.ps_skip_blanks && coords.is_some() && matches!(self.ps_kind,0|3|4) && (!self.clip_cf.is_empty() || !self.wb.sheet(si_cur).cf.blocks.is_empty())).then(|| {
            let mut ranges = Vec::new();
            for (i,row) in matrix.iter().enumerate() {
                let r = at(i as u32);
                let mut j = 0;
                while j < row.len() {
                    if row[j].0.is_blank() { j += 1; continue; }
                    let start = j;
                    while j < row.len() && !row[j].0.is_blank() { j += 1; }
                    ranges.push((r,c0+start as u32,r,c0+j as u32-1));
                }
            }
            ranges
        });
        let carry_cf = coords.is_some() && matches!(self.ps_kind,0|3|4)
            && self.clip_cf.touches(&self.wb.sheet(si_cur).cf,c0,(base_rows,base_cols),(rows,cols),at,self.ps_transpose,mask.as_deref());
        if !self.can_paste_rules(carry_cf) { return; }
        let room_original = self.room_paste_original(carry_cf);
        let cf_before = carry_cf.then(|| self.wb.sheet(si_cur).clone());
        let before_dv = (self.ps_kind == 9).then(|| self.wb.sheet(si_cur).dv.clone());
        // 预先快照源批注、线程批注与源数据验证规则，防止源区与目标区重叠时读到刚被覆写的新值
        let src_notes_snap: Option<Vec<Vec<Option<sheetcore::notes::Note>>>> =
            if self.ps_kind == 8 {
                if let (Some(co), Some(ssi)) = (&coords, src_sheet_idx) {
                    let src_sh = self.wb.sheet(ssi);
                    Some(
                        co.iter()
                            .map(|row_co| {
                                row_co
                                    .iter()
                                    .map(|&(sr, sc)| {
                                        src_sh
                                            .notes
                                            .get(&sheetcore::model::CellRef::new(sr, sc))
                                            .cloned()
                                    })
                                    .collect()
                            })
                            .collect(),
                    )
                } else {
                    None
                }
            } else {
                None
            };
        let src_threads_snap: Option<Vec<Vec<Option<sheetcore::notes::ThreadedComment>>>> =
            if self.ps_kind == 8 {
                if let (Some(co), Some(ssi)) = (&coords, src_sheet_idx) {
                    let src_sh = self.wb.sheet(ssi);
                    Some(
                        co.iter()
                            .map(|row_co| {
                                row_co
                                    .iter()
                                    .map(|&(sr, sc)| {
                                        src_sh
                                            .threads
                                            .get(&sheetcore::model::CellRef::new(sr, sc))
                                            .cloned()
                                    })
                                    .collect()
                            })
                            .collect(),
                    )
                } else {
                    None
                }
            } else {
                None
            };
        if self.ps_kind == 8 && self.net.as_ref().is_some_and(|net| !net.supports_thread_changes()) {
            let sh = self.wb.sheet(si_cur);
            let touches_thread = matrix.iter().enumerate().any(|(i, row)| row.iter().enumerate().any(|(j, (cell, _))| {
                if self.ps_skip_blanks && cell.is_blank() { return false; }
                if src_threads_snap.as_ref().is_some_and(|g| g.get(i).and_then(|row| row.get(j)).is_some_and(Option::is_some)) { return true; }
                let r = dst_rows.as_ref().map_or(r0 + i as u32, |vr| vr[i]);
                let c = c0 + j as u32;
                let (ar, ac) = sh.merge_at(r, c).map(|m| (m.0, m.1)).unwrap_or((r, c));
                src_notes_snap.as_ref().is_some_and(|g| g.get(i).and_then(|row| row.get(j)).is_some_and(Option::is_some)) && sh.threads.contains_key(&sheetcore::model::CellRef::new(ar, ac))
            }));
            if !self.thread_change_allowed(touches_thread) { return; }
        }
        let (src_dv_rules, src_dv_idx): (
            Vec<sheetcore::dv::DataValidation>,
            Option<Vec<Vec<Option<usize>>>>,
        ) = if self.ps_kind == 9 {
            if let (Some(co), Some(ssi)) = (&coords, src_sheet_idx) {
                let src_sh = self.wb.sheet(ssi);
                let rules = src_sh.dv.clone();
                let idx_grid = co
                    .iter()
                    .map(|row_co| {
                        row_co
                            .iter()
                            .map(|&(sr, sc)| {
                                rules.iter().position(|d| {
                                    d.ranges
                                        .iter()
                                        .any(|&(a, b, c2, d2)| sr >= a && sr <= c2 && sc >= b && sc <= d2)
                                })
                            })
                            .collect()
                    })
                    .collect();
                (rules, Some(idx_grid))
            } else {
                (Vec::new(), None)
            }
        } else {
            (Vec::new(), None)
        };
        let mut note_undo: Vec<((u32, u32), Option<sheetcore::notes::Note>, Option<sheetcore::notes::Note>)> = Vec::new();
        let mut thread_undo: Vec<((u32, u32), Option<sheetcore::notes::ThreadedComment>, Option<sheetcore::notes::ThreadedComment>)> = Vec::new();
        let txn = if matches!(self.ps_kind, 8 | 9) { Vec::new() } else { self.txn_begin(&keys) };
        let before_runs = super::PasteRunHistory::capture(&self.wb,txn.iter());
        let mut wire_styles = Vec::new();
        let mut touched = Vec::new();
        let mut dv_cells_by_rule: Vec<Vec<(u32, u32)>> = vec![Vec::new(); src_dv_rules.len()];
        let mut dv_all_cells: Vec<(u32, u32)> = Vec::new();
        let mut no_border_cache: std::collections::HashMap<u16, u16> = std::collections::HashMap::new();
        let mut fmt_merge_cache: std::collections::HashMap<(u16, u16), u16> = std::collections::HashMap::new();
        let mut fill_cache = sheetcore::refs::FillFormulas::default();
        for (i, row) in matrix.iter().enumerate() {
            let r = dst_rows
                .as_ref()
                .and_then(|vr| vr.get(i).copied())
                .unwrap_or_else(|| r0 + i as u32);
            for (j, (src, sid)) in row.iter().enumerate() {
                if self.ps_skip_blanks && src.is_blank() {
                    continue;
                }
                let c = c0 + j as u32;
                if self.ps_kind == 8 {
                    let src_note = src_notes_snap
                        .as_ref()
                        .and_then(|g| g.get(i))
                        .and_then(|row_n| row_n.get(j))
                        .and_then(|opt| opt.clone());
                    let src_thread = src_threads_snap
                        .as_ref()
                        .and_then(|g| g.get(i))
                        .and_then(|row_t| row_t.get(j))
                        .and_then(|opt| opt.clone());
                    if src_note.is_some() || src_thread.is_some() {
                        let sh = self.wb.sheet_mut(si_cur);
                        let (ar, ac) = sh.merge_at(r, c).map(|(mr1, mc1, _, _)| (mr1, mc1)).unwrap_or((r, c));
                        let cref = sheetcore::model::CellRef::new(ar, ac);
                        if let Some(mut n) = src_note {
                            let before_n = sh.notes.get(&cref).cloned();
                            n.r = ar;
                            n.c = ac;
                            sh.notes.insert(cref, n.clone());
                            sh.notes_dirty = true;
                            note_undo.push(((ar, ac), before_n, Some(n)));
                            if src_thread.is_none() && let Some(before) = sh.threads.remove(&cref) {
                                sh.threads_dirty = true;
                                thread_undo.push(((ar, ac), Some(before), None));
                            }
                        }
                        if let Some(mut tc) = src_thread {
                            let before_tc = sh.threads.get(&cref).cloned();
                            tc.r = ar;
                            tc.c = ac;
                            sh.threads.insert(cref, tc.clone());
                            sh.threads_dirty = true;
                            thread_undo.push(((ar, ac), before_tc, Some(tc)));
                        }
                    }
                    continue;
                }
                if self.ps_kind == 9 {
                    if let Some(rule_idx) = src_dv_idx
                        .as_ref()
                        .and_then(|g| g.get(i))
                        .and_then(|row_d| row_d.get(j))
                        .copied()
                        .flatten()
                    {
                        dv_cells_by_rule[rule_idx].push((r, c));
                        dv_all_cells.push((r, c));
                    }
                    continue;
                }
                let mut cell = self
                    .wb
                    .sheet(self.sheet_idx)
                    .get(r, c)
                    .map(|c| c.into_owned())
                    .unwrap_or(sheetcore::model::Cell {
                        value: sheetcore::model::Value::Empty,
                        formula: None,
                    });
                let dst_sid = self.wb.sheet(self.sheet_idx).style_of(r, c);
                let mut style = *sid;
                // 公式按“目标位置 - 源绝对坐标”平移；负偏移由 refs::translate 产出 #REF!
                let mut shifted_formula = |f: &str| -> String {
                    match (&coords, &src_sheet_name) {
                        (Some(co), Some(_)) => {
                            let (sr, sc) = co[i][j];
                            let dr = r as i64 - sr as i64;
                            let dc = c as i64 - sc as i64;
                            if !f.contains('!') {
                                fill_cache.translate(f, dr, dc)
                            } else {
                                sheetcore::refs::translate(f, dr, dc, &target_sheet_name)
                            }
                        }
                        _ if xmlss_formulas => sheetcore::clipboard_xmlss::r1c1_to_a1(f, r, c),
                        _ => f.to_string(),
                    }
                };
                match self.ps_kind {
                    1 => {
                        cell.value = src.value.without_character_formatting();
                        cell.formula = None;
                    }
                    2 => {
                        if let Some(f) = &src.formula {
                            cell.formula = Some(shifted_formula(f).into());
                        } else {
                            cell.formula = None;
                            cell.value = src.value.without_character_formatting();
                        }
                    }
                    3 => {
                        style = *sid;
                    }
                    4 => {
                        cell = src.clone();
                        if let Some(f) = &src.formula {
                            cell.formula = Some(shifted_formula(f).into());
                        } else {
                            cell.formula = None;
                        }
                        style = *no_border_cache.entry(*sid).or_insert_with(|| {
                            let mut st = self.wb.styles.get(*sid).clone();
                            st.clear_borders();
                            self.wb.styles.intern(st) as u16
                        });
                    }
                    6 => {
                        cell.value = src.value.without_character_formatting();
                        cell.formula = None;
                        style = *fmt_merge_cache.entry((dst_sid, *sid)).or_insert_with(|| {
                            let src_fmt = self.wb.styles.get(*sid).format.clone();
                            let mut st = self.wb.styles.get(dst_sid).clone();
                            st.format = src_fmt;
                            self.wb.styles.intern(st) as u16
                        });
                    }
                    7 => {
                        if let Some(f) = &src.formula {
                            cell.formula = Some(shifted_formula(f).into());
                        } else {
                            cell.formula = None;
                            cell.value = src.value.without_character_formatting();
                        }
                        style = *fmt_merge_cache.entry((dst_sid, *sid)).or_insert_with(|| {
                            let src_fmt = self.wb.styles.get(*sid).format.clone();
                            let mut st = self.wb.styles.get(dst_sid).clone();
                            st.format = src_fmt;
                            self.wb.styles.intern(st) as u16
                        });
                    }
                    _ => {
                        cell = src.clone();
                        if let Some(f) = &src.formula {
                            cell.formula = Some(shifted_formula(f).into());
                        } else {
                            cell.formula = None;
                        }
                        style = *sid;
                    }
                }
                if self.ps_op != 0 && self.ps_kind != 3 {
                    // Excel 的“运算”语义：目标原值 op 剪贴板值；
                    // 目标已有公式时包裹原公式 `=(orig) op b` 保留动态公式；目标为空按 0 参与运算；文本目标保持不变。
                    let target_cell = self
                        .wb
                        .sheet(self.sheet_idx)
                        .get(r, c)
                        .map(|x| x.into_owned());
                    let target_before = target_cell
                        .as_ref()
                        .map(|x| x.value.clone())
                        .unwrap_or(sheetcore::model::Value::Empty);
                    if let sheetcore::model::Value::Number(b) = src.value {
                        if let Some(orig_f) = target_cell.as_ref().and_then(|x| x.formula.as_deref()) {
                            let op_ch = match self.ps_op {
                                1 => "+",
                                2 => "-",
                                3 => "*",
                                _ => "/",
                            };
                            let rhs = sheetcore::model::format_number(b);
                            let body = orig_f.trim_start_matches('=');
                            cell.formula = Some(format!("=({body}){op_ch}{rhs}").into());
                            cell.value = sheetcore::model::Value::Empty;
                        } else {
                            let a_opt = match target_before {
                                sheetcore::model::Value::Number(a) => Some(a),
                                sheetcore::model::Value::Empty => Some(0.0),
                                _ => None,
                            };
                            if let Some(a) = a_opt {
                                let v = match self.ps_op {
                                    1 => Some(a + b),
                                    2 => Some(a - b),
                                    3 => Some(a * b),
                                    _ => {
                                        if b == 0.0 {
                                            None
                                        } else {
                                            Some(a / b)
                                        }
                                    }
                                };
                                match v {
                                    Some(v) => {
                                        cell.value = sheetcore::model::Value::Number(v);
                                    }
                                    None => {
                                        cell.value = sheetcore::model::Value::Error(
                                            sheetcore::formula::ErrKind::Div0,
                                        );
                                    }
                                }
                                cell.formula = None;
                            } else if let Some(orig) = target_cell {
                                cell = orig;
                            }
                        }
                    } else if let Some(orig) = target_cell {
                        cell = orig;
                    }
                }
                let sheet = self.wb.sheet_mut(self.sheet_idx);
                if self.ps_kind != 3 {
                    let declared = if self.ps_op != 0 {
                        sheet.is_declared_dynamic_formula(r,c)
                    } else if self.ps_transpose {
                        declarations.at(j,i)
                    } else {
                        declarations.at(i,j)
                    };
                    sheet.set_with_dynamic_declaration(r, c, cell, declared);
                    touched.push((si_cur, r, c));
                }
                if matches!(self.ps_kind, 0 | 3 | 4 | 6 | 7) {
                    sheet.set_style(r, c, style);
                    if self.net.is_some() || self.room_lost {
                        wire_styles.push((r, c, self.wb.styles.get(style).clone()));
                    }
                }
            }
        }
        if self.ps_kind == 8 {
            if !note_undo.is_empty() || !thread_undo.is_empty() {
                self.broadcast_comment_diffs(si_cur, &note_undo, &thread_undo);
                self.commit_meta_tx(
                    "粘贴批注",
                    (si_cur, r0, c0),
                    sheetcore::undo::MetaEdit {
                        sheet: si_cur,
                        notes: note_undo,
                        threads: thread_undo,
                        ..Default::default()
                    },
                    sheetcore::tx::RecalcScope::None,
                    false,
                    Vec::new(),
                );
            }
        } else if self.ps_kind == 9 {
            if !dv_all_cells.is_empty() {
                let cut_rects = coalesce_cells_to_rects(&mut dv_all_cells);
                let mut cut_bbox = cut_rects[0];
                for &(a, b, c2, d) in &cut_rects[1..] {
                    cut_bbox.0 = cut_bbox.0.min(a);
                    cut_bbox.1 = cut_bbox.1.min(b);
                    cut_bbox.2 = cut_bbox.2.max(c2);
                    cut_bbox.3 = cut_bbox.3.max(d);
                }
                let sh = self.wb.sheet_mut(si_cur);
                for existing in &mut sh.dv {
                    let mut kept = Vec::with_capacity(existing.ranges.len());
                    for &rng in &existing.ranges {
                        if rng.0 > cut_bbox.2
                            || rng.2 < cut_bbox.0
                            || rng.1 > cut_bbox.3
                            || rng.3 < cut_bbox.1
                        {
                            kept.push(rng);
                            continue;
                        }
                        let mut pieces = vec![rng];
                        for &cut in &cut_rects {
                            let mut next = Vec::with_capacity(pieces.len());
                            for p in pieces {
                                if p.0 > cut.2 || p.2 < cut.0 || p.1 > cut.3 || p.3 < cut.1 {
                                    next.push(p);
                                } else {
                                    next.extend(crate::validation::subtract_rect(p, cut));
                                }
                            }
                            pieces = next;
                            if pieces.is_empty() {
                                break;
                            }
                        }
                        kept.extend(pieces);
                    }
                    existing.ranges = kept;
                }
                sh.dv.retain(|d| !d.ranges.is_empty());
                for (rule_idx, mut cells) in dv_cells_by_rule.into_iter().enumerate() {
                    if cells.is_empty() {
                        continue;
                    }
                    let rects = coalesce_cells_to_rects(&mut cells);
                    let src_rule = &src_dv_rules[rule_idx];
                    if let Some(same) = sh.dv.iter_mut().find(|d| d.same_rule(src_rule)) {
                        same.ranges.extend(rects);
                    } else {
                        let mut rule = src_rule.clone();
                        rule.ranges = rects;
                        sh.dv.push(rule);
                    }
                }
                sh.dv_dirty = true;
            }
            if let Some(before) = before_dv {
                let after = self.wb.sheet(si_cur).dv.clone();
                if before != after {
                    self.commit_meta_tx(
                        "粘贴数据验证",
                        (si_cur, r0, c0),
                        sheetcore::undo::MetaEdit {
                            sheet: si_cur,
                            dv: Some((before, after)),
                            ..Default::default()
                        },
                        sheetcore::tx::RecalcScope::None,
                        true,
                        Vec::new(),
                    );
                }
            }
        } else {
            if let Some(before) = cf_before {
                self.clip_cf.paste(self.wb.sheet_mut(si_cur),c0,(base_rows,base_cols),(rows,cols),at,self.ps_transpose,mask.as_deref());
                if let Some(original) = room_original {
                    self.submit_room_paste(original, false, false);
                    return;
                }
                self.commit_cow_batch_tx("选择性粘贴",si_cur,&before,(si_cur,r0,c0),sheetcore::tx::RecalcScope::None,true);
            } else {
                let changes=sheetcore::undo::finish(txn,self.wb.sheet(si_cur));
                before_runs.record(self,"选择性粘贴",changes);
            }
        }
        if self.ps_kind == 3 && !wire_styles.is_empty() {
            // Per-cell undo ownership follows the cell operation, including format-only edits.
            let owners: Vec<_> = wire_styles.iter().map(|(r, c, _)| (si_cur, *r, *c)).collect();
            self.broadcast_cells(&owners);
        }
        self.queue_or_broadcast_style(si_cur, wire_styles);
        if !touched.is_empty() {
            self.recalc_and_broadcast(&touched);
        }
        self.sel_end = (target_last_row, c0 + cols - 1);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.tasks.last_edit = Some(std::time::Instant::now());
        self.status = format!("已选择性粘贴 {rows} 行 × {cols} 列");
    }
}

#[cfg(test)]
mod special_perf_tests {
    use super::coalesce_cells_to_rects;

    #[test]
    fn coalesce_cells_to_rects_merges_large_block_into_minimal_rects() {
        let mut cells = Vec::with_capacity(10_000);
        for r in 10..2010 {
            for c in 2..7 {
                cells.push((r, c));
            }
        }
        // Plus a separate L-shaped block
        for r in 3000..3005 {
            for c in 0..3 {
                cells.push((r, c));
            }
        }
        for r in 3005..3010 {
            for c in 0..2 {
                cells.push((r, c));
            }
        }
        let rects = coalesce_cells_to_rects(&mut cells);
        assert_eq!(
            rects,
            vec![(10, 2, 2009, 6), (3000, 0, 3004, 2), (3005, 0, 3009, 1)]
        );
    }
}
