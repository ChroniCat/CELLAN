//! 按内容测量行高与列宽，供编辑、选区命令和表头双击使用。

use crate::grid::CellTextInsets;
use crate::{SheetApp, bold_font, cell_family};
use eframe::egui;
use sheetcore::{Value, cell_name};
use std::collections::HashMap;

std::thread_local! {
    static DEFER_WRAP_ROW_HEIGHT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct DeferWrapRowHeightSyncGuard {
    prev: bool,
}

impl DeferWrapRowHeightSyncGuard {
    fn enter() -> Self {
        let prev = DEFER_WRAP_ROW_HEIGHT_SYNC.with(|flag| flag.replace(true));
        Self { prev }
    }
}

impl Drop for DeferWrapRowHeightSyncGuard {
    fn drop(&mut self) {
        DEFER_WRAP_ROW_HEIGHT_SYNC.with(|flag| flag.set(self.prev));
    }
}

impl SheetApp {
    /// 计算自动换行所需的最小行高（仅在文本实际折成多行且超过当前行高时返回 `Some(needed)`）：
    /// - `only_col = Some(c)` 时仅测算单个单元格，`None` 时测算整行；
    /// - 跳过数值（格式不含换行符时与渲染一致不折行）、纵向跨行合并、隐藏列以及尚未重算的公式源码占位值；
    /// - 横向合并按合并总宽折行，且单行未实际折行时不抬高行高（避免把 18px 默认行高误撑高到 22px）。
    pub(super) fn wrap_needed_row_height(&self, r: u32, only_col: Option<u32>) -> Option<f32> {
        let sh = self.wb.sheet(self.sheet_idx);
        let cur_h = sh.rows.size(r);
        let mut needed = cur_h;
        let recalc_deferred = self.doc.calc.manual_calc
            || self.wb.calc_pending
            || self.tasks.needs_full
            || !self.tasks.dirty_recalc_seeds.is_empty()
            || self.doc.calc.bg_recalc_rx.is_some();
        let has_merges = !sh.merges.is_empty();
        let (c1, c2) = match only_col {
            Some(c) => (c, c),
            None => (0, 16_383),
        };
        for (cr, cell) in sh.iter_rect_views((r, c1, r, c2)) {
            let sid = sh.style_of(cr.row, cr.col);
            let st = self.wb.styles.get(sid);
            if !st.wrap || st.vertical_text {
                continue;
            }
            let merge = has_merges.then(|| sh.merge_at(cr.row, cr.col)).flatten();
            // 与 compute_autofit_rows 一致：跳过跨多行纵向合并与非左上角被覆盖格，避免把多行高度压到首行。
            if let Some((mr1, mc1, mr2, _)) = merge
                && (mr2 > mr1 || (cr.row, cr.col) != (mr1, mc1))
            {
                continue;
            }
            let raw_w = match merge {
                Some((_, mc1, _, mc2)) if mc2 > mc1 => (mc1..=mc2)
                    .filter(|mc| !sh.hidden_cols.contains(mc))
                    .map(|mc| sh.cols.size(mc).max(0.0))
                    .sum::<f32>(),
                _ => {
                    if sh.hidden_cols.contains(&cr.col) {
                        0.0
                    } else {
                        sh.cols.size(cr.col).max(0.0)
                    }
                }
            };
            if raw_w <= 0.0 {
                continue;
            }
            let val = cell.value();
            // 公式尚未完成重算（手动计算或延迟后台重算）时，value 仍暂存公式源码文本；
            // 不得拿公式源码字符串当显示结果撑高行高。
            if recalc_deferred
                && cell
                    .formula()
                    .is_some_and(|f| matches!(val.as_ref(), Value::Text(t) if t.as_ref() == f))
            {
                continue;
            }
            let mut txt = sheetcore::style::format_value_in(
                self.wb.date_system,
                val.as_ref(),
                &st.format,
            );
            sheetcore::display::normalize_cell_line_breaks(&mut txt, true);
            if txt.is_empty() {
                continue;
            }
            // 与 retained.rs / compute_autofit_rows 一致：数值开启自动换行但格式不含换行符时不折行。
            if matches!(val.as_ref(), Value::Number(_)) && !txt.contains('\n') {
                continue;
            }
            let font_sz = if st.size > 0.0 { st.size } else { 11.0 }.max(8.0);
            let indent_px = st.indent as f32 * font_sz * (4.0 / 3.0) * 2.0;
            let col_w = (raw_w - 8.0 - indent_px).max(20.0);
            let line_h = (font_sz * 1.45).max(16.0);
            let mut lines = 0usize;
            for para in txt.split('\n') {
                let mut w_est = 0.0f32;
                for ch in para.chars() {
                    w_est += if ch.is_ascii() { font_sz * 0.62 } else { font_sz * 1.05 };
                }
                lines += ((w_est / col_w).ceil() as usize).max(1);
            }
            // 单行未实际发生折行时不抬高行高（避免默认 18px 行被 1*16+6=22px 误撑高）。
            if lines <= 1 {
                continue;
            }
            let h = (lines as f32 * line_h + 6.0).min(409.0);
            if h > needed {
                needed = h;
            }
        }
        (needed > cur_h + 1.0).then_some(needed)
    }

    /// 自动换行行高自适应：仅撑高不足的行，不缩窄用户已手动调高的行。
    pub(super) fn autofit_row_for_wrap(&mut self, r: u32) {
        let si = self.sheet_idx;
        let layout_ok_before = self.sheet_layout_is_synced(self.wb.sheet(si));
        let cur_h = self.wb.sheet(self.sheet_idx).rows.size(r);
        let needed = self.wrap_needed_row_height(r, None).unwrap_or(cur_h);
        if needed > cur_h + 1.0 {
            self.wb.sheet_mut(self.sheet_idx).rows.set(r, needed);
            if !DEFER_WRAP_ROW_HEIGHT_SYNC.with(std::cell::Cell::get)
                && self.net.is_some()
                && !self.doc.collab.room_lost
            {
                let _ = self.enqueue_collab_sheet_meta(
                    si,
                    sheetcore::sync::SheetMetaKind::RowHeights(vec![(r, needed)]),
                );
                if layout_ok_before {
                    self.mark_sheet_layout_synced(si, true);
                }
            }
        }
    }

    pub(super) fn autofit_sel_rows_for_wrap(&mut self) {
        let mut rows_seen = std::collections::BTreeSet::new();
        for (r1, _, r2, _) in self.sel_rects() {
            for r in r1..=r2 {
                rows_seen.insert(r);
                if rows_seen.len() >= 2048 {
                    break;
                }
            }
            if rows_seen.len() >= 2048 {
                break;
            }
        }
        let mut changed = false;
        let si = self.sheet_idx;
        let mut edit = sheetcore::undo::MetaEdit {
            sheet: si,
            ..Default::default()
        };
        let mut wire_heights: Vec<(u32, f32)> = Vec::new();
        let _defer = DeferWrapRowHeightSyncGuard::enter();
        for r in rows_seen {
            let before = self.wb.sheet(si).rows.size(r);
            self.autofit_row_for_wrap(r);
            let after = self.wb.sheet(si).rows.size(r);
            if (after - before).abs() > 0.5 {
                edit.row_heights.push((r, Some(before), Some(after)));
                wire_heights.push((r, after));
                changed = true;
            }
        }
        drop(_defer);
        if changed {
            self.wb.sheet_mut(si).layout_dirty = true;
            let sync_kinds = if wire_heights.is_empty() {
                Vec::new()
            } else {
                vec![(si, sheetcore::sync::SheetMetaKind::RowHeights(wire_heights))]
            };
            self.commit_meta_tx(
                "自动换行调整行高",
                (si, self.sel.0, self.sel.1),
                edit,
                sheetcore::tx::RecalcScope::None,
                false,
                sync_kinds,
            );
        }
    }

    /// 选中行自动调整行高（批量：支持 Ctrl 非连续多选合并 + 单遍稀疏区域扫描 + 字号单行缓存 + 单次 `rows.set_many` 重建 + Undo）
    pub(super) fn autofit_sel_rows(&mut self, ctx: &egui::Context) {
        if self.prot_denied(sheetcore::protection::ProtOp::FormatRows, "调整行高") {
            return;
        }
        let used_r2 = self
            .wb
            .sheet(self.sheet_idx)
            .used_bounds()
            .map(|(_, _, ur2, _)| ur2);
        let mut ranges: Vec<(u32, u32)> = self
            .sel_rects()
            .into_iter()
            .map(|(r1, _, r2, _)| {
                let lo = r1.min(r2);
                let mut hi = r1.max(r2);
                if hi - lo > 2_000 {
                    if let Some(ur2) = used_r2 {
                        if ur2 >= lo {
                            hi = hi.min(ur2);
                        } else {
                            hi = lo;
                        }
                    } else {
                        hi = lo;
                    }
                }
                (lo, hi.min(1_048_575))
            })
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (r1, r2) in ranges {
            if let Some(last) = merged.last_mut()
                && r1 <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(r2);
            } else {
                merged.push((r1, r2));
            }
        }
        let total_rows: u64 = merged
            .iter()
            .map(|&(r1, r2)| u64::from(r2.saturating_sub(r1)) + 1)
            .sum();
        if total_rows > 50_000 {
            self.status = "选中非空行数过多，请缩小范围后再自适应行高".into();
            return;
        }
        if merged.len() == 1 && merged[0].0 == merged[0].1 {
            let r = merged[0].0;
            if !self.wb.sheet(self.sheet_idx).hidden_rows.contains(&r) {
                self.autofit_row(ctx, r);
            }
            return;
        }
        let mut updates = Vec::new();
        for &(r1, r2) in &merged {
            updates.extend(self.compute_autofit_rows(ctx, r1, r2));
        }
        {
            let sh = self.wb.sheet(self.sheet_idx);
            if !sh.hidden_rows.is_empty() {
                updates.retain(|&(row, _)| !sh.hidden_rows.contains(&row));
            }
        }
        if updates.is_empty() {
            return;
        }
        let msg = if merged.len() == 1 {
            format!("第 {}–{} 行行高已自适应", merged[0].0 + 1, merged[0].1 + 1)
        } else {
            format!("已自适应 {} 行行高", updates.len())
        };
        self.apply_row_heights_undoable(updates, msg);
    }

    /// 选中列自动调整列宽（批量：共享二分 `MergeIndex` + O(1) 数值格式宽度上界粗筛 + 真实字形宽度校准 + 并行扫描 + Undo）
    pub(super) fn autofit_sel_cols(&mut self, ctx: &egui::Context) {
        if self.prot_denied(sheetcore::protection::ProtOp::FormatColumns, "调整列宽") {
            return;
        }
        let used_c2 = self.wb.sheet(self.sheet_idx).used_bounds().map(|(_, _, _, uc2)| uc2);
        let mut ranges: Vec<(u32, u32)> = self
            .sel_rects()
            .into_iter()
            .map(|(_, c1, _, mut c2)| {
                if c2 - c1 > 500 {
                    if let Some(uc2) = used_c2 {
                        if uc2 >= c1 {
                            c2 = c2.min(uc2);
                        } else {
                            c2 = c1;
                        }
                    } else {
                        c2 = c1;
                    }
                }
                (c1, c2.min(16_383))
            })
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (c1, c2) in ranges {
            if let Some(last) = merged.last_mut()
                && c1 <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(c2);
            } else {
                merged.push((c1, c2));
            }
        }
        let total_cols: u64 = merged
            .iter()
            .map(|&(c1, c2)| u64::from(c2.saturating_sub(c1)) + 1)
            .sum();
        if total_cols > 2_049 {
            self.status = "选中非空列数过多，请缩小范围后再自适应列宽".into();
            return;
        }
        if merged.len() == 1 && merged[0].0 == merged[0].1 {
            self.autofit_col(ctx, merged[0].0);
            return;
        }
        let updates = self.compute_autofit_col_ranges(ctx, &merged);
        let first_c = merged.first().map_or(0, |r| r.0);
        let last_c = merged.last().map_or(0, |r| r.1);
        let msg = if merged.len() == 1 {
            format!(
                "{}–{} 列宽已自适应",
                cell_name(0, first_c).trim_end_matches('1'),
                cell_name(0, last_c).trim_end_matches('1')
            )
        } else {
            format!("已自适应 {} 列宽", total_cols)
        };
        self.apply_col_widths_undoable(updates, msg);
    }

    /// 批量计算单段连续列区间的自适应宽度。
    fn compute_autofit_cols(&mut self, ctx: &egui::Context, c1: u32, c2: u32) -> Vec<(u32, f32)> {
        let c2 = c2.min(16_383);
        if c1 > c2 {
            return Vec::new();
        }
        self.compute_autofit_col_ranges(ctx, &[(c1, c2)])
    }

    /// 批量计算一组有序不相交列区间的自适应宽度（合并单次并行行带扫描 + 预过滤跨列合并与筛选表头行 +
    /// 跨线程共享样式上界 + 无换行文本 `(sid, pure_cjk, units)` 精确宽度缓存 + 格式化数值字形校准）。
    fn compute_autofit_col_ranges(
        &mut self,
        ctx: &egui::Context,
        ranges: &[(u32, u32)],
    ) -> Vec<(u32, f32)> {
        let mut norm_ranges: Vec<(u32, u32, usize)> = Vec::with_capacity(ranges.len());
        let mut count = 0usize;
        for &(c1, c2) in ranges {
            let c2 = c2.min(16_383);
            if c1 > c2 {
                continue;
            }
            norm_ranges.push((c1, c2, count));
            count += (c2 - c1 + 1) as usize;
        }
        if count == 0 {
            return Vec::new();
        }
        self.caches.cf_inputs
            .merges
            .ensure(self.wb.sheet(self.sheet_idx), self.doc_gen, self.workspace.wb_epoch);
        let sh = &self.wb.sheets[self.sheet_idx];
        let styles = &self.wb.styles;
        let date_system = self.wb.date_system;
        let merges = &self.caches.cf_inputs.merges;
        let Some((_, _, r2, _)) = sh.used_bounds() else {
            let mut out = Vec::with_capacity(count);
            for &(c1, c2, _) in &norm_ranges {
                for col in c1..=c2 {
                    out.push((col, 72.0));
                }
            }
            return out;
        };
        let sc_log = std::env::var_os("SC_AUTOFIT").is_some();

        // 仅保留确实跨多列且与目标列区间重叠的合并格，跳过大量单列纵向合并的无谓二分查找。
        let multi_col_merges: Vec<(u32, u32, u32, u32)> = sh
            .merges
            .iter()
            .copied()
            .filter(|&(_, mc1, _, mc2)| {
                mc2 > mc1 && norm_ranges.iter().any(|&(rc1, rc2, _)| mc1 <= rc2 && mc2 >= rc1)
            })
            .collect();
        let (mc_min_r, mc_max_r) = multi_col_merges
            .iter()
            .fold((u32::MAX, 0u32), |(lo, hi), &(mr1, _, mr2, _)| {
                (lo.min(mr1), hi.max(mr2))
            });
        // 筛选按钮仅可能出现在行号 <= 最高筛选表头行（含纵向合并跨越表头行的锚点行），
        // 绝大多数数据行可直接凭单次整数比较跳过 `has_filter_button_at` 与内部合并查找。
        let max_filter_header_row: Option<u32> = sh
            .filters()
            .filter(|f| {
                norm_ranges
                    .iter()
                    .any(|&(rc1, rc2, _)| f.range.1 <= rc2 && f.range.3 >= rc1)
            })
            .map(|f| f.range.0)
            .max();
        let style_table_len = styles.len();
        let shared_style_bounds: Vec<std::sync::OnceLock<Box<AutofitStyleBound>>> =
            (0..style_table_len)
                .map(|_| std::sync::OnceLock::new())
                .collect();
        let shared_style_bounds = &shared_style_bounds;
        let multi_col_merges = &multi_col_merges;

        let scan_ranges = |band_r1: u32,
                           band_r2: u32,
                           col_ranges: &[(u32, u32, usize)],
                           n_cols: usize|
         -> (Vec<f32>, Vec<bool>, Vec<NumericSamples>) {
            let mut widths = vec![17.0f32; n_cols];
            let mut saw_text = vec![false; n_cols];
            let mut num_cands: Vec<_> = (0..n_cols).map(|_| NumericSamples::default()).collect();
            let mut overflow_style_bounds: HashMap<u16, Box<AutofitStyleBound>> = HashMap::new();
            let mut unwrap_unit_px_cache: HashMap<(u16, bool, usize), f32> = HashMap::new();
            let mut wrap_text_px_cache: HashMap<(usize, u16), f32> = HashMap::new();
            for &(band_c1, band_c2, base_idx) in col_ranges {
                for (key, cell) in sh.iter_rect_views((band_r1, band_c1, band_r2, band_c2)) {
                    if cell.is_blank() {
                        continue;
                    }
                    let (r, col) = (key.row, key.col);
                    // Excel 的 AutoFit 跳过跨多列合并格；仅跨行的单列纵向合并（mc1 == mc2）仍由本列承担宽度。
                    if !multi_col_merges.is_empty() && r >= mc_min_r && r <= mc_max_r {
                        let is_multi_col = if multi_col_merges.len() <= 8 {
                            multi_col_merges.iter().any(|&(mr1, mc1, mr2, mc2)| {
                                r >= mr1 && r <= mr2 && col >= mc1 && col <= mc2
                            })
                        } else {
                            merges.at(r, col).is_some_and(|(_, mc1, _, mc2)| mc2 > mc1)
                        };
                        if is_multi_col {
                            continue;
                        }
                    }
                    let idx = base_idx + (col - band_c1) as usize;
                    let sid = sh.style_of(r, col);
                    let sid_idx = sid as usize;
                    let val = cell.value();
                    let has_filter = max_filter_header_row.is_some_and(|max_r| r <= max_r)
                        && crate::grid::has_filter_button_at(sh, merges, r, col);
                    let filter_extra = CellTextInsets::filter_extra(has_filter);
                    let mut numeric_group = None;
                    if !sc_log {
                        let meta: &AutofitStyleBound =
                            if let Some(slot) = shared_style_bounds.get(sid_idx) {
                                slot.get_or_init(|| {
                                    Box::new(build_one_autofit_style_bound(styles.get(sid)))
                                })
                                .as_ref()
                            } else {
                                overflow_style_bounds.entry(sid).or_insert_with(|| {
                                    Box::new(build_one_autofit_style_bound(styles.get(sid)))
                                });
                                overflow_style_bounds[&sid].as_ref()
                            };
                        match val.as_ref() {
                            Value::Text(s) if meta.text_passthrough => {
                                if s.is_empty() {
                                    continue;
                                }
                                saw_text[idx] = true;
                                if !meta.wrap {
                                    if s.is_ascii() && s.len() < AUTOFIT_ASCII_LEN_CAP {
                                        let exact_px = meta.ascii_px[s.len()] + filter_extra;
                                        widths[idx] = widths[idx].max(exact_px);
                                        continue;
                                    }
                                    // `excel_autofit_chars_at_size_font` 仅依赖 `(units, pure_cjk)` 与样式，
                                    // 按 `(sid, pure_cjk, units)` 缓存可对数万唯一中文字符串零误差 99.9%+ 命中。
                                    let (units, pure_cjk) = autofit_text_units(s);
                                    if !pure_cjk && units > 0 && units < AUTOFIT_ASCII_LEN_CAP {
                                        let exact_px = meta.ascii_px[units] + filter_extra;
                                        widths[idx] = widths[idx].max(exact_px);
                                        continue;
                                    }
                                    let cache_key = (sid, pure_cjk, units);
                                    let px = if let Some(&cached_px) =
                                        unwrap_unit_px_cache.get(&cache_key)
                                    {
                                        cached_px
                                    } else {
                                        let st = styles.get(sid);
                                        let font = if st.font.trim().is_empty() {
                                            "等线"
                                        } else {
                                            st.font.as_str()
                                        };
                                        let chars =
                                            sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
                                                s,
                                                meta.bold,
                                                meta.indent,
                                                false,
                                                meta.font_size,
                                                font,
                                            );
                                        let computed = chars * 8.0 + 5.0;
                                        if unwrap_unit_px_cache.len() < 4096 {
                                            unwrap_unit_px_cache.insert(cache_key, computed);
                                        }
                                        computed
                                    };
                                    widths[idx] = widths[idx].max(px + filter_extra);
                                    continue;
                                }
                                let ptr_key = (std::sync::Arc::as_ptr(s) as *const () as usize, sid);
                                if let Some(&cached_px) = wrap_text_px_cache.get(&ptr_key) {
                                    widths[idx] = widths[idx].max(cached_px + filter_extra);
                                    continue;
                                }
                                let ub = sheetcore::display::autofit_chars_upper_bound(
                                    s.len(),
                                    meta.bold,
                                    meta.indent,
                                    meta.font_size,
                                ) * 8.0
                                    + 5.0
                                    + filter_extra;
                                if ub <= widths[idx] {
                                    continue;
                                }
                                let st = styles.get(sid);
                                let font = if st.font.trim().is_empty() {
                                    "等线"
                                } else {
                                    st.font.as_str()
                                };
                                let chars =
                                    sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
                                        s, meta.bold, meta.indent, meta.wrap, meta.font_size, font,
                                    );
                                let px = chars * 8.0 + 5.0;
                                if wrap_text_px_cache.len() < 4096 {
                                    wrap_text_px_cache.insert(ptr_key, px);
                                }
                                widths[idx] = widths[idx].max(px + filter_extra);
                                continue;
                            }
                            Value::Number(n) if n.is_finite() => {
                                if let Some(max_chars) = meta.fmt.max_ascii_chars(*n)
                                    && max_chars < AUTOFIT_ASCII_LEN_CAP
                                    && let Some(sign) = n.partial_cmp(&0.0)
                                {
                                    // 有可靠上界的格式不含条件表达式，正数、负数和零可能使用不同段。
                                    let group = NumericGroup {
                                        sid,
                                        has_filter,
                                        section: NumericSection::BySign(sign),
                                    };
                                    if num_cands[idx].covers(group, meta.ascii_px[max_chars]) {
                                        continue;
                                    }
                                    numeric_group = Some(group);
                                }
                            }
                            Value::Bool(b) if meta.empty_format => {
                                saw_text[idx] = true;
                                let len = if *b { 4 } else { 5 };
                                widths[idx] = widths[idx].max(meta.ascii_px[len] + filter_extra);
                                continue;
                            }
                            _ => {}
                        }
                    }
                    let st = styles.get(sid);
                    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
                    let font = if st.font.trim().is_empty() {
                        "等线"
                    } else {
                        st.font.as_str()
                    };
                    let txt =
                        sheetcore::style::format_value_in(date_system, val.as_ref(), &st.format);
                    if txt.is_empty() {
                        continue;
                    }
                    saw_text[idx] = true;
                    let chars = sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
                        &txt, st.bold, st.indent, st.wrap, font_size, font,
                    );
                    let excel_px = chars * 8.0 + 5.0;
                    if let Value::Number(n) = val.as_ref()
                        && n.is_finite()
                    {
                        let group = numeric_group.unwrap_or_else(|| {
                            let section = if crate::system_fonts::is_tabular_numeric_display(&txt) {
                                NumericSection::NumericDisplay
                            } else {
                                NumericSection::TextDisplay
                            };
                            NumericGroup { sid, has_filter, section }
                        });
                        num_cands[idx].record(group, NumericSample { value: *n, excel_px });
                    }
                    if sc_log {
                        let size = font_size * 4.0 / 3.0;
                        eprintln!(
                            "[autofit]   r{r} txt={:?} len={} chars={:.2} size={:.1} bold={} indent={}",
                            txt.chars().take(12).collect::<String>(),
                            txt.chars().count(),
                            chars,
                            size,
                            st.bold,
                            st.indent
                        );
                    }
                    widths[idx] = widths[idx].max(excel_px + filter_extra);
                }
            }
            (widths, saw_text, num_cands)
        };

        let fonts_ready =
            ctx.cumulative_pass_nr() > 0 || ctx.input(|i| i.raw.screen_rect.is_some());
        let finish = |col_ranges: &[(u32, u32, usize)],
                      mut widths: Vec<f32>,
                      saw_text: Vec<bool>,
                      num_cands: Vec<NumericSamples>|
         -> Vec<(u32, f32)> {
            if fonts_ready {
                let zoom = self.doc.view.zoom.clamp(0.1, 4.0);
                let painter = ctx.layer_painter(egui::LayerId::background());
                for (i, samples) in num_cands.into_iter().enumerate() {
                    for (group, sample) in samples.0 {
                        if let Some(required) = numeric_column_width(
                            &painter,
                            styles.get(group.sid),
                            date_system,
                            sample.value,
                            group.has_filter,
                            self.app.prefs.tabular_nums,
                            zoom,
                        ) {
                            widths[i] = widths[i].max(required);
                        }
                    }
                }
            }
            let mut out = Vec::with_capacity(widths.len());
            for &(rc1, rc2, base_idx) in col_ranges {
                for (off, col) in (rc1..=rc2).enumerate() {
                    let i = base_idx + off;
                    let w = if saw_text[i] {
                        widths[i].clamp(17.0, 1500.0)
                    } else {
                        72.0
                    };
                    out.push((col, w));
                }
            }
            out
        };

        let max_workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        let page_rows = sheetcore::store::PAGE_ROWS;
        let total_pages = (r2 / page_rows) + 1;
        if !sc_log && sh.len() >= 32_768 && total_pages >= 2 {
            // 按 PAGE_ROWS 对齐切分行带多核并行扫描再归约最大值：所有工作线程仅遍历互不相交的行页，
            // 同时在单次线程池派发内扫描全部非连续选中列区间，消除重复行页遍历与重复线程创建。
            let workers = max_workers.min(total_pages as usize);
            let pages_per = (total_pages as usize).div_ceil(workers) as u32;
            let mut widths = vec![17.0f32; count];
            let mut saw_text = vec![false; count];
            let mut num_cands: Vec<_> = (0..count).map(|_| NumericSamples::default()).collect();
            let norm_ref = norm_ranges.as_slice();
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                let mut p = 0u32;
                while p < total_pages {
                    let lo = p * page_rows;
                    let hi = ((p + pages_per) * page_rows).saturating_sub(1).min(r2);
                    handles.push(s.spawn(move || scan_ranges(lo, hi, norm_ref, count)));
                    p += pages_per;
                }
                for h in handles {
                    if let Ok((pw, psaw, pcands)) = h.join() {
                        for (i, samples) in pcands.into_iter().enumerate() {
                            widths[i] = widths[i].max(pw[i]);
                            saw_text[i] |= psaw[i];
                            for (group, sample) in samples.0 {
                                num_cands[i].record(group, sample);
                            }
                        }
                    }
                }
            });
            finish(&norm_ranges, widths, saw_text, num_cands)
        } else if !sc_log && sh.len() >= 32_768 && count >= max_workers && norm_ranges.len() == 1 {
            // 单页宽表回退按列并行切分。
            let (c1, c2, _) = norm_ranges[0];
            let workers = max_workers.min(count);
            let chunk = count.div_ceil(workers) as u32;
            let mut raw_parts: Vec<(u32, u32, Vec<f32>, Vec<bool>, Vec<NumericSamples>)> =
                Vec::with_capacity(workers);
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                let mut cur = c1;
                while cur <= c2 {
                    let end = (cur + chunk - 1).min(c2);
                    let part_n = (end - cur + 1) as usize;
                    handles.push(s.spawn(move || {
                        let part_ranges = [(cur, end, 0usize)];
                        let (w, saw, cands) = scan_ranges(0, r2, &part_ranges, part_n);
                        (cur, end, w, saw, cands)
                    }));
                    cur = end + 1;
                }
                for h in handles {
                    if let Ok(part) = h.join() {
                        raw_parts.push(part);
                    }
                }
            });
            raw_parts
                .into_iter()
                .flat_map(|(cur, end, w, saw, cands)| finish(&[(cur, end, 0)], w, saw, cands))
                .collect()
        } else {
            let (w, saw, cands) = scan_ranges(0, r2, &norm_ranges, count);
            finish(&norm_ranges, w, saw, cands)
        }
    }

    /// 按内容自适应列宽
    pub(super) fn autofit_col(&mut self, ctx: &egui::Context, col: u32) {
        let width = self
            .compute_autofit_cols(ctx, col, col)
            .first()
            .map(|&(_, w)| w)
            .unwrap_or(72.0);
        let msg = format!(
            "{} 列宽已自适应：{:.0}px",
            cell_name(0, col).trim_end_matches('1'),
            width
        );
        self.apply_col_widths_undoable(vec![(col, width)], msg);
    }

    /// 批量计算行区间自适应高度（单遍稀疏扫描 + 合并格/隐藏列/内边距/富文本/旋转对齐渲染语义 + `(sid, has_non_ascii)` 单行缓存）。
    fn compute_autofit_rows(
        &mut self,
        ctx: &egui::Context,
        r1: u32,
        r2: u32,
    ) -> Vec<(u32, f32)> {
        const ROW_AUTOFIT_PAD_Y: f32 = 6.0;
        let r2 = r2.min(1_048_575);
        if r1 > r2 {
            return Vec::new();
        }
        self.caches
            .cf_inputs
            .merges
            .ensure(self.wb.sheet(self.sheet_idx), self.doc_gen, self.workspace.wb_epoch);
        let sh = &self.wb.sheets[self.sheet_idx];
        let styles = &self.wb.styles;
        let merges = &self.caches.cf_inputs.merges;
        let date_system = self.wb.date_system;
        let show_formulas = self.doc.view.show_formulas;
        let empty_row_h = sh
            .rows
            .default_size()
            .max(sheetcore::layout::DEFAULT_ROW_H)
            .clamp(sheetcore::layout::DEFAULT_ROW_H, 409.0);
        let count = (r2 - r1 + 1) as usize;
        let mut best = vec![0.0f32; count];
        let mut saw_content = vec![false; count];
        if let Some((ur1, uc1, ur2, uc2)) = sh.used_bounds() {
            let scan_r1 = r1.max(ur1);
            let scan_r2 = r2.min(ur2);
            if scan_r1 <= scan_r2 {
                let sc_log = std::env::var_os("SC_AUTOFIT").is_some();
                let has_merges = !sh.merges.is_empty();
                let max_filter_header_row: Option<u32> = sh.filters().map(|f| f.range.0).max();
                let has_rich_any = !sh.rich.is_empty();
                let mut single_line_h: HashMap<(u16, bool), f32> = HashMap::new();
                let mut ptr_wrap_cache: HashMap<(u16, u32, usize), f32> = HashMap::new();
                let mut wrap_cache: HashMap<(u16, u32, u64), (Box<str>, f32)> = HashMap::new();
                let hash_text = |s: &str| -> u64 {
                    let mut h = 0xcbf29ce484222325u64;
                    for &b in s.as_bytes() {
                        h ^= b as u64;
                        h = h.wrapping_mul(0x100000001b3);
                    }
                    h
                };
                for (key, cell) in sh.iter_rect_views((scan_r1, uc1, scan_r2, uc2)) {
                    if cell.is_blank() {
                        continue;
                    }
                    let (row, c) = (key.row, key.col);
                    let idx = (row - r1) as usize;
                    let merge = has_merges.then(|| merges.at(row, c)).flatten();
                    // 与列宽自适应跳过跨列合并（mc2 > mc1）对称：跳过跨多行纵向合并，避免把多行高度压到首行。
                    if let Some((mr1, _, mr2, _)) = merge
                        && mr2 > mr1
                    {
                        continue;
                    }
                    let cell_w = match merge {
                        Some((_, mc1, _, mc2)) if mc2 > mc1 => (mc1..=mc2)
                            .filter(|mc| !sh.hidden_cols.contains(mc))
                            .map(|mc| sh.cols.size(mc).max(0.0))
                            .sum::<f32>(),
                        _ => {
                            if sh.hidden_cols.contains(&c) {
                                0.0
                            } else {
                                sh.cols.size(c).max(0.0)
                            }
                        }
                    };
                    if cell_w <= 0.0 {
                        continue;
                    }
                    let sid = sh.style_of(row, c);
                    let st = styles.get(sid);
                    let val = cell.value();
                    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
                    let base_px = (font_size * 4.0 / 3.0).max(5.0);
                    let eff_px = if st.vert_align != 0 {
                        (base_px * 0.70).max(5.0)
                    } else {
                        base_px
                    };
                    let has_rich = has_rich_any && sh.rich.contains_key(&(row, c));
                    let formula_hidden = sh.protection.is_some() && st.hidden;
                    let showing_formula =
                        show_formulas && !formula_hidden && cell.formula().is_some();
                    let right_pad = if max_filter_header_row.is_some_and(|max_r| row <= max_r)
                        && crate::grid::has_filter_button_at(sh, merges, row, c)
                    {
                        20.0
                    } else {
                        6.0
                    };
                    let indent_px = st.indent as f32 * font_size * (4.0 / 3.0) * 2.0;
                    let wrap_max_w = (cell_w - 6.0 - right_pad - indent_px).max(8.0);
                    let single_line_candidate = if !has_rich
                        && !showing_formula
                        && st.rotation == 0
                        && !st.vertical_text
                        && st.vert_align == 0
                        && !st.format.as_bytes().contains(&b'\n')
                        && !sc_log
                    {
                        if !st.wrap {
                            match val.as_ref() {
                                Value::Number(n) => {
                                    n.is_finite().then_some(!st.format.is_ascii())
                                }
                                Value::Bool(_) | Value::Error(_) => Some(!st.format.is_ascii()),
                                Value::Text(s) => (!s.is_empty())
                                    .then_some(!s.is_ascii() || !st.format.is_ascii()),
                                _ => None,
                            }
                        } else if matches!(val.as_ref(), Value::Number(n) if n.is_finite()) {
                            // 与 retained.rs 渲染一致：数值开启自动换行但格式不含换行符时不折行。
                            Some(!st.format.is_ascii())
                        } else if st.format.is_empty() || st.format == "@" {
                            // 自动换行但肯定单行放得下的短文本，直接复用单行字形高度免 galley 排版。
                            match val.as_ref() {
                                Value::Text(s) if !s.is_empty() && !s.as_bytes().contains(&b'\n') => {
                                    let est_ub = if s.is_ascii() {
                                        s.len() as f32 * eff_px * 0.72
                                    } else {
                                        s.chars().count() as f32 * eff_px * 1.15
                                    };
                                    (est_ub < wrap_max_w).then_some(!s.is_ascii())
                                }
                                _ => None,
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(has_non_ascii) = single_line_candidate {
                        let line_h = *single_line_h
                            .entry((sid, has_non_ascii))
                            .or_insert_with(|| {
                                let fname = if st.font.trim().is_empty() {
                                    ""
                                } else {
                                    st.font.as_str()
                                };
                                let font = if st.bold {
                                    let (fam, sz, _) = bold_font(fname, eff_px);
                                    egui::FontId::new(sz, fam)
                                } else {
                                    egui::FontId::new(eff_px, cell_family(fname))
                                };
                                let sample = if has_non_ascii { "国0g" } else { "0g" };
                                let gh = ctx.fonts(|f| {
                                    f.layout_no_wrap(
                                        sample.into(),
                                        font,
                                        egui::Color32::BLACK,
                                    )
                                    .size()
                                    .y
                                });
                                (gh.max(eff_px) + ROW_AUTOFIT_PAD_Y).ceil()
                            });
                        saw_content[idx] = true;
                        best[idx] = best[idx].max(line_h);
                        continue;
                    }
                    if has_rich
                        && !st.vertical_text
                        && st.rotation == 0
                        && !showing_formula
                        && let Some(runs) = sh.rich.get(&(row, c))
                    {
                        let mut job = egui::text::LayoutJob::default();
                        job.wrap.max_width = if st.wrap { wrap_max_w } else { f32::INFINITY };
                        let mut max_run_px = eff_px;
                        let base_fname = if st.font.trim().is_empty() {
                            ""
                        } else {
                            st.font.as_str()
                        };
                        for run in runs {
                            let plain = run.is_plain();
                            let eff_va = if plain { st.vert_align } else { run.vert_align };
                            let base_rsz =
                                (run.size.unwrap_or(font_size) * 4.0 / 3.0).max(5.0);
                            let rsz = if eff_va != 0 {
                                (base_rsz * 0.70).max(5.0)
                            } else {
                                base_rsz
                            };
                            max_run_px = max_run_px.max(rsz);
                            let run_name = run
                                .font
                                .as_deref()
                                .filter(|f| !f.is_empty())
                                .unwrap_or(base_fname);
                            let rb = if plain { st.bold } else { run.bold };
                            let ri = if plain { st.italic } else { run.italic };
                            let (rfam, rfsz, _) = if rb {
                                bold_font(run_name, rsz)
                            } else {
                                (cell_family(run_name), rsz, false)
                            };
                            job.append(
                                &run.text,
                                0.0,
                                egui::TextFormat {
                                    font_id: egui::FontId::new(rfsz, rfam),
                                    color: egui::Color32::BLACK,
                                    italics: ri,
                                    valign: match eff_va {
                                        1 => egui::Align::TOP,
                                        2 => egui::Align::BOTTOM,
                                        _ => egui::Align::Center,
                                    },
                                    ..Default::default()
                                },
                            );
                        }
                        sheetcore::display::normalize_cell_line_breaks(&mut job.text, st.wrap);
                        if !job.text.is_empty() {
                            let gh = ctx.fonts(|f| f.layout_job(job).size().y);
                            saw_content[idx] = true;
                            best[idx] = best[idx].max((gh.max(max_run_px) + ROW_AUTOFIT_PAD_Y).ceil());
                        }
                        continue;
                    }
                    // Zero-allocation pointer short-circuit for repeated shared `Arc<str>` plain text
                    // before formatting & line-break normalization.
                    if st.wrap
                        && !sc_log
                        && !showing_formula
                        && !st.vertical_text
                        && st.rotation == 0
                        && (st.format.is_empty() || st.format == "@")
                        && let Value::Text(s) = val.as_ref()
                        && let Some(&cached_h) = ptr_wrap_cache.get(&(
                            sid,
                            wrap_max_w.to_bits(),
                            std::sync::Arc::as_ptr(s) as *const () as usize,
                        ))
                    {
                        saw_content[idx] = true;
                        best[idx] = best[idx].max((cached_h.max(eff_px) + ROW_AUTOFIT_PAD_Y).ceil());
                        continue;
                    }
                    let mut txt = if showing_formula {
                        match cell.formula() {
                            Some(f) if f.starts_with('=') => f.to_string(),
                            Some(f) => format!("={f}"),
                            None => sheetcore::style::format_value_in(
                                date_system,
                                val.as_ref(),
                                &st.format,
                            ),
                        }
                    } else {
                        sheetcore::style::format_value_in(date_system, val.as_ref(), &st.format)
                    };
                    sheetcore::display::normalize_cell_line_breaks(&mut txt, st.wrap);
                    if txt.is_empty() {
                        continue;
                    }
                    let is_num_display =
                        matches!(val.as_ref(), Value::Number(_)) && !showing_formula;
                    let multiline = st.wrap && (!is_num_display || txt.contains('\n'));
                    let content_cache_key = if multiline
                        && !sc_log
                        && !st.vertical_text
                        && st.rotation == 0
                    {
                        Some((sid, wrap_max_w.to_bits(), hash_text(&txt)))
                    } else {
                        None
                    };
                    if let Some(ck) = content_cache_key
                        && let Some((cached_txt, cached_h)) = wrap_cache.get(&ck)
                        && cached_txt.as_ref() == txt.as_str()
                    {
                        if !showing_formula
                            && (st.format.is_empty() || st.format == "@")
                            && ptr_wrap_cache.len() < 16_384
                            && let Value::Text(s) = val.as_ref()
                        {
                            ptr_wrap_cache.insert(
                                (
                                    sid,
                                    wrap_max_w.to_bits(),
                                    std::sync::Arc::as_ptr(s) as *const () as usize,
                                ),
                                *cached_h,
                            );
                        }
                        saw_content[idx] = true;
                        best[idx] = best[idx].max((cached_h.max(eff_px) + ROW_AUTOFIT_PAD_Y).ceil());
                        continue;
                    }
                    let fname = if st.font.trim().is_empty() {
                        ""
                    } else {
                        st.font.as_str()
                    };
                    let font = if st.bold {
                        let (fam, sz, _) = bold_font(fname, eff_px);
                        egui::FontId::new(sz, fam)
                    } else {
                        egui::FontId::new(eff_px, cell_family(fname))
                    };
                    let txt_for_cache = if content_cache_key.is_some() && wrap_cache.len() < 32_768
                    {
                        Some(txt.clone())
                    } else {
                        None
                    };
                    let content_h = if st.vertical_text {
                        eff_px * 1.35 * (txt.chars().count() as f32)
                    } else if st.rotation != 0 {
                        let sz = ctx.fonts(|f| {
                            f.layout_no_wrap(txt, font, egui::Color32::BLACK).size()
                        });
                        let rad = (st.rotation as f32).to_radians().abs();
                        sz.x * rad.sin() + sz.y * rad.cos()
                    } else if st.italic || st.vert_align != 0 {
                        let mut job = egui::text::LayoutJob::default();
                        job.wrap.max_width = if multiline { wrap_max_w } else { f32::INFINITY };
                        job.append(
                            &txt,
                            0.0,
                            egui::TextFormat {
                                font_id: font,
                                color: egui::Color32::BLACK,
                                italics: st.italic,
                                valign: match st.vert_align {
                                    1 => egui::Align::TOP,
                                    2 => egui::Align::BOTTOM,
                                    _ => egui::Align::Center,
                                },
                                ..Default::default()
                            },
                        );
                        ctx.fonts(|f| f.layout_job(job).size().y)
                    } else if multiline {
                        ctx.fonts(|f| {
                            f.layout(txt, font, egui::Color32::BLACK, wrap_max_w)
                                .size()
                                .y
                        })
                    } else {
                        ctx.fonts(|f| {
                            f.layout_no_wrap(txt, font, egui::Color32::BLACK).size().y
                        })
                    };
                    if let (Some(ck), Some(cached_txt)) = (content_cache_key, txt_for_cache) {
                        wrap_cache
                            .entry(ck)
                            .or_insert_with(|| (cached_txt.into_boxed_str(), content_h));
                    }
                    if multiline
                        && !sc_log
                        && !showing_formula
                        && !st.vertical_text
                        && st.rotation == 0
                        && (st.format.is_empty() || st.format == "@")
                        && ptr_wrap_cache.len() < 16_384
                        && let Value::Text(s) = val.as_ref()
                    {
                        ptr_wrap_cache.insert(
                            (
                                sid,
                                wrap_max_w.to_bits(),
                                std::sync::Arc::as_ptr(s) as *const () as usize,
                            ),
                            content_h,
                        );
                    }
                    if sc_log {
                        eprintln!(
                            "[autofit] 行{row} c{c} content_h={content_h:.1} wrap={} multiline={multiline}",
                            st.wrap
                        );
                    }
                    saw_content[idx] = true;
                    best[idx] = best[idx].max((content_h.max(eff_px) + ROW_AUTOFIT_PAD_Y).ceil());
                }
            }
        }
        (r1..=r2)
            .enumerate()
            .map(|(i, row)| {
                let h = if saw_content[i] {
                    best[i].clamp(15.0, 409.0)
                } else {
                    empty_row_h
                };
                (row, h)
            })
            .collect()
    }

    /// 按内容自适应行高（自动换行时按折行数算，用真实字形量）
    pub(super) fn autofit_row(&mut self, ctx: &egui::Context, row: u32) {
        let h = self
            .compute_autofit_rows(ctx, row, row)
            .first()
            .map(|&(_, h)| h)
            .unwrap_or(sheetcore::layout::DEFAULT_ROW_H);
        let msg = format!("第 {} 行行高已自适应：{:.0}px", row + 1, h);
        self.apply_row_heights_undoable(vec![(row, h)], msg);
    }
}

/// 单遍 UTF-8 字节扫描统计 `(units, pure_cjk)`，与 `sheetcore::display::excel_autofit_chars` 的
/// `(c as u32) >= 0x2e80` 判定严格等价（零字符解码分配）：
/// - 1/2 字节 UTF-8（U+0000..=U+07FF）：恒 `< 0x2E80`，贡献 1 unit；
/// - 3 字节 UTF-8（U+0800..=U+FFFF）：`U+2E80` 对应 `[0xE2, 0xBA, 0x80]`，故 `b0 > 0xE2 || (b0 == 0xE2 && b1 >= 0xBA)` 为 CJK（2 units），其余 1 unit；
/// - 4 字节 UTF-8（U+10000..=U+10FFFF）：恒 `>= 0x2E80`，贡献 2 units。
#[inline]
fn autofit_text_units(s: &str) -> (usize, bool) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut ascii = 0usize;
    let mut cjk = 0usize;
    while i < len {
        let b0 = bytes[i];
        if b0 < 0x80 {
            ascii += 1;
            i += 1;
        } else if b0 < 0xE0 {
            ascii += 1;
            i += 2;
        } else if b0 < 0xF0 {
            if b0 > 0xE2 || (b0 == 0xE2 && bytes[i + 1] >= 0xBA) {
                cjk += 1;
            } else {
                ascii += 1;
            }
            i += 3;
        } else {
            cjk += 1;
            i += 4;
        }
    }
    (ascii + (cjk << 1), ascii == 0 && cjk > 0)
}

const AUTOFIT_ASCII_LEN_CAP: usize = 40;

/// 同列按样式和筛选按钮分组。多段格式可在数字、带单位文本之间切换，分别保留代表值。
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct NumericGroup {
    sid: u16,
    has_filter: bool,
    section: NumericSection,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum NumericSection {
    BySign(std::cmp::Ordering),
    NumericDisplay,
    TextDisplay,
}

#[derive(Clone, Copy)]
struct NumericSample {
    value: f64,
    // 仅记录真实格式化文本的 Excel 宽度。估算上界只能用于跳过已覆盖的值。
    excel_px: f32,
}

#[derive(Default)]
struct NumericSamples(HashMap<NumericGroup, NumericSample>);

impl NumericSamples {
    fn record(&mut self, group: NumericGroup, sample: NumericSample) {
        let current = self.0.entry(group).or_insert(sample);
        if sample.excel_px > current.excel_px {
            *current = sample;
        }
    }

    fn covers(&self, group: NumericGroup, upper_px: f32) -> bool {
        self.0.get(&group).is_some_and(|sample| sample.excel_px >= upper_px)
    }
}

/// 在 UI 线程按网格的实际排版校准列宽。打印比例不改变工作表列宽。
fn numeric_column_width(
    painter: &egui::Painter,
    st: &sheetcore::style::CellStyle,
    date_system: sheetcore::model::DateSystem,
    n: f64,
    has_filter: bool,
    tabular_nums: bool,
    zoom: f32,
) -> Option<f32> {
    if st.vertical_text || st.rotation != 0 {
        return None;
    }
    let val = Value::Number(n);
    let txt = sheetcore::style::format_value_in(date_system, &val, &st.format);
    if txt.is_empty() || txt == "###" {
        return None;
    }
    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
    let font = crate::grid::cell_display_font(
        painter.ctx(), &st.font, font_size * 4.0 / 3.0, st.bold, tabular_nums, false, &txt,
    );
    let insets = CellTextInsets::new(st, has_filter, false);
    let accounting = sheetcore::style::format_accounting_split(date_system, &val, &st.format);
    // 字形会按像素取整，边距不随缩放变化。兼顾当前视图和恢复 100% 后的可读性。
    let width_at = |scale: f32| {
        let measure = |text: &str| {
            if text.is_empty() {
                return 0.0;
            }
            let mut scaled = font.clone();
            scaled.size = (font.size * scale).max(5.0);
            crate::grid_render_cache::layout_cell_galley_direct(
                painter, text.to_owned(), scaled, egui::Color32::BLACK,
                st.italic, st.vert_align, None, egui::Align::Min,
            )
            .size()
            .x
        };
        let glyphs = if let Some((left, _, right)) = &accounting {
            measure(left) + measure(right)
        } else {
            measure(&txt)
        };
        (glyphs + insets.horizontal()) / scale
    };
    let mut required = width_at(1.0);
    if zoom != 1.0 {
        required = required.max(width_at(zoom));
    }
    Some(required.ceil())
}

#[derive(Clone, Copy)]
enum AutofitNumericFmt {
    None,
    General,
    DateFixed { max_chars: u8 },
    Numeric {
        decimals: u8,
        min_int_zeros: u8,
        comma: bool,
        percent: bool,
        max_literals: u8,
        has_neg_section: bool,
    },
}

impl AutofitNumericFmt {
    #[inline]
    fn u64_digits(mut v: u64) -> usize {
        if v < 10 {
            return 1;
        }
        let mut d = 0usize;
        while v > 0 {
            v /= 10;
            d += 1;
        }
        d
    }

    #[inline]
    fn max_ascii_chars(self, n: f64) -> Option<usize> {
        if !n.is_finite() {
            return None;
        }
        match self {
            Self::None => None,
            Self::General => {
                let a = n.abs();
                if n.fract() == 0.0 && a < 1e11 {
                    let digits = Self::u64_digits(a as u64);
                    Some(digits + usize::from(n < 0.0))
                } else if (1e-3..1e10).contains(&a) && ((a * 100.0).round() / 100.0) == a {
                    let digits = Self::u64_digits(a.floor() as u64);
                    Some(digits + 3 + usize::from(n < 0.0))
                } else if (1e-3..1e7).contains(&a) && ((a * 10_000.0).round() / 10_000.0) == a {
                    let digits = Self::u64_digits(a.floor() as u64);
                    Some(digits + 5 + usize::from(n < 0.0))
                } else {
                    Some(12)
                }
            }
            Self::DateFixed { max_chars } => {
                (0.0..2_958_466.0).contains(&n).then_some(max_chars as usize)
            }
            Self::Numeric {
                decimals,
                min_int_zeros,
                comma,
                percent,
                max_literals,
                has_neg_section,
            } => {
                let scaled = if percent { n.abs() * 100.0 } else { n.abs() };
                if scaled >= 1e15 {
                    return None;
                }
                let int_val = (scaled + 0.5000001).floor() as u64;
                let raw_digits = Self::u64_digits(int_val)
                    .max(min_int_zeros as usize)
                    .max(1);
                let commas = if comma && raw_digits > 3 {
                    (raw_digits - 1) / 3
                } else {
                    0
                };
                let dec_chars = if decimals > 0 {
                    1 + decimals as usize
                } else {
                    0
                };
                let sign_extra = usize::from(n < 0.0 && !has_neg_section);
                Some(raw_digits + commas + dec_chars + max_literals as usize + sign_extra)
            }
        }
    }
}

struct AutofitStyleBound {
    fmt: AutofitNumericFmt,
    ascii_px: [f32; AUTOFIT_ASCII_LEN_CAP],
    text_passthrough: bool,
    empty_format: bool,
    wrap: bool,
    bold: bool,
    indent: u8,
    font_size: f32,
}

fn classify_autofit_numeric_fmt(fmt: &str) -> AutofitNumericFmt {
    if fmt.is_empty() || sheetcore::style::is_general_format_code(fmt.trim()) {
        return AutofitNumericFmt::General;
    }
    if fmt.contains('\n')
        || fmt
            .bytes()
            .any(|b| matches!(b, b'*' | b'?' | b'e' | b'E' | b'@'))
    {
        return AutofitNumericFmt::None;
    }
    // Strip harmless color/locale/currency brackets (`[Red]`, `[$-804]`, `[$¥-804]`) into a normalized string,
    // while bailing out on conditional or elapsed-time brackets (`[>100]`, `[h]`, `[m]`, `[s]`).
    let mut cleaned = String::with_capacity(fmt.len());
    let mut bracket_literal_w = 0usize;
    let fchars: Vec<char> = fmt.chars().collect();
    let mut ci = 0usize;
    let mut in_quote = false;
    while ci < fchars.len() {
        let ch = fchars[ci];
        if ch == '"' {
            in_quote = !in_quote;
            cleaned.push(ch);
            ci += 1;
            continue;
        }
        if !in_quote && ch == '[' {
            let start = ci + 1;
            let mut end = start;
            while end < fchars.len() && fchars[end] != ']' {
                end += 1;
            }
            if end >= fchars.len() {
                return AutofitNumericFmt::None;
            }
            let inner: String = fchars[start..end].iter().collect();
            if let Some(rest) = inner.strip_prefix('$') {
                let sym = rest.split('-').next().unwrap_or("");
                for sc in sym.chars() {
                    bracket_literal_w += if (sc as u32) >= 0x2e80 || !sc.is_ascii() {
                        2
                    } else {
                        1
                    };
                }
            } else if inner.eq_ignore_ascii_case("Red")
                || inner.eq_ignore_ascii_case("Black")
                || inner.eq_ignore_ascii_case("Blue")
                || inner.eq_ignore_ascii_case("Green")
                || inner.eq_ignore_ascii_case("Yellow")
                || inner.eq_ignore_ascii_case("Magenta")
                || inner.eq_ignore_ascii_case("Cyan")
                || inner.eq_ignore_ascii_case("White")
                || inner
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("Color"))
            {
                // Color tag renders 0 characters.
            } else {
                return AutofitNumericFmt::None;
            }
            ci = end + 1;
            continue;
        }
        cleaned.push(ch);
        ci += 1;
    }
    let fmt = cleaned.as_str();
    let has_date_tok = fmt
        .bytes()
        .any(|b| matches!(b, b'y' | b'Y' | b'm' | b'M' | b'd' | b'D' | b'h' | b'H' | b's' | b'S'));
    let has_num_tok = fmt.bytes().any(|b| matches!(b, b'0' | b'#'));
    if has_date_tok && !has_num_tok && !fmt.contains(';') {
        let chars: Vec<char> = fmt.chars().collect();
        let mut i = 0usize;
        let mut total = bracket_literal_w;
        while i < chars.len() {
            let c = chars[i];
            if c == '"' {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    total += if (chars[i] as u32) >= 0x2e80 || !chars[i].is_ascii() {
                        2
                    } else {
                        1
                    };
                    i += 1;
                }
                i += 1;
            } else if c == '\\' {
                i += 1;
                if i < chars.len() {
                    total += if (chars[i] as u32) >= 0x2e80 || !chars[i].is_ascii() {
                        2
                    } else {
                        1
                    };
                    i += 1;
                }
            } else if matches!(c, 'y' | 'Y') {
                let start = i;
                while i < chars.len() && matches!(chars[i], 'y' | 'Y') {
                    i += 1;
                }
                total += if i - start <= 2 { 2 } else { 4 };
            } else if matches!(c, 'm' | 'M' | 'd' | 'D' | 'h' | 'H' | 's' | 'S') {
                let start = i;
                let low = c.to_ascii_lowercase();
                while i < chars.len() && chars[i].to_ascii_lowercase() == low {
                    i += 1;
                }
                if i - start >= 3 {
                    return AutofitNumericFmt::None;
                }
                total += 2;
            } else if matches!(c, '-' | '/' | ':' | '.' | ',' | ' ') {
                total += 1;
                i += 1;
            } else if matches!(c, '年' | '月' | '日' | '时' | '分' | '秒') {
                total += 2;
                i += 1;
            } else {
                return AutofitNumericFmt::None;
            }
        }
        if total > 0 && total < AUTOFIT_ASCII_LEN_CAP {
            return AutofitNumericFmt::DateFixed {
                max_chars: total as u8,
            };
        }
        return AutofitNumericFmt::None;
    }
    if !has_num_tok || fmt.contains('/') {
        return AutofitNumericFmt::None;
    }
    let sections: Vec<&str> = fmt.split(';').collect();
    if sections.is_empty() || sections.len() > 4 {
        return AutofitNumericFmt::None;
    }
    let num_sections = &sections[..sections.len().min(3)];
    let mut max_decimals = 0u8;
    let mut max_min_zeros = 0u8;
    let mut any_comma = false;
    let mut any_percent = false;
    let mut max_literals = 0u8;
    for &sec in num_sections {
        let chars: Vec<char> = sec.chars().collect();
        let mut i = 0usize;
        let mut in_dec = false;
        let mut dec = 0u8;
        let mut min_zeros = 0u8;
        let mut literals = bracket_literal_w.min(255) as u8;
        let mut saw_digit = false;
        let mut trailing_comma = false;
        while i < chars.len() {
            let c = chars[i];
            match c {
                '"' => {
                    i += 1;
                    while i < chars.len() && chars[i] != '"' {
                        let w = if (chars[i] as u32) >= 0x2e80 || !chars[i].is_ascii() {
                            2u8
                        } else {
                            1u8
                        };
                        literals = literals.saturating_add(w);
                        i += 1;
                    }
                }
                '\\' | '!' | '_' => {
                    literals = literals.saturating_add(2);
                    i += 1;
                }
                '0' => {
                    saw_digit = true;
                    trailing_comma = false;
                    if in_dec {
                        dec = dec.saturating_add(1);
                    } else {
                        min_zeros = min_zeros.saturating_add(1);
                    }
                }
                '#' => {
                    saw_digit = true;
                    trailing_comma = false;
                    if in_dec {
                        dec = dec.saturating_add(1);
                    }
                }
                '.' => {
                    if in_dec {
                        return AutofitNumericFmt::None;
                    }
                    in_dec = true;
                    trailing_comma = false;
                }
                ',' => {
                    if saw_digit && !in_dec {
                        any_comma = true;
                        trailing_comma = true;
                    } else {
                        literals = literals.saturating_add(1);
                    }
                }
                '%' => {
                    any_percent = true;
                    literals = literals.saturating_add(1);
                }
                _ => {
                    let w = if (c as u32) >= 0x2e80 || !c.is_ascii() {
                        2u8
                    } else {
                        1u8
                    };
                    literals = literals.saturating_add(w);
                }
            }
            i += 1;
        }
        if trailing_comma || dec > 30 {
            return AutofitNumericFmt::None;
        }
        max_decimals = max_decimals.max(dec);
        max_min_zeros = max_min_zeros.max(min_zeros);
        max_literals = max_literals.max(literals);
    }
    AutofitNumericFmt::Numeric {
        decimals: max_decimals,
        min_int_zeros: max_min_zeros,
        comma: any_comma,
        percent: any_percent,
        max_literals,
        has_neg_section: num_sections.len() >= 2,
    }
}

fn build_one_autofit_style_bound(st: &sheetcore::style::CellStyle) -> AutofitStyleBound {
    const ZEROS: &str = "0000000000000000000000000000000000000000";
    let font_size = if st.size > 0.0 { st.size } else { 11.0 };
    let font = if st.font.trim().is_empty() {
        "等线"
    } else {
        st.font.as_str()
    };
    let fmt = if st.wrap {
        AutofitNumericFmt::None
    } else {
        classify_autofit_numeric_fmt(&st.format)
    };
    let mut ascii_px = [17.0f32; AUTOFIT_ASCII_LEN_CAP];
    for len in 1..AUTOFIT_ASCII_LEN_CAP {
        let chars = sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
            &ZEROS[..len],
            st.bold,
            st.indent,
            false,
            font_size,
            font,
        );
        ascii_px[len] = chars * 8.0 + 5.0;
    }
    let text_passthrough = st.format.is_empty()
        || st.format == "@"
        || sheetcore::style::is_general_format_code(st.format.trim());
    AutofitStyleBound {
        fmt,
        ascii_px,
        text_passthrough,
        empty_format: st.format.is_empty(),
        wrap: st.wrap,
        bold: st.bold,
        indent: st.indent,
        font_size,
    }
}

#[cfg(test)]
mod tests {
    use super::SheetApp;
    use crate::test_env::TestEnv;
    use eframe::egui;
    use sheetcore::{Cell, Value};

    #[test]
    fn ribbon_autofit_selected_rows_limits_changes_and_undoes_once() {
        let _env = TestEnv::new("ribbon-autofit-selected-rows");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let wrap = app.wb.styles.intern(sheetcore::style::CellStyle {
            wrap: true,
            ..Default::default()
        }) as u16;
        let before = [99.0, 130.0, 145.0, 91.0];
        let sheet = app.wb.sheet_mut(0);
        for (row, height) in before.iter().enumerate() {
            sheet.rows.set(row as u32, *height);
        }
        for (row, text) in [(1, "one"), (2, "one\ntwo\nthree")] {
            sheet.set(row, 0, Cell { value: Value::Text(text.into()), formula: None });
        }
        sheet.set_style(2, 0, wrap);
        app.sel = (2, 0);
        app.sel_end = (1, 0);

        let _ = ctx.run(Default::default(), |ctx| app.ribbon_action("AutofitRowHeight", ctx));
        let heights = |app: &SheetApp| [0, 1, 2, 3].map(|row| app.wb.sheet(0).rows.size(row));
        let after = heights(&app);
        assert_eq!((after[0], after[3]), (before[0], before[3]));
        assert!(after[1] < before[1] && after[2] < before[2]);
        assert!(after[2] > after[1]);
        assert_eq!(app.undo.depth(), (1, 0));

        app.ribbon_action("Undo", &ctx);
        assert_eq!(heights(&app), before);
        assert_eq!(app.undo.depth(), (0, 1));
    }

    #[test]
    fn autofit_text_units_matches_char_scan_across_unicode_boundaries() {
        let samples = [
            "",
            "ASCII-1234567890",
            "\u{007F}\u{0080}\u{07FF}\u{0800}",
            "\u{2E7E}\u{2E7F}\u{2E80}\u{2E81}",
            "财务对账明细说明文本",
            "第10500行财务对账核验明细说明文本-超长列宽自适应测试样本",
            "café naïve \u{2E7F} 汉字 \u{FFFF} \u{10000} 🚀",
            "\u{4E00}\u{9FFF}\u{3000}\u{FF01}\u{1F600}",
        ];
        for s in samples {
            let expected_units: usize = s
                .chars()
                .map(|c| if (c as u32) >= 0x2E80 { 2 } else { 1 })
                .sum();
            let expected_pure_cjk =
                !s.is_empty() && s.chars().all(|c| (c as u32) >= 0x2E80);
            let (units, pure_cjk) = super::autofit_text_units(s);
            assert_eq!(units, expected_units, "units mismatch for {s:?}");
            assert_eq!(pure_cjk, expected_pure_cjk, "pure_cjk mismatch for {s:?}");
        }
    }

    #[test]
    fn autofit_mixed_numeric_styles_match_across_parallel_scan_threshold() {
        let _env = TestEnv::new("autofit-numeric-styles");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.prefs.tabular_nums = true;
        let amount = sheetcore::style::CellStyle {
            format: "#,##0.00".into(),
            size: 11.0,
            ..Default::default()
        };
        let tabular = app.wb.styles.intern(amount.clone());
        let proportional = [0, 1, 2, 3].map(|shade| {
            app.wb.styles.intern(sheetcore::style::CellStyle {
                font: "Arial".into(),
                color: [shade, 0, 0],
                ..amount.clone()
            })
        });
        // 首行带的四种样式与末行带的等宽金额有相同字符数。
        let sh = app.wb.sheet_mut(0);
        for row in 0..32_767 {
            let sid = if row == 32_766 { tabular } else { proportional[row as usize % 4] };
            sh.set(row, 0, Cell { value: Value::Number(15_509.38), formula: None });
            sh.set_style(row, 0, sid);
        }
        let _ = ctx.run(Default::default(), |_| {});
        let text_width = ctx.fonts(|fonts| {
            fonts
                .layout_no_wrap(
                    "15,509.38".into(),
                    egui::FontId::new(11.0 * 4.0 / 3.0, crate::system_fonts::tabular_family()),
                    egui::Color32::BLACK,
                )
                .size()
                .x
        });
        let widths = [32_767, 32_768, 32_769].map(|count| {
            if count > 32_767 {
                app.wb.sheet_mut(0).set(count - 1, 0, Cell {
                    value: Value::Number(1.0),
                    formula: None,
                });
            }
            assert_eq!(app.wb.sheet(0).len(), count as usize);
            let width = app.compute_autofit_cols(&ctx, 0, 0)[0].1;
            assert!(width - 6.0 >= text_width, "count={count} width={width}");
            width
        });
        assert_eq!(widths, [widths[0]; 3]);
    }

    #[test]
    fn noncontig_multicol_autofit_matches_single_col_baseline_exact() {
        let _env = TestEnv::new("noncontig-multicol-autofit-exact");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let title_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            size: 13.0,
            ..Default::default()
        });
        let general_14_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            size: 14.0,
            ..Default::default()
        });
        let wide_num_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            size: 12.0,
            format: "#,##0.000000".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            // Cross-column merged title A1:J1 (must be skipped by single-column autofit)
            sh.set(0, 0, Cell { value: Value::Text("2026年度全公司业务经营超长跨列合并标题文本测试".into()), formula: None });
            for c in 0..=9 {
                sh.set_style(0, c, title_sid);
            }
            sh.merge_range(0, 0, 0, 9);
            // AutoFilter header on row 1 (must add filter button allowance)
            for (c, hdr) in [(3, "常规小数"), (4, "高精度大额"), (5, "未选中列"), (7, "明细说明备注")] {
                sh.set(1, c, Cell { value: Value::Text(hdr.into()), formula: None });
            }
            sh.filter = Some(sheetcore::sort_filter::Filter::new(1, 0, 400, 9));
            // Single-column vertical merge in col 3 (must still be measured)
            sh.merge_range(2, 3, 4, 3);
            for r in 2..=400u32 {
                sh.set(r, 3, Cell { value: Value::Number(-123_456_789.0 - f64::from(r) * 0.375), formula: None });
                sh.set_style(r, 3, general_14_sid);
                sh.set(r, 4, Cell { value: Value::Number(1_234_567.890123 + f64::from(r) * 17.123456), formula: None });
                sh.set_style(r, 4, wide_num_sid);
                sh.set(r, 5, Cell { value: Value::Text("不应该被修改列宽的中间列超长文本内容".into()), formula: None });
                sh.set(
                    r,
                    7,
                    Cell {
                        value: Value::Text(format!("第{r}行财务对账核验明细说明文本-超长列宽自适应样本").into()),
                        formula: None,
                    },
                );
            }
            sh.cols.set(3, 62.0);
            sh.cols.set(4, 48.0);
            sh.cols.set(5, 55.0);
            sh.cols.set(7, 48.0);
        }

        // Baseline: single-range compute_autofit_cols for each selected column independently
        let base_d = app.compute_autofit_cols(&ctx, 3, 3);
        let base_e = app.compute_autofit_cols(&ctx, 4, 4);
        let base_h = app.compute_autofit_cols(&ctx, 7, 7);
        assert_eq!(base_d.len(), 1);
        assert_eq!(base_e.len(), 1);
        assert_eq!(base_h.len(), 1);

        // Multi-range selection D + E + H (skipping F & G)
        app.sel = (0, 4);
        app.sel_end = (1_048_575, 4);
        app.doc.view.extra_sel = vec![(0, 7, 1_048_575, 7), (0, 3, 1_048_575, 3)];
        app.doc.view.bump_extra_sel_rev();
        app.undo.clear();

        app.autofit_sel_cols(&ctx);

        assert_eq!(app.wb.sheet(0).cols.size(3), base_d[0].1);
        assert_eq!(app.wb.sheet(0).cols.size(4), base_e[0].1);
        assert_eq!(app.wb.sheet(0).cols.size(5), 55.0, "unselected column F must remain untouched");
        assert_eq!(app.wb.sheet(0).cols.size(7), base_h[0].1);
        assert_eq!(app.undo.depth(), (1, 0), "non-contiguous multi-col autofit must commit as single undo step");
    }
}
